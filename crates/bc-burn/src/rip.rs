//! Audio CD extraction ("ripping") with error detection.
//!
//! - **Read offset correction:** drives return audio shifted by a fixed number of samples.
//!   Each track is cut at exactly the right sample; samples that would come from before the
//!   start or past the end of the disc are silence, as other rippers do.
//! - **Secure mode:** every block is read at least twice, with the drive's cache flushed in
//!   between, and must come back identical with no C2 errors. Otherwise it is read again,
//!   up to the retry limit, and each sector takes the version seen most often. Sectors that
//!   never read the same way twice are reported as suspicious.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bc_drive::{Drive, MediaFamily, MediaState};
use bc_scsi::{DataDir, cdb};

use crate::{BurnError, Event, Phase, Result};

pub const SECTOR: usize = 2352;
const C2: usize = 294;
pub const FRAMES_PER_SECTOR: i64 = 588;
/// Sectors per READ CD command.
const BLOCK: usize = 26;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RipSettings {
    /// Read every block at least twice and compare.
    pub secure: bool,
    /// Ask the drive for C2 error pointers. Only set it for drives that support them.
    pub use_c2: bool,
    /// Drive read offset in samples (e.g. +6 for many LG / HL-DT-ST drives).
    pub read_offset: i32,
    /// Extra reads of a block that did not verify.
    pub max_retries: u32,
}

