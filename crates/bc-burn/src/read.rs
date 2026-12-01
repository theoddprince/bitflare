//! Reads a data disc sector by sector into an image file (or just a checksum).
//!
//! Only unprotected 2048-byte data discs are read. Copy-protected media (CSS, CPRM,
//! AACS) are refused up front, and any sector the drive reports as protected stops the job.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bc_drive::{DiscStatus, Drive, MediaFamily, MediaState, Profile};
use bc_fs::SECTOR;
use bc_fs::checksum::Sha256Writer;
use bc_scsi::cdb;
use bc_scsi::{DataDir, ScsiError, Sense, sense};

use crate::{BLOCKS_PER_CMD, BurnError, Event, Phase, Result, run_patiently};

/// How many times a failing read is retried before giving up on a sector.
const RETRIES: u32 = 4;
/// TAO-written CD tracks end in two run-out sectors that the TOC counts but no drive can read.
const CD_RUN_OUT: u64 = 2;

#[derive(Debug, Clone)]
pub struct SourceDisc {
    pub profile: Profile,
    pub sectors: u64,
}

impl SourceDisc {
    pub fn bytes(&self) -> u64 {
        self.sectors * SECTOR
    }
}

#[derive(Debug, Clone)]
pub struct ReadSummary {
    pub sectors: u64,
    pub sha256: String,
}

fn protected(what: &str) -> BurnError {
    BurnError::Protected(format!(
        "This disc is protected by {what}. Bitflare does not read or copy copy-protected discs."
    ))
}

/// Copy protection key exchange / authentication failures (ASC 6Fh).
fn is_protection_error(s: &Sense) -> bool {
    s.asc == 0x6F
}

/// Checks that the inserted disc can be read to an image and returns how many sectors it holds.
pub fn inspect_source(drive: &mut Drive) -> Result<SourceDisc> {
    match drive.media_state()? {
        MediaState::Ready => {}
        MediaState::NoMedium => return Err(BurnError::Media("No disc in the drive.".into())),
        MediaState::BecomingReady => return Err(BurnError::Media("The disc is still spinning up. Try again in a moment.".into())),
        MediaState::NotReady(s) => return Err(BurnError::Media(format!("The drive is not ready ({s})."))),
    }
    let (profile, _) = drive.profiles()?;
    if profile == Profile::NONE {
        return Err(BurnError::Media("No disc in the drive.".into()));
    }
    if let Ok(di) = drive.disc_info()
        && di.status == DiscStatus::Empty
    {
        return Err(BurnError::Media(format!("The {} is blank; there is nothing to read.", profile.name())));
    }
    match profile.family() {
        MediaFamily::Dvd => {
            if let Ok(p) = drive.dvd_copy_protection()
                && p.is_protected()
            {
                return Err(protected(p.name()));
            }
        }
        MediaFamily::Bd if profile == Profile::BD_ROM => {
            // Pressed Blu-ray discs are AACS-protected as a rule; recordable BDs are not.
            return Err(protected("AACS (pressed Blu-ray disc)"));
        }
        MediaFamily::Cd => return inspect_cd(drive, profile),
        _ => {}
    }
    let cap = drive.capacity()?;
    if cap.block_len != SECTOR as u32 {
        return Err(BurnError::Media(format!("Unexpected sector size {} bytes; expected 2048.", cap.block_len)));
    }
    Ok(SourceDisc {
        profile,
        sectors: cap.last_lba as u64 + 1,
    })
}

fn inspect_cd(drive: &mut Drive, profile: Profile) -> Result<SourceDisc> {
    let toc = drive.toc()?;
    if toc.tracks.iter().any(|t| !t.is_data()) {
        return Err(BurnError::Media(
            "This is an audio or mixed-mode CD. Reading it needs raw CD extraction, which comes with Rip Audio CD and Copy Disc.".into(),
        ));
    }
    let lengths = toc.track_lengths();
    match lengths.as_slice() {
        [(_, len)] if toc.tracks[0].lba == 0 => Ok(SourceDisc {
            profile,
            sectors: *len as u64,
        }),
        _ => Err(BurnError::Media(format!(
            "This CD has {} tracks or sessions. Only single-track data CDs can be saved as ISO for now; use Copy Disc for the rest.",
            lengths.len()
        ))),
    }
}

/// Reads `count` sectors at `lba` into `buf`, retrying with growing pauses.
fn read_with_retries(
    drive: &mut Drive,
    lba: u64,
    count: usize,
    buf: &mut [u8],
) -> std::result::Result<(), ScsiError> {
    let mut last = None;
    for attempt in 0..=RETRIES {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(if cfg!(test) { 1 } else { 200 } * attempt as u64));
        }
        match run_patiently(
            drive.transport(),
            &cdb::read_10(lba as u32, count as u16),
            DataDir::In,
            &mut buf[..count * SECTOR as usize],
            Duration::from_secs(60),
            Duration::from_secs(60),
        ) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let fatal = e.sense().is_some_and(|s| is_protection_error(s) || s.key == sense::key::ILLEGAL_REQUEST);
                last = Some(e);
                if fatal {
                    break;
                }
            }
        }
    }
    Err(last.expect("at least one attempt"))
}

