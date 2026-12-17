//! Writes an [`Image`] to DVD/Blu-ray media and verifies it.
//!
//! Supported targets:
//! - BD-R (SRM), DVD+R and DVD+R DL: plain sequential WRITE(10);
//! - CD-R and CD-RW: track-at-once, through the write parameters mode page;
//! - DVD-R, DVD-R DL and sequential DVD-RW: incremental recording, the same way;
//! - BD-RE, DVD+RW, restricted-overwrite DVD-RW and DVD-RAM: written in place once formatted.
//!
//! Write-once discs can be left open and a new session appended later.
//!
//! [`read`] does the reverse: it reads a data disc into an image file.
//! [`erase`] blanks and formats rewritable media.

pub mod album;
pub mod copy;
pub mod dao;
pub mod erase;
pub mod read;
pub mod rip;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

use bc_drive::{DiscStatus, Drive, MediaFamily, Profile, WriteParams, write_type};
use bc_fs::{Image, SECTOR};
use bc_scsi::cdb::{self, close_function};
use bc_scsi::{DataDir, DriveTransport, STATUS_GOOD, ScsiError, Sense, sense};

/// Sectors per WRITE/READ command: one 64 KiB Blu-ray ECC cluster.
pub(crate) const BLOCKS_PER_CMD: usize = 32;
const CHUNK: usize = BLOCKS_PER_CMD * SECTOR as usize;
pub(crate) const LONG_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long one WRITE may take. Drives can stall for a long time on a hard part of the disc
/// (write retries, laser recalibration) and recover; once the operating system gives up on a
/// command it resets the drive and a write-once disc cannot be continued.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, thiserror::Error)]
pub enum BurnError {
    #[error("{0}")]
    Media(String),
    #[error("Burning requires administrator rights. Close burncraft and start it again with \"Run as administrator\".")]
    NoWriteAccess,
    #[error("drive error: {0}")]
    Scsi(#[from] ScsiError),
    #[error("could not read source files: {0}")]
    Io(#[from] std::io::Error),
    #[error("write failed at sector {lba}: {source}{}", write_hint(.source))]
    Write { lba: u32, source: ScsiError },
    #[error("verification failed: sector {0} on the disc does not match the source")]
    VerifyMismatch(u64),
    #[error("verification read failed at sector {lba}: {source}")]
    VerifyRead { lba: u32, source: ScsiError },
    #[error("read failed at sector {lba}: {source}")]
    Read { lba: u32, source: ScsiError },
    #[error("{0}")]
    Protected(String),
    #[error("cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, BurnError>;

/// Advice for a write the drive never answered.
fn write_hint(e: &ScsiError) -> &'static str {
    if e.is_timeout() {
        ". The drive stopped responding while writing this part of the disc, usually because of the disc or the write speed, not the files. Try a lower speed (2x for BD-R), discs of another brand, and if the drive is on USB, connect it directly to the computer."
    } else {
        ""
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    Writing,
    Flushing,
    Closing,
    Verifying,
    Reading,
    Erasing,
    Decoding,
    Ripping,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Preparing => "Preparing",
            Phase::Writing => "Writing",
            Phase::Flushing => "Flushing drive cache",
            Phase::Closing => "Closing and finalizing disc",
            Phase::Verifying => "Verifying",
            Phase::Reading => "Reading disc",
            Phase::Erasing => "Erasing",
            Phase::Decoding => "Decoding audio",
            Phase::Ripping => "Ripping",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Phase(Phase),
    Progress { done: u64, total: u64 },
    Log(String),
}

#[derive(Debug, Clone, Copy)]
pub struct BurnSettings {
    /// Write speed in kB/s (1000 bytes); `None` for the drive maximum.
    pub write_kbs: Option<u16>,
    /// Close the disc. When false, write-once media stay open for another session.
    pub finalize: bool,
    pub verify: bool,
}

/// 1x speeds in kB/s, as used by SET CD SPEED.
pub const BD_1X_KBS: u16 = 4495;
pub const DVD_1X_KBS: u16 = 1385;
pub const CD_1X_KBS: u16 = 176;

pub fn one_x_kbs(p: Profile) -> u16 {
    match p.family() {
        MediaFamily::Bd => BD_1X_KBS,
        MediaFamily::Cd => CD_1X_KBS,
        _ => DVD_1X_KBS,
    }
}

/// Sectors a track-at-once track boundary costs: run-out, link and the next pregap.
const TAO_TRACK_GAP: u64 = 2 + 5 + 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recording {
    /// BD-R and DVD+R: plain sequential WRITE from the next writable address.
    Sequential,
    /// CD-R and blank CD-RW: track-at-once, set up through the write parameters page.
    TrackAtOnce,
    /// DVD-R, DVD-R DL and sequential DVD-RW: incremental recording.
    Incremental,
    /// Formatted rewritable media written in place from sector 0.
    Overwrite,
}

impl Recording {
    fn name(self) -> &'static str {
        match self {
            Recording::Sequential => "sequential",
            Recording::TrackAtOnce => "track-at-once",
            Recording::Incremental => "incremental",
            Recording::Overwrite => "overwrite",
        }
    }
}

pub struct Target {
    pub profile: Profile,
    pub capacity_sectors: u64,
    /// Where the new data starts: 0 on a blank or overwritable disc, after the existing
    /// sessions on an appendable one.
    pub start_lba: u32,
    /// Start of the last session, when the disc already holds data and is still open.
    pub last_session_start: Option<u32>,
    recording: Recording,
    track: u16,
}

impl Target {
    pub fn is_append(&self) -> bool {
        self.last_session_start.is_some()
    }

    /// Several tracks in one session (BIN/CUE images) are only possible track-at-once.
    pub fn supports_multiple_tracks(&self) -> bool {
        self.recording == Recording::TrackAtOnce
    }

    /// Media where appending a session later is possible.
    pub fn can_stay_open(&self) -> bool {
        self.recording != Recording::Overwrite
    }
}

fn not_supported(p: Profile) -> BurnError {
    BurnError::Media(format!(
        "{} discs are not supported by this version yet. Use a CD-R, CD-RW, DVD±R, DVD±RW, BD-R or BD-RE.",
        p.name()
    ))
}

/// Checks that the inserted disc can take a new compilation and returns where and how
/// much can be written. Blank discs and open (appendable) write-once discs qualify.
pub fn inspect_target(drive: &mut Drive) -> Result<Target> {
    let (profile, _) = drive.profiles()?;
    let recording = match profile {
        Profile::BD_R_SRM | Profile::DVD_PLUS_R | Profile::DVD_PLUS_R_DL => Recording::Sequential,
        Profile::CD_R | Profile::CD_RW => Recording::TrackAtOnce,
        Profile::DVD_R_SEQ | Profile::DVD_R_DL_SEQ | Profile::DVD_RW_SEQ => Recording::Incremental,
        Profile::BD_RE | Profile::DVD_PLUS_RW | Profile::DVD_RW_RO | Profile::DVD_RAM => Recording::Overwrite,
        Profile::NONE => return Err(BurnError::Media("No disc in the drive.".into())),
        p if !p.is_recordable() => {
            return Err(BurnError::Media(format!("{} is a read-only disc and cannot be written.", p.name())));
        }
        p => return Err(not_supported(p)),
    };
    if recording == Recording::Overwrite {
        let cap = drive.capacity().map_err(|_| {
            BurnError::Media(format!(
                "The {} is not formatted. Format it on the Erase Disc page (or with `bitflare-cli format`) first.",
                profile.name()
            ))
        })?;
        return Ok(Target {
            profile,
            capacity_sectors: cap.last_lba as u64 + 1,
            start_lba: 0,
            last_session_start: None,
            recording,
            track: 1,
        });
    }
    let di = drive.disc_info()?;
    let erase_hint = if profile.is_rewritable() { " Erase it on the Erase Disc page first." } else { " Insert a blank disc." };
    let appending = match di.status {
        DiscStatus::Empty => false,
        DiscStatus::Incomplete => true,
        DiscStatus::Finalized => {
            return Err(BurnError::Media(format!(
                "The {} is finalized; nothing more can be written to it.{erase_hint}",
                profile.name()
            )));
        }
        DiscStatus::Other => {
            return Err(BurnError::Media(format!("The {} is not blank.{erase_hint}", profile.name())));
        }
    };
    let track = di.last_track_last_session;
    let ti = drive.track_info(track as u32)?;
    let last_session_start = if appending { Some(drive.last_session_start()?) } else { None };
    Ok(Target {
        profile,
        capacity_sectors: ti.free_blocks as u64,
        start_lba: ti.next_writable.unwrap_or(ti.start_lba),
        last_session_start,
        recording,
        track,
    })
}

/// What a new ISO 9660 session must be built with to go on an open disc.
#[derive(Debug, Clone)]
pub struct AppendInfo {
    /// Sector the new session starts at.
    pub start_lba: u32,
    /// Files and folders of the last session, to carry into the new one.
    pub previous: Vec<bc_fs::iso_read::IsoEntry>,
    pub previous_label: String,
}

/// Reads sectors from the drive for the ISO 9660 reader.
struct DriveSectors<'a>(&'a mut Drive);

impl bc_fs::iso_read::SectorSource for DriveSectors<'_> {
    fn read_sectors(&mut self, lba: u32, buf: &mut [u8]) -> std::io::Result<()> {
        for (i, chunk) in buf.chunks_mut(CHUNK).enumerate() {
            let at = lba + (i * BLOCKS_PER_CMD) as u32;
            let blocks = (chunk.len() / SECTOR as usize) as u16;
            run_patiently(self.0.transport(), &cdb::read_10(at, blocks), DataDir::In, chunk, Duration::from_secs(60), Duration::from_secs(60))
                .map_err(|e| std::io::Error::other(format!("reading sector {at}: {e}")))?;
        }
        Ok(())
    }
}