impl Default for RipSettings {
    fn default() -> Self {
        RipSettings { secure: true, use_c2: true, read_offset: 0, max_retries: 20 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdTrackInfo {
    pub number: u8,
    pub start: u32,
    pub sectors: u32,
    pub audio: bool,
    pub pre_emphasis: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDisc {
    pub tracks: Vec<CdTrackInfo>,
    pub leadout: u32,
}

impl AudioDisc {
    pub fn toc(&self) -> bc_meta::DiscToc {
        bc_meta::DiscToc {
            tracks: self.tracks.iter().map(|t| bc_meta::TocTrack { number: t.number, lba: t.start, audio: t.audio }).collect(),
            leadout: self.leadout,
        }
    }

    pub fn audio_tracks(&self) -> impl Iterator<Item = &CdTrackInfo> {
        self.tracks.iter().filter(|t| t.audio)
    }
}

/// Reads the table of contents of the inserted audio CD.
pub fn inspect_audio_cd(drive: &mut Drive) -> Result<AudioDisc> {
    match drive.media_state()? {
        MediaState::Ready => {}
        MediaState::NoMedium => return Err(BurnError::Media("No disc in the drive.".into())),
        MediaState::BecomingReady => return Err(BurnError::Media("The disc is still spinning up. Try again in a moment.".into())),
        MediaState::NotReady(s) => return Err(BurnError::Media(format!("The drive is not ready ({s})."))),
    }
    let (profile, _) = drive.profiles()?;
    if profile.family() != MediaFamily::Cd {
        return Err(BurnError::Media(format!("This is a {}, not an audio CD.", profile.name())));
    }
    let toc = drive.toc()?;
    let leadout = toc.leadout.map(|l| l.lba).ok_or_else(|| BurnError::Media("The disc has no lead-out in its table of contents.".into()))?;
    let lengths = toc.track_lengths();
    let tracks: Vec<CdTrackInfo> = toc
        .tracks
        .iter()
        .zip(lengths)
        .map(|(t, (_, len))| CdTrackInfo { number: t.number, start: t.lba, sectors: len, audio: !t.is_data(), pre_emphasis: t.pre_emphasis() })
        .collect();
    if !tracks.iter().any(|t| t.audio) {
        return Err(BurnError::Media("This CD has no audio tracks. Save data CDs as images on the Disc Images page.".into()));
    }
    Ok(AudioDisc { tracks, leadout })
}

/// What a rip of one track found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackReport {
    pub samples: u64,
    /// Blocks that needed more than the minimum number of reads.
    pub retried_blocks: u32,
    /// Sectors (absolute LBA) that never read consistently.
    pub suspicious: Vec<i64>,
    pub c2_errors: u32,
    /// Peak sample level, 0.0 to 1.0.
    pub peak: f32,
}

/// One read of a block: the audio, and per sector whether C2 flagged an error.
struct Read {
    audio: Vec<u8>,
    c2_bad: Vec<bool>,
}

fn read_once(drive: &mut Drive, lba: i64, count: usize, c2: bool) -> std::result::Result<Read, bc_scsi::ScsiError> {
    let stride = SECTOR + if c2 { C2 } else { 0 };
    let mut buf = vec![0u8; count * stride];
    drive
        .transport()
        .command(&cdb::read_cd_audio(lba as i32, count as u32, c2), DataDir::In, &mut buf)?;
    let mut audio = Vec::with_capacity(count * SECTOR);
    let mut c2_bad = Vec::with_capacity(count);
    for s in buf.chunks(stride) {
        audio.extend_from_slice(&s[..SECTOR]);
        c2_bad.push(c2 && s[SECTOR..].iter().any(|&b| b != 0));
    }
    Ok(Read { audio, c2_bad })
}

/// Reads one far-away sector so the next read of `lba` cannot come from the drive's cache.
fn flush_cache(drive: &mut Drive, lba: i64, leadout: u32) {
    let far = if lba > leadout as i64 / 2 { 0 } else { leadout as i64 - 1 };
    let _ = read_once(drive, far, 1, false);
}

/// Reads `count` sectors at `lba` (all inside the disc) according to the settings.
fn read_block(
    drive: &mut Drive,
    lba: i64,
    count: usize,
    settings: &RipSettings,
    c2: bool,
    leadout: u32,
    report: &mut TrackReport,
) -> Vec<u8> {
    let first = read_once(drive, lba, count, c2);
    if let Ok(r) = &first
        && !settings.secure
        && !r.c2_bad.iter().any(|&b| b)
    {
        return first.expect("checked").audio;
    }
    // Votes per sector: version -> (times seen, times seen without a C2 error).
    let mut votes: Vec<HashMap<Vec<u8>, (u32, u32)>> = vec![HashMap::new(); count];
    let tally = |r: &Read, votes: &mut Vec<HashMap<Vec<u8>, (u32, u32)>>| {
        for (i, v) in votes.iter_mut().enumerate() {
            let e = v.entry(r.audio[i * SECTOR..(i + 1) * SECTOR].to_vec()).or_default();
            e.0 += 1;
            if !r.c2_bad[i] {
                e.1 += 1;
            }
        }
    };
    let settled = |votes: &Vec<HashMap<Vec<u8>, (u32, u32)>>| votes.iter().all(|v| v.values().any(|&(_, clean)| clean >= 2));
    if let Ok(r) = &first {
        report.c2_errors += r.c2_bad.iter().filter(|&&b| b).count() as u32;
        tally(r, &mut votes);
    }
    let attempts = 1 + settings.max_retries;
    let mut reads = 1;
    while reads < attempts.max(2) {
        flush_cache(drive, lba, leadout);
        if let Ok(r) = read_once(drive, lba, count, c2) {
            report.c2_errors += r.c2_bad.iter().filter(|&&b| b).count() as u32;
            tally(&r, &mut votes);
        }
        reads += 1;
        if settled(&votes) {
            break;
        }
    }
    if reads > 2 {
        report.retried_blocks += 1;
    }
    let mut out = Vec::with_capacity(count * SECTOR);
    for (i, v) in votes.iter().enumerate() {
        let best = v.iter().max_by_key(|(_, (seen, clean))| (*clean, *seen));
        match best {
            Some((data, (_, clean))) => {
                if *clean < 2 {
                    report.suspicious.push(lba + i as i64);
                }
                out.extend_from_slice(data);
            }
            None => {
                report.suspicious.push(lba + i as i64);
                out.extend(std::iter::repeat_n(0u8, SECTOR));
            }
        }
    }
    out
}

/// Rips one audio track, passing 16-bit stereo PCM to `sink` in order.
pub fn rip_track(
    drive: &mut Drive,
    disc: &AudioDisc,
    track: &CdTrackInfo,
    settings: &RipSettings,
    sink: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<TrackReport> {
    let c2 = settings.use_c2;
    let offset = settings.read_offset as i64;
    // The track's samples, in the drive's (shifted) numbering.
    let want_start = track.start as i64 * FRAMES_PER_SECTOR + offset;
    let want_end = (track.start + track.sectors) as i64 * FRAMES_PER_SECTOR + offset;
    let first_sector = want_start.div_euclid(FRAMES_PER_SECTOR);
    let last_sector = (want_end + FRAMES_PER_SECTOR - 1).div_euclid(FRAMES_PER_SECTOR);
    let mut report = TrackReport { samples: (want_end - want_start) as u64, ..Default::default() };
    let total = (last_sector - first_sector) as u64;
    let started = Instant::now();
    let mut last_progress = Instant::now();
    let mut peak = 0i32;

    let mut lba = first_sector;
    while lba < last_sector {
        if cancel.load(Ordering::Relaxed) {
            return Err(BurnError::Cancelled);
        }
        let count = BLOCK.min((last_sector - lba) as usize);
        // Sectors outside the disc read as silence; only the inside part goes to the drive.
        let inside_from = lba.max(0);
        let inside_to = (lba + count as i64).min(disc.leadout as i64);
        let mut block = vec![0u8; count * SECTOR];
        if inside_to > inside_from {
            let n = (inside_to - inside_from) as usize;
            let data = read_block(drive, inside_from, n, settings, c2, disc.leadout, &mut report);
            let at = (inside_from - lba) as usize * SECTOR;
            block[at..at + n * SECTOR].copy_from_slice(&data);
        }
        // Keep only the samples of this track.
        let block_start = lba * FRAMES_PER_SECTOR;
        let from = (want_start.max(block_start) - block_start) as usize * 4;
        let to = (want_end.min(block_start + count as i64 * FRAMES_PER_SECTOR) - block_start) as usize * 4;
        let part = &block[from..to];
        for s in part.as_chunks::<2>().0 {
            peak = peak.max((i16::from_le_bytes(*s) as i32).abs());
        }
        sink(part)?;
        lba += count as i64;
        if last_progress.elapsed() >= Duration::from_millis(250) {
            on_event(Event::Progress { done: (lba - first_sector) as u64, total });
            last_progress = Instant::now();
        }
    }
    on_event(Event::Progress { done: total, total });
    report.peak = peak as f32 / 32768.0;
    let secs = started.elapsed().as_secs_f64().max(0.001);
    on_event(Event::Log(format!(
        "Track {}: {} sectors in {:.0} s ({:.1}x){}{}",
        track.number,
        track.sectors,
        secs,
        track.sectors as f64 / 75.0 / secs,
        if report.retried_blocks > 0 { format!(", {} blocks re-read", report.retried_blocks) } else { String::new() },
        if report.suspicious.is_empty() { String::new() } else { format!(", {} SUSPICIOUS sectors", report.suspicious.len()) }
    )));
    Ok(report)
}

/// Phase marker for callers that drive several tracks.
pub fn ripping_phase(on_event: &mut dyn FnMut(Event)) {
    on_event(Event::Phase(Phase::Ripping));
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc_scsi::cdb::op;
    use bc_scsi::mock::{MockTransport, Reply};
    use std::sync::{Arc, Mutex};

    /// Every sample encodes its own absolute position, so offsets are easy to check.
    fn sample_at(pos: i64) -> [u8; 4] {
        (pos as u32).to_le_bytes()
    }

    fn sector(lba: i64) -> Vec<u8> {
        (0..FRAMES_PER_SECTOR).flat_map(|i| sample_at(lba * FRAMES_PER_SECTOR + i)).collect()
    }

    fn cd(flaky: Option<i64>) -> (MockTransport, Arc<Mutex<u32>>) {
        let reads = Arc::new(Mutex::new(0u32));
        let r = reads.clone();
        let mock = MockTransport::new().compute(op::READ_CD, move |cdb| {
            let lba = i32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]) as i64;
            let n = u32::from_be_bytes([0, cdb[6], cdb[7], cdb[8]]) as i64;
            let c2 = cdb[9] & 0x02 != 0;
            let mut out = Vec::new();
            let mut count = r.lock().unwrap();
            *count += 1;
            for s in lba..lba + n {
                let mut data = sector(s);
                if Some(s) == flaky {
                    // A different random-looking version every time.
                    data[100] = (*count % 251) as u8;
                }
                out.extend(data);
                if c2 {
                    out.extend(vec![0u8; C2]);
                }
            }
            Reply::Data(out)
        });
        (mock, reads)
    }

    fn disc() -> AudioDisc {
        AudioDisc {
            tracks: vec![
                CdTrackInfo { number: 1, start: 0, sectors: 40, audio: true, pre_emphasis: false },
                CdTrackInfo { number: 2, start: 40, sectors: 30, audio: true, pre_emphasis: false },
            ],
            leadout: 70,
        }
    }

    fn rip(mock: MockTransport, track: usize, settings: RipSettings) -> (Vec<u8>, TrackReport) {
        let mut d = Drive::new(Box::new(mock));
        let disc = disc();
        let mut out = Vec::new();
        let r = rip_track(&mut d, &disc, &disc.tracks[track], &settings, &mut |p| {
            out.extend_from_slice(p);
            Ok(())
        }, &AtomicBool::new(false), &mut |_| {})
        .unwrap();
        (out, r)
    }

    #[test]
    fn positive_offset_shifts_and_pads_past_the_end() {
        let settings = RipSettings { read_offset: 6, ..Default::default() };
        let (out, r) = rip(cd(None).0, 1, settings);
        assert_eq!(r.samples, 30 * 588);
        assert_eq!(out.len(), 30 * 588 * 4);
        // The first sample is the drive's sample 40*588 + 6.
        assert_eq!(&out[..4], &sample_at(40 * 588 + 6));
        // The last 6 samples would come from past the lead-out: silence.
        assert!(out[out.len() - 24..].iter().all(|&b| b == 0));
        assert_eq!(&out[out.len() - 28..out.len() - 24], &sample_at(70 * 588 - 1));
    }

    #[test]
    fn negative_offset_pads_before_the_start() {
        let settings = RipSettings { read_offset: -30, secure: false, ..Default::default() };
        let (out, _) = rip(cd(None).0, 0, settings);
        assert!(out[..30 * 4].iter().all(|&b| b == 0));
        assert_eq!(&out[30 * 4..31 * 4], &sample_at(0));
    }

    #[test]
    fn secure_mode_reads_twice_and_flags_unstable_sectors() {
        let (mock, reads) = cd(None);
        let (_, r) = rip(mock, 1, RipSettings::default());
        assert!(r.suspicious.is_empty());
        // 2 blocks (26 + 4 sectors), each read twice plus a cache-flush read in between.
        assert_eq!(*reads.lock().unwrap(), 2 * 3);

        let (mock, _) = cd(Some(45));
        let (out, r) = rip(mock, 1, RipSettings { max_retries: 5, ..Default::default() });
        assert_eq!(r.suspicious, vec![45]);
        assert_eq!(r.retried_blocks, 1);
        assert_eq!(out.len(), 30 * 588 * 4);
    }
}
