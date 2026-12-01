//! 1:1 disc copies, always through a temporary image so a single drive is enough: the
//! source is read completely first, then written to a blank disc (in the same drive after
//! swapping discs, or in a second drive).
//!
//! - Data discs (DVD, Blu-ray, single-track data CD) are copied sector for sector and the
//!   copy is verified against the image.
//! - Audio and mixed-mode CDs are read track by track (audio with secure extraction and
//!   read-offset correction) and written disc-at-once with the same track layout.
//!
//! Copy-protected discs are refused by the same check as image creation.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bc_drive::{Drive, MediaFamily, Profile};
use bc_fs::cd::{CdLayout, CdTrack, RawChunk, TrackKind};
use bc_fs::{Chunk, Image, SECTOR};
use bc_scsi::{DataDir, cdb};

use crate::dao::{self, DaoSettings};
use crate::rip::{self, RipSettings};
use crate::{BLOCKS_PER_CMD, BurnError, BurnSettings, Event, Phase, Result, run_patiently};

/// What was read from the source disc.
pub enum CopyContent {
    /// Sector-exact 2048-byte data, written like an ISO image.
    Data(Image),
    /// A CD written disc-at-once.
    Cd(CdLayout),
}

/// A source disc read into temporary files, ready to be written. The files are deleted
/// when this is dropped.
pub struct DiscCopy {
    pub content: CopyContent,
    pub source: Profile,
    /// Human-readable summary, such as "DVD+R, 4.20 GB" or "audio CD, 12 tracks, 48:10".
    pub summary: String,
    dir: PathBuf,
}

impl Drop for DiscCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl DiscCopy {
    pub fn is_cd_layout(&self) -> bool {
        matches!(self.content, CopyContent::Cd(_))
    }

    /// Space needed on the target, in 2048-byte sectors (CD layouts counted from LBA 0).
    pub fn sectors(&self) -> u64 {
        match &self.content {
            CopyContent::Data(img) => img.sectors(),
            CopyContent::Cd(l) => l.sectors_from_zero(),
        }
    }
}