/// For an open disc that already holds data, finds where a new session goes and which files
/// the last session holds. Returns `None` for blank or overwritable discs.
pub fn prepare_append(drive: &mut Drive) -> Result<Option<AppendInfo>> {
    let target = inspect_target(drive)?;
    let Some(last) = target.last_session_start else { return Ok(None) };
    let mut src = DriveSectors(drive);
    match bc_fs::iso_read::detect(&mut src, last)? {
        bc_fs::iso_read::FsKind::Iso9660 => {}
        _ => {
            return Err(BurnError::Media(format!(
                "The last session on this {} does not use ISO 9660, so Bitflare cannot add a session that keeps its files.",
                target.profile.name()
            )));
        }
    }
    let vol = bc_fs::iso_read::read_volume(&mut src, last)?;
    Ok(Some(AppendInfo {
        start_lba: target.start_lba,
        previous: vol.entries,
        previous_label: vol.label,
    }))
}

fn is_busy(s: &Sense) -> bool {
    // NOT READY: becoming ready / format, operation or long write in progress.
    s.key == sense::key::NOT_READY && s.asc == 0x04 && matches!(s.ascq, 0x01 | 0x04 | 0x07 | 0x08)
}

/// Runs a command, retrying while the drive reports it is still busy with earlier work.
pub(crate) fn run_patiently(
    t: &mut dyn DriveTransport,
    cdb: &[u8],
    dir: DataDir,
    buf: &mut [u8],
    timeout: Duration,
    patience: Duration,
) -> std::result::Result<(), ScsiError> {
    let start = Instant::now();
    loop {
        let r = t.execute(cdb, dir, buf, timeout)?;
        if r.status == STATUS_GOOD {
            return Ok(());
        }
        match r.sense {
            Some(s) if (is_busy(&s) || s.key == sense::key::UNIT_ATTENTION) && start.elapsed() < patience => {
                std::thread::sleep(Duration::from_millis(if s.ascq == 0x08 { 5 } else { 500 }));
            }
            Some(s) => return Err(ScsiError::CheckCondition(s)),
            None => return Err(ScsiError::Status(r.status)),
        }
    }
}