/// Reads the whole disc into `out`, returning the sector count and the SHA-256 of what was read.
/// Pass [`std::io::sink`] to only compute the checksum.
pub fn read_disc(
    drive: &mut Drive,
    out: &mut dyn Write,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<ReadSummary> {
    on_event(Event::Phase(Phase::Preparing));
    let src = inspect_source(drive)?;
    let mut total = src.sectors;
    on_event(Event::Log(format!("Source: {} with {} sectors", src.profile.name(), total)));
    let _ = drive.transport().command(&cdb::set_cd_speed(0xFFFF, 0xFFFF), DataDir::None, &mut []);

    on_event(Event::Phase(Phase::Reading));
    let mut hash = Sha256Writer::new();
    let mut buf = vec![0u8; BLOCKS_PER_CMD * SECTOR as usize];
    let mut lba = 0u64;
    let mut last_report = Instant::now();
    let started = Instant::now();
    while lba < total {
        if cancel.load(Ordering::Relaxed) {
            return Err(BurnError::Cancelled);
        }
        let count = (total - lba).min(BLOCKS_PER_CMD as u64) as usize;
        if read_with_retries(drive, lba, count, &mut buf).is_err() {
            // Narrow the failure down to single sectors so the error names the exact one.
            on_event(Event::Log(format!("Read error near sector {lba}; retrying sector by sector")));
            for i in 0..count {
                let s = lba + i as u64;
                let one = &mut buf[i * SECTOR as usize..(i + 1) * SECTOR as usize];
                if let Err(e) = read_with_retries(drive, s, 1, one) {
                    if e.sense().is_some_and(is_protection_error) {
                        return Err(protected("a copy protection system"));
                    }
                    if src.profile.family() == MediaFamily::Cd && total - s <= CD_RUN_OUT {
                        on_event(Event::Log(format!("Sectors {s}-{} are track run-out; the image ends before them", total - 1)));
                        total = s;
                        break;
                    }
                    return Err(BurnError::Read { lba: s as u32, source: e });
                }
            }
        }
        let n = (count.min((total - lba) as usize)) * SECTOR as usize;
        out.write_all(&buf[..n])?;
        hash.write_all(&buf[..n])?;
        lba += (n / SECTOR as usize) as u64;
        if last_report.elapsed() >= Duration::from_millis(250) {
            on_event(Event::Progress { done: lba, total });
            last_report = Instant::now();
        }
    }
    out.flush()?;
    on_event(Event::Progress { done: total, total });
    let sha256 = hash.finish_hex();
    on_event(Event::Log(format!(
        "Read {} sectors in {:.0} s",
        total,
        started.elapsed().as_secs_f64()
    )));
    on_event(Event::Log(format!("SHA-256: {sha256}")));
    Ok(ReadSummary { sectors: total, sha256 })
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

    fn finalized() -> Vec<u8> {
        let mut di = vec![0u8; 34];
        di[2] = 0x0E;
        di
    }

    fn disc(profile: u16, sectors: u32) -> MockTransport {
        let mut cap = (sectors - 1).to_be_bytes().to_vec();
        cap.extend(2048u32.to_be_bytes());
        MockTransport::new()
            .on_opcode(op::TEST_UNIT_READY, Reply::Data(vec![]))
            .on_opcode(op::GET_CONFIGURATION, Reply::Data(config(profile)))
            .on_opcode(op::READ_DISC_INFORMATION, Reply::Data(finalized()))
            .on_opcode(op::READ_DISC_STRUCTURE, Reply::Data(vec![0, 6, 0, 0, 0, 0, 0, 0]))
            .on_opcode(op::READ_CAPACITY, Reply::Data(cap))
            .on_opcode(op::SET_CD_SPEED, Reply::Data(vec![]))
            .on_opcode(op::READ_10, Reply::Data(vec![0xAB; 32 * 2048]))
    }

    #[test]
    fn reads_every_sector_of_a_dvd() {
        let mut d = Drive::new(Box::new(disc(0x001B, 40)));
        let mut out = Vec::new();
        let s = read_disc(&mut d, &mut out, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(s.sectors, 40);
        assert_eq!(out.len(), 40 * 2048);
        assert!(out.iter().all(|&b| b == 0xAB));
        assert_eq!(s.sha256.len(), 64);
    }

    #[test]
    fn css_dvd_is_refused() {
        let mock = disc(0x0010, 40).on_opcode(op::READ_DISC_STRUCTURE, Reply::Data(vec![0, 6, 0, 0, 1, 0, 0, 0]));
        let mut d = Drive::new(Box::new(mock));
        assert!(matches!(inspect_source(&mut d), Err(BurnError::Protected(_))));
    }

    #[test]
    fn pressed_blu_ray_is_refused() {
        let mut d = Drive::new(Box::new(disc(0x0040, 40)));
        assert!(matches!(inspect_source(&mut d), Err(BurnError::Protected(_))));
    }

    #[test]
    fn blank_disc_is_refused() {
        let mock = disc(0x0041, 40).on_opcode(op::READ_DISC_INFORMATION, Reply::Data(vec![0u8; 34]));
        let mut d = Drive::new(Box::new(mock));
        assert!(matches!(inspect_source(&mut d), Err(BurnError::Media(_))));
    }

    #[test]
    fn unreadable_sector_is_named() {
        let mock = disc(0x0041, 40).on_opcode(
            op::READ_10,
            Reply::Check(Sense { key: sense::key::MEDIUM_ERROR, asc: 0x11, ascq: 0 }),
        );
        let mut d = Drive::new(Box::new(mock));
        let e = read_disc(&mut d, &mut std::io::sink(), &AtomicBool::new(false), &mut |_| {}).unwrap_err();
        assert!(matches!(e, BurnError::Read { lba: 0, .. }), "{e}");
    }
}