fn temp_dir(root: &Path) -> std::io::Result<PathBuf> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = root.join(format!("bitflare-copy-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Reads `count` data sectors starting at `start` into `out`. Unreadable sectors within the
/// last `tolerate_tail` sectors end the track early (run-out and link blocks); elsewhere they
/// are errors. Returns the number of sectors written.
fn read_data_track(
    drive: &mut Drive,
    start: u32,
    count: u32,
    tolerate_tail: u32,
    out: &mut dyn Write,
    progress: &mut dyn FnMut(u64),
    cancel: &AtomicBool,
) -> Result<u32> {
    let mut buf = vec![0u8; BLOCKS_PER_CMD * SECTOR as usize];
    let mut done = 0u32;
    while done < count {
        if cancel.load(Ordering::Relaxed) {
            return Err(BurnError::Cancelled);
        }
        let n = (count - done).min(BLOCKS_PER_CMD as u32);
        let lba = start + done;
        let bytes = n as usize * SECTOR as usize;
        let ok = run_patiently(drive.transport(), &cdb::read_10(lba, n as u16), DataDir::In, &mut buf[..bytes], Duration::from_secs(60), Duration::from_secs(60));
        if ok.is_err() {
            // Narrow it down sector by sector; sectors before the bad one are good.
            for i in 0..n {
                let one = &mut buf[i as usize * SECTOR as usize..(i as usize + 1) * SECTOR as usize];
                if let Err(source) = run_patiently(drive.transport(), &cdb::read_10(lba + i, 1), DataDir::In, one, Duration::from_secs(60), Duration::from_secs(60)) {
                    if count - (done + i) <= tolerate_tail {
                        out.write_all(&buf[..i as usize * SECTOR as usize])?;
                        return Ok(done + i);
                    }
                    return Err(BurnError::Read { lba: lba + i, source });
                }
            }
        }
        out.write_all(&buf[..bytes])?;
        done += n;
        progress(n as u64);
    }
    Ok(done)
}

/// Reads the disc in `drive` into a [`DiscCopy`] under `temp_root`.
pub fn read_source(
    drive: &mut Drive,
    rip_settings: &RipSettings,
    temp_root: &Path,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<DiscCopy> {
    on_event(Event::Phase(Phase::Preparing));
    let (profile, _) = drive.profiles()?;
    if profile.family() == MediaFamily::Cd
        && let Ok(disc) = rip::inspect_audio_cd(drive)
    {
        return read_cd_layout(drive, profile, &disc, rip_settings, temp_root, cancel, on_event);
    }
    // Data disc: the same checks (protection, blank, sector size) and reader as
    // "Create image from disc".
    let dir = temp_dir(temp_root)?;
    let path = dir.join("copy.iso");
    let mut file = std::io::BufWriter::with_capacity(4 << 20, std::fs::File::create(&path)?);
    let result = crate::read::read_disc(drive, &mut file, cancel, on_event);
    drop(file);
    let summary = match result {
        Ok(s) => format!("{}, {} sectors, SHA-256 {}", profile.name(), s.sectors, &s.sha256[..16]),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let len = std::fs::metadata(&path)?.len();
    let mut img = Image::default();
    img.push(Chunk::File { path, len });
    Ok(DiscCopy { content: CopyContent::Data(img), source: profile, summary, dir })
}

#[allow(clippy::too_many_arguments)]
fn read_cd_layout(
    drive: &mut Drive,
    profile: Profile,
    disc: &rip::AudioDisc,
    rip_settings: &RipSettings,
    temp_root: &Path,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<DiscCopy> {
    if drive.disc_info().map(|d| d.sessions > 1).unwrap_or(false) {
        return Err(BurnError::Media(
            "This CD has more than one session (for example an Enhanced CD / CD-Extra). Multi-session CDs cannot be copied yet.".into(),
        ));
    }
    let dir = temp_dir(temp_root)?;
    let guard = DirGuard(Some(dir.clone()));
    let c2 = drive.cd_capabilities().map(|c| c.c2_pointers).unwrap_or(false);
    let settings = RipSettings { use_c2: rip_settings.use_c2 && c2, ..*rip_settings };
    on_event(Event::Log(format!(
        "Reading a CD with {} tracks ({} secure audio extraction, read offset {:+})",
        disc.tracks.len(),
        if settings.secure { "with" } else { "without" },
        settings.read_offset
    )));
    on_event(Event::Phase(Phase::Reading));
    let total: u64 = disc.tracks.iter().map(|t| t.sectors as u64).sum();
    let mut done = 0u64;
    let mut layout = CdLayout::default();
    let mut suspicious = 0usize;
    for (i, t) in disc.tracks.iter().enumerate() {
        let file = dir.join(format!("{:02}.{}", t.number, if t.audio { "pcm" } else { "data" }));
        let mut out = std::io::BufWriter::new(std::fs::File::create(&file)?);
        let before = done;
        let (kind, sectors) = if t.audio {
            let report = rip::rip_track(drive, disc, t, &settings, &mut |pcm| out.write_all(pcm), cancel, &mut |e| match e {
                Event::Progress { done: d, .. } => on_event(Event::Progress { done: before + d, total }),
                other => on_event(other),
            })?;
            suspicious += report.suspicious.len();
            (TrackKind::Audio, t.sectors as u64)
        } else {
            // A data track followed by an audio track ends with that track's 2-second pregap,
            // written in the data mode but often unreadable; it is regenerated on writing.
            let followed_by_audio = disc.tracks.get(i + 1).is_some_and(|n| n.audio);
            let want = if followed_by_audio { t.sectors.saturating_sub(150) } else { t.sectors };
            let mut progressed = 0;
            let n = read_data_track(drive, t.start, want, 2 + 5, &mut out, &mut |k| {
                progressed += k;
                on_event(Event::Progress { done: before + progressed, total });
            }, cancel)?;
            (TrackKind::Data, n as u64)
        };
        out.flush()?;
        drop(out);
        let stride = kind.sector_bytes() as u64;
        layout.tracks.push(CdTrack {
            kind,
            pregap: 0,
            body: vec![RawChunk::File { path: file, offset: 0, stride, skip: 0, sectors }],
            isrc: None,
            title: None,
            performer: None,
        });
        done += t.sectors as u64;
        on_event(Event::Progress { done, total });
    }
    layout.normalize();
    let audio = disc.tracks.iter().filter(|t| t.audio).count();
    let minutes = layout.audio_seconds() / 60.0;
    let summary = if audio == disc.tracks.len() {
        format!("audio CD, {audio} tracks, {:.0}:{:02.0}", minutes.floor(), (minutes.fract() * 60.0).floor())
    } else {
        format!("mixed-mode CD, {} tracks ({audio} audio), {minutes:.1} minutes", disc.tracks.len())
    };
    if suspicious > 0 {
        on_event(Event::Log(format!("Warning: {suspicious} audio sectors did not read consistently; the copy may contain clicks there")));
    }
    let dir = guard.keep();
    Ok(DiscCopy { content: CopyContent::Cd(layout), source: profile, summary, dir })
}

/// Deletes a temporary folder unless [`DirGuard::keep`] is called.
struct DirGuard(Option<PathBuf>);

impl DirGuard {
    fn keep(mut self) -> PathBuf {
        self.0.take().expect("kept once")
    }
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        if let Some(d) = &self.0 {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CopyWriteSettings {
    pub write_kbs: Option<u16>,
    /// Data copies: read the copy back and compare it with the image.
    pub verify: bool,
    /// CD layouts: simulate with the laser off.
    pub simulate: bool,
}

/// Writes a [`DiscCopy`] to the blank disc in `drive`.
pub fn write_copy(
    drive: &mut Drive,
    copy: &DiscCopy,
    settings: &CopyWriteSettings,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<()> {
    match &copy.content {
        CopyContent::Data(img) => {
            let s = BurnSettings { write_kbs: settings.write_kbs, finalize: true, verify: settings.verify };
            crate::burn(drive, img, &s, cancel, on_event)
        }
        CopyContent::Cd(layout) => {
            let s = DaoSettings { write_kbs: settings.write_kbs, test_write: settings.simulate };
            dao::burn_dao(drive, layout, &s, cancel, on_event)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc_scsi::cdb::op;
    use bc_scsi::mock::{MockTransport, Reply};

    fn config(profile: u16) -> Vec<u8> {
        let p = profile.to_be_bytes();
        let mut c = vec![0, 0, 0, 12, 0, 0, p[0], p[1]];
        c.extend([0x00, 0x00, 0x03, 4, p[0], p[1], 0x01, 0]);
        c
    }

    /// A mixed-mode CD: data track 1 (300 sectors incl. the next pregap), audio track 2.
    fn mixed_cd() -> MockTransport {
        let mut toc = vec![0, 26, 1, 2];
        toc.extend([0, 0x14, 1, 0, 0, 0, 0, 0]);
        toc.extend([0, 0x10, 2, 0, 0, 0, 0x01, 0x2C]);
        toc.extend([0, 0x10, 0xAA, 0, 0, 0, 0x01, 0x90]);
        let mut di = vec![0u8; 34];
        di[2] = 0x0E;
        di[4] = 1;
        MockTransport::new()
            .on_opcode(op::TEST_UNIT_READY, Reply::Data(vec![]))
            .on_opcode(op::GET_CONFIGURATION, Reply::Data(config(0x0008)))
            .on_opcode(op::READ_TOC_PMA_ATIP, Reply::Data(toc))
            .on_opcode(op::READ_DISC_INFORMATION, Reply::Data(di))
            .on_opcode(op::MODE_SENSE_10, Reply::Check(bc_scsi::Sense { key: 5, asc: 0x24, ascq: 0 }))
            .compute(op::READ_10, |cdb| Reply::Data(vec![0xDA; cdb[8] as usize * 2048]))
            .compute(op::READ_CD, |cdb| Reply::Data(vec![0xA0; cdb[8] as usize * 2352]))
    }

    #[test]
    fn mixed_mode_cd_becomes_a_cd_layout() {
        let mut d = Drive::new(Box::new(mixed_cd()));
        let root = std::env::temp_dir();
        let copy = read_source(&mut d, &RipSettings::default(), &root, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let CopyContent::Cd(layout) = &copy.content else { panic!("expected a CD layout") };
        let t: Vec<_> = layout.tracks.iter().map(|t| (t.kind, t.pregap, t.body_sectors())).collect();
        // Data track without the audio pregap it contained; the audio track gets it back.
        assert_eq!(t, [(TrackKind::Data, 150, 150), (TrackKind::Audio, 150, 100)]);
        assert!(copy.summary.starts_with("mixed-mode CD"), "{}", copy.summary);
        let dir = copy.dir.clone();
        assert!(dir.exists());
        drop(copy);
        assert!(!dir.exists(), "temporary files are removed");
    }

    #[test]
    fn data_dvd_is_copied_through_an_image() {
        let mut cap = 39u32.to_be_bytes().to_vec();
        cap.extend(2048u32.to_be_bytes());
        let mut di = vec![0u8; 34];
        di[2] = 0x0E;
        let mock = MockTransport::new()
            .on_opcode(op::TEST_UNIT_READY, Reply::Data(vec![]))
            .on_opcode(op::GET_CONFIGURATION, Reply::Data(config(0x001B)))
            .on_opcode(op::READ_DISC_INFORMATION, Reply::Data(di))
            .on_opcode(op::READ_DISC_STRUCTURE, Reply::Data(vec![0, 6, 0, 0, 0, 0, 0, 0]))
            .on_opcode(op::READ_CAPACITY, Reply::Data(cap))
            .on_opcode(op::SET_CD_SPEED, Reply::Data(vec![]))
            .on_opcode(op::READ_10, Reply::Data(vec![0x5A; 32 * 2048]));
        let mut d = Drive::new(Box::new(mock));
        let copy = read_source(&mut d, &RipSettings::default(), &std::env::temp_dir(), &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert!(!copy.is_cd_layout());
        assert_eq!(copy.sectors(), 40);
        assert!(copy.summary.starts_with("DVD+R, 40 sectors"));
    }
}