pub(crate) fn wait_ready(t: &mut dyn DriveTransport, patience: Duration) -> std::result::Result<(), ScsiError> {
    run_patiently(t, &cdb::test_unit_ready(), DataDir::None, &mut [], Duration::from_secs(30), patience)
}

/// Burns `image` to the disc in `drive`. Progress and log lines are reported through `on_event`.
/// Cancelling during the write phase leaves a write-once disc unusable.
pub fn burn(
    drive: &mut Drive,
    image: &Image,
    settings: &BurnSettings,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<()> {
    burn_tracks(drive, &[image], settings, cancel, on_event)
}

/// Burns one session of one or more data tracks (several tracks need a CD).
pub fn burn_tracks(
    drive: &mut Drive,
    tracks: &[&Image],
    settings: &BurnSettings,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<()> {
    on_event(Event::Phase(Phase::Preparing));
    if !drive.transport().can_write() {
        return Err(BurnError::NoWriteAccess);
    }
    let target = inspect_target(drive)?;
    let Some(first) = tracks.first() else {
        return Err(BurnError::Media("Nothing to burn.".into()));
    };
    if tracks.len() > 1 && !target.supports_multiple_tracks() {
        return Err(BurnError::Media(format!(
            "This image has {} tracks. Images with several tracks can only be burned to a CD-R or CD-RW.",
            tracks.len()
        )));
    }
    if first.start_lba != target.start_lba {
        return Err(BurnError::Media(if target.is_append() {
            format!(
                "The {} already holds data and is still open. Bitflare can add a session to it with an ISO 9660 compilation, which keeps the files already on the disc; otherwise insert a blank disc.",
                target.profile.name()
            )
        } else {
            format!(
                "The image was laid out to start at sector {}, but the disc starts at sector {}.",
                first.start_lba, target.start_lba
            )
        }));
    }
    let data: u64 = tracks.iter().map(|t| t.sectors()).sum();
    let total = data + (tracks.len() as u64 - 1) * TAO_TRACK_GAP;
    if total > target.capacity_sectors {
        return Err(BurnError::Media(format!(
            "The compilation needs {} sectors but the {} only has {} free.",
            total,
            target.profile.name(),
            target.capacity_sectors
        )));
    }
    on_event(Event::Log(format!(
        "Target: {} ({} sectors free, {} recording), writing {} sectors{}",
        target.profile.name(),
        target.capacity_sectors,
        target.recording.name(),
        data,
        if tracks.len() > 1 { format!(" in {} tracks", tracks.len()) } else { String::new() }
    )));
    if let Some(prev) = target.last_session_start {
        on_event(Event::Log(format!(
            "Adding a new session at sector {} (previous session starts at {prev})",
            target.start_lba
        )));
    }

    let t = drive.transport();
    match t.lock_exclusive() {
        Ok(()) => on_event(Event::Log("Drive locked: other programs cannot access the disc while burning".into())),
        Err(e) => on_event(Event::Log(format!("Could not lock the drive for exclusive use ({e}). Burning continues; avoid opening the disc in other programs."))),
    }
    let _ = t.command(&cdb::prevent_allow_medium_removal(true), DataDir::None, &mut []);

    let result = write_session(drive, tracks, &target, settings, cancel, on_event);

    let _ = drive.transport().command(&cdb::prevent_allow_medium_removal(false), DataDir::None, &mut []);
    let starts = result?;

    if settings.verify {
        on_event(Event::Phase(Phase::Verifying));
        let mut done = 0;
        for (img, start) in tracks.iter().zip(starts) {
            verify(drive, img, start, (done, data), cancel, on_event)?;
            done += img.sectors();
        }
        on_event(Event::Log("Verification passed: every sector matches the source".into()));
    }
    Ok(())
}

fn close(t: &mut dyn DriveTransport, function: u8, number: u16) -> std::result::Result<(), ScsiError> {
    run_patiently(t, &cdb::close_track_session(false, function, number), DataDir::None, &mut [], LONG_TIMEOUT, LONG_TIMEOUT)
}

fn flush(t: &mut dyn DriveTransport) -> std::result::Result<(), ScsiError> {
    run_patiently(t, &cdb::synchronize_cache(false), DataDir::None, &mut [], LONG_TIMEOUT, LONG_TIMEOUT)
}

/// Sets the write parameters page for CD and DVD-R recording.
fn configure_write_mode(drive: &mut Drive, target: &Target, settings: &BurnSettings, on_event: &mut dyn FnMut(Event)) -> Result<()> {
    let tao = target.recording == Recording::TrackAtOnce;
    let mut p = WriteParams {
        write_type: if tao { write_type::TAO } else { write_type::PACKET_INCREMENTAL },
        track_mode: if tao { 4 } else { 5 },
        data_block_type: 8,
        next_session_allowed: !settings.finalize,
        buffer_underrun_free: true,
        test_write: false,
    };
    if drive.set_write_params(&p).is_err() {
        // Some drives reject the underrun protection bit; try once more without it.
        p.buffer_underrun_free = false;
        drive
            .set_write_params(&p)
            .map_err(|e| BurnError::Media(format!("The drive rejected the {} write mode: {e}", target.recording.name())))?;
    }
    on_event(Event::Log(format!(
        "Write mode: {}, Mode 1 data{}",
        target.recording.name(),
        if p.buffer_underrun_free { ", underrun protection on" } else { "" }
    )));
    Ok(())
}

/// Writes every track, closes them, then closes or finalizes the session.
/// Returns the start sector of each track.
fn write_session(
    drive: &mut Drive,
    tracks: &[&Image],
    target: &Target,
    settings: &BurnSettings,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<Vec<u32>> {
    let speed = settings.write_kbs.unwrap_or(0xFFFF);
    match drive.transport().command(&cdb::set_cd_speed(0xFFFF, speed), DataDir::None, &mut []) {
        Ok(_) => on_event(Event::Log(match settings.write_kbs {
            Some(k) => format!("Write speed set to {k} kB/s"),
            None => "Write speed: maximum".into(),
        })),
        Err(e) => on_event(Event::Log(format!("Drive kept its default speed ({e})"))),
    }
    if matches!(target.recording, Recording::TrackAtOnce | Recording::Incremental) {
        configure_write_mode(drive, target, settings, on_event)?;
    }

    on_event(Event::Phase(Phase::Writing));
    let data: u64 = tracks.iter().map(|t| t.sectors()).sum();
    let write_once = target.recording != Recording::Overwrite;
    let started = Instant::now();
    let mut starts = Vec::new();
    let mut done = 0u64;
    let mut track = target.track;
    for (i, img) in tracks.iter().enumerate() {
        let start = if i == 0 {
            target.start_lba
        } else {
            track = drive.disc_info()?.last_track_last_session;
            drive
                .track_info(track as u32)?
                .next_writable
                .ok_or_else(|| BurnError::Media("The drive reports no writable address for the next track.".into()))?
        };
        if tracks.len() > 1 {
            on_event(Event::Log(format!("Track {} of {}: {} sectors at {start}", i + 1, tracks.len(), img.sectors())));
        }
        write_track(drive.transport(), img, start, (done, data), cancel, on_event)?;
        done += img.sectors();
        starts.push(start);
        if write_once && tracks.len() > 1 {
            flush(drive.transport())?;
            close(drive.transport(), close_function::TRACK, track)?;
        }
    }
    on_event(Event::Log(format!("Wrote {} sectors in {:.0} s", data, started.elapsed().as_secs_f64())));

    on_event(Event::Phase(Phase::Flushing));
    let t = drive.transport();
    flush(t)?;

    if write_once {
        on_event(Event::Phase(Phase::Closing));
        if tracks.len() == 1 {
            close(t, close_function::TRACK, track)?;
            on_event(Event::Log("Track closed".into()));
        }
        match target.recording {
            Recording::Sequential if settings.finalize => {
                let mut done = close(t, close_function::FINALIZE, 0);
                if done.is_err() && matches!(target.profile, Profile::DVD_PLUS_R | Profile::DVD_PLUS_R_DL) {
                    done = close(t, close_function::SESSION_AND_FINALIZE, 0);
                }
                if let Err(e) = done {
                    on_event(Event::Log(format!("Finalize not accepted ({e}); closing session instead")));
                    close(t, close_function::SESSION, 0)?;
                    on_event(Event::Log("Session closed (disc left appendable)".into()));
                } else {
                    on_event(Event::Log("Disc finalized".into()));
                }
            }
            _ => {
                // For CD and DVD-R the write parameters page decides whether closing the
                // session also closes the disc.
                close(t, close_function::SESSION, 0)?;
                on_event(Event::Log(if settings.finalize && target.recording != Recording::Sequential {
                    "Session closed and disc finalized".into()
                } else {
                    "Session closed (disc left appendable)".into()
                }));
            }
        }
    }
    wait_ready(t, LONG_TIMEOUT)?;
    Ok(starts)
}

/// Streams one image to the disc from `start`. `progress` is (sectors before this track, total).
fn write_track(
    t: &mut dyn DriveTransport,
    image: &Image,
    start: u32,
    progress: (u64, u64),
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<()> {
    let (before, total) = progress;
    std::thread::scope(|scope| -> Result<()> {
        let (tx, rx) = sync_channel::<std::io::Result<Vec<u8>>>(256);
        scope.spawn(move || {
            let mut reader = image.reader();
            loop {
                let mut buf = vec![0u8; CHUNK];
                match reader.fill(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(Ok(buf)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut lba = start;
        let mut last_report = Instant::now();
        for buf in rx {
            if cancel.load(Ordering::Relaxed) {
                return Err(BurnError::Cancelled);
            }
            let mut buf = buf?;
            let blocks = (buf.len() / SECTOR as usize) as u16;
            run_patiently(
                t,
                &cdb::write_10(lba, blocks),
                DataDir::Out,
                &mut buf,
                WRITE_TIMEOUT,
                Duration::from_secs(120),
            )
            .map_err(|source| BurnError::Write { lba, source })?;
            lba += blocks as u32;
            if last_report.elapsed() >= Duration::from_millis(250) {
                on_event(Event::Progress { done: before + (lba - start) as u64, total });
                last_report = Instant::now();
            }
        }
        on_event(Event::Progress { done: before + (lba - start) as u64, total });
        Ok(())
    })
}

fn verify(
    drive: &mut Drive,
    image: &Image,
    start: u32,
    progress: (u64, u64),
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<()> {
    let (before, grand_total) = progress;
    let t = drive.transport();
    wait_ready(t, Duration::from_secs(120))?;
    let total = image.sectors();
    let mut reader = image.reader();
    let mut expected = vec![0u8; CHUNK];
    let mut actual = vec![0u8; CHUNK];
    let mut done = 0u64;
    let mut last_report = Instant::now();
    while done < total {
        if cancel.load(Ordering::Relaxed) {
            return Err(BurnError::Cancelled);
        }
        let n = reader.fill(&mut expected)?;
        let blocks = n / SECTOR as usize;
        let lba = start as u64 + done;
        run_patiently(
            t,
            &cdb::read_10(lba as u32, blocks as u16),
            DataDir::In,
            &mut actual[..n],
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .map_err(|source| BurnError::VerifyRead { lba: lba as u32, source })?;
        if let Some(i) = (0..blocks).find(|i| {
            let r = i * SECTOR as usize..(i + 1) * SECTOR as usize;
            expected[r.clone()] != actual[r]
        }) {
            return Err(BurnError::VerifyMismatch(lba + i as u64));
        }
        done += blocks as u64;
        if last_report.elapsed() >= Duration::from_millis(250) {
            on_event(Event::Progress { done: before + done, total: grand_total });
            last_report = Instant::now();
        }
    }
    on_event(Event::Progress { done: before + total, total: grand_total });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc_scsi::cdb::op;
    use bc_scsi::mock::{MockTransport, Reply};

    #[test]
    fn a_write_the_drive_never_answered_explains_what_to_try() {
        let timeout = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        let e = BurnError::Write { lba: 9_617_888, source: ScsiError::Io(timeout) };
        assert!(e.to_string().contains("lower speed"), "{e}");
        let other = BurnError::Write { lba: 1, source: ScsiError::Status(0x08) };
        assert_eq!(other.to_string(), "write failed at sector 1: SCSI status 0x08");
    }

    fn blank_bd_r() -> MockTransport {
        let mut config = vec![0, 0, 0, 12, 0, 0, 0x00, 0x41];
        config.extend([0x00, 0x00, 0x03, 4, 0x00, 0x41, 0x01, 0]);
        let mut di = vec![0u8; 34];
        di[3] = 1;
        di[4] = 1;
        di[5] = 1;
        di[6] = 1;
        let mut ti = vec![0u8; 36];
        ti[6] = 0x40;
        ti[7] = 0x01;
        ti[16..20].copy_from_slice(&12_219_392u32.to_be_bytes());
        MockTransport::new()
            .on_opcode(op::GET_CONFIGURATION, Reply::Data(config))
            .on_opcode(op::READ_DISC_INFORMATION, Reply::Data(di))
            .on_opcode(op::READ_TRACK_INFORMATION, Reply::Data(ti))
    }

    fn with_profile(base: MockTransport, profile: u16) -> MockTransport {
        let p = profile.to_be_bytes();
        let mut config = vec![0, 0, 0, 12, 0, 0, p[0], p[1]];
        config.extend([0x00, 0x00, 0x03, 4, p[0], p[1], 0x01, 0]);
        base.on_opcode(op::GET_CONFIGURATION, Reply::Data(config))
    }

    fn ready_to_write(m: MockTransport) -> MockTransport {
        let mut page = vec![0u8; 8 + 0x34];
        page[8] = 0x05;
        page[9] = 0x32;
        m.on_opcode(op::TEST_UNIT_READY, Reply::Data(vec![]))
            .on_opcode(op::PREVENT_ALLOW_MEDIUM_REMOVAL, Reply::Data(vec![]))
            .on_opcode(op::SET_CD_SPEED, Reply::Data(vec![]))
            .on_opcode(op::MODE_SENSE_10, Reply::Data(page))
            .on_opcode(op::MODE_SELECT_10, Reply::Data(vec![]))
            .on_opcode(op::WRITE_10, Reply::Data(vec![]))
            .on_opcode(op::SYNCHRONIZE_CACHE, Reply::Data(vec![]))
            .on_opcode(op::CLOSE_TRACK_SESSION, Reply::Data(vec![]))
    }

    fn zeros(n: u64) -> Image {
        let mut img = Image::default();
        img.push(bc_fs::Chunk::Zero(n));
        img
    }

    const NO_VERIFY: BurnSettings = BurnSettings { write_kbs: None, finalize: true, verify: false };

    #[test]
    fn cd_r_is_written_track_at_once() {
        let mut d = Drive::new(Box::new(ready_to_write(with_profile(blank_bd_r(), 0x0009))));
        let mut events = Vec::new();
        burn(&mut d, &zeros(40), &NO_VERIFY, &AtomicBool::new(false), &mut |e| events.push(e)).unwrap();
        let logs: Vec<_> = events.iter().filter_map(|e| if let Event::Log(l) = e { Some(l.as_str()) } else { None }).collect();
        assert!(logs.iter().any(|l| l.starts_with("Write mode: track-at-once")), "{logs:?}");
        assert!(logs.contains(&"Session closed and disc finalized"), "{logs:?}");
    }

    #[test]
    fn several_tracks_need_a_cd() {
        let mut d = Drive::new(Box::new(ready_to_write(blank_bd_r())));
        let (a, b) = (zeros(10), zeros(10));
        let e = burn_tracks(&mut d, &[&a, &b], &NO_VERIFY, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert!(e.to_string().contains("CD-R"), "{e}");

        let mut d = Drive::new(Box::new(ready_to_write(with_profile(blank_bd_r(), 0x0009))));
        let mut events = Vec::new();
        burn_tracks(&mut d, &[&a, &b], &NO_VERIFY, &AtomicBool::new(false), &mut |e| events.push(e)).unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::Log(l) if l.starts_with("Track 2 of 2"))));
        assert!(events.iter().any(|e| matches!(e, Event::Progress { done: 20, total: 20 })));
    }

    #[test]
    fn open_disc_needs_an_image_laid_out_for_it() {
        let mut di = vec![0u8; 34];
        di[2] = 0x01 | (1 << 2);
        di[6] = 2;
        let mut ti = vec![0u8; 36];
        ti[7] = 0x01;
        ti[12..16].copy_from_slice(&5000u32.to_be_bytes());
        ti[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        let mock = with_profile(blank_bd_r(), 0x0011)
            .on_opcode(op::READ_DISC_INFORMATION, Reply::Data(di))
            .on_opcode(op::READ_TRACK_INFORMATION, Reply::Data(ti))
            .on_opcode(op::READ_TOC_PMA_ATIP, Reply::Data(vec![0, 10, 1, 1, 0, 0x14, 1, 0, 0, 0, 0, 0]));
        let mut d = Drive::new(Box::new(ready_to_write(mock)));
        let t = inspect_target(&mut d).unwrap();
        assert_eq!((t.start_lba, t.last_session_start), (5000, Some(0)));
        let e = burn(&mut d, &zeros(10), &NO_VERIFY, &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert!(e.to_string().contains("add a session"), "{e}");
        let mut img = zeros(10);
        img.start_lba = 5000;
        burn(&mut d, &img, &NO_VERIFY, &AtomicBool::new(false), &mut |_| {}).unwrap();
    }

    #[test]
    fn blank_bd_r_is_a_sequential_target() {
        let mut d = Drive::new(Box::new(blank_bd_r()));
        let t = inspect_target(&mut d).unwrap();
        assert_eq!(t.profile, Profile::BD_R_SRM);
        assert_eq!(t.capacity_sectors, 12_219_392);
        assert_eq!(t.recording, Recording::Sequential);
    }

    #[test]
    fn non_blank_bd_r_is_rejected() {
        let mut di = vec![0u8; 34];
        di[2] = 0x0E;
        let mock = blank_bd_r().on_opcode(op::READ_DISC_INFORMATION, Reply::Data(di));
        let mut d = Drive::new(Box::new(mock));
        assert!(matches!(inspect_target(&mut d), Err(BurnError::Media(_))));
    }

    #[test]
    fn burn_writes_every_sector_then_closes() {
        let mut img = Image::default();
        img.push(bc_fs::Chunk::Zero(70));
        let mock = blank_bd_r()
            .on_opcode(op::TEST_UNIT_READY, Reply::Data(vec![]))
            .on_opcode(op::PREVENT_ALLOW_MEDIUM_REMOVAL, Reply::Data(vec![]))
            .on_opcode(op::SET_CD_SPEED, Reply::Data(vec![]))
            .on_opcode(op::WRITE_10, Reply::Data(vec![]))
            .on_opcode(op::SYNCHRONIZE_CACHE, Reply::Data(vec![]))
            .on_opcode(op::CLOSE_TRACK_SESSION, Reply::Data(vec![]));
        let mut d = Drive::new(Box::new(mock));
        let mut events = Vec::new();
        burn(
            &mut d,
            &img,
            &BurnSettings {
                write_kbs: None,
                finalize: true,
                verify: false,
            },
            &AtomicBool::new(false),
            &mut |e| events.push(e),
        )
        .unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::Progress { done: 70, total: 70 })));
        assert!(events.iter().any(|e| matches!(e, Event::Log(l) if l == "Disc finalized")));
    }
}
