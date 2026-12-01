//! Rips a whole audio CD to files: one WAV or FLAC per track, tagged, with a cue sheet and a
//! log that records every checksum and problem.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use bc_audio::encode::{AudioWriter, Format, Tags};
use bc_drive::Drive;
use bc_meta::Crc32;
use bc_meta::accuraterip::{ArResult, TrackCrc};

use crate::rip::{self, AudioDisc, RipSettings, TrackReport};
use crate::{BurnError, Event, Result};

/// Names for the album and its tracks (from CD-Text, MusicBrainz, or typed in).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlbumInfo {
    pub album: String,
    pub artist: String,
    pub date: Option<String>,
    /// `(title, artist)` per audio track, in disc order.
    pub tracks: Vec<(String, String)>,
}

impl AlbumInfo {
    fn track(&self, i: usize, number: u8) -> (String, String) {
        let (t, a) = self.tracks.get(i).cloned().unwrap_or_default();
        (
            if t.is_empty() { format!("Track {number:02}") } else { t },
            if a.is_empty() { self.artist.clone() } else { a },
        )
    }
}

#[derive(Debug, Clone)]
pub struct AlbumRip {
    pub rip: RipSettings,
    pub format: Format,
    /// The album folder is created inside this one.
    pub output_root: PathBuf,
    /// Track numbers to rip; empty for every audio track.
    pub only: Vec<u8>,
    pub info: AlbumInfo,
    /// AccurateRip database entries, when they were looked up.
    pub accuraterip: Option<ArResult>,
    /// Drive model, for the log.
    pub drive_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackResult {
    pub number: u8,
    pub file: PathBuf,
    pub report: TrackReport,
    pub crc32: u32,
    pub ar_v1: u32,
    pub ar_v2: u32,
    /// Confidence of an AccurateRip match; `None` when the disc or track did not match.
    pub ar_confidence: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlbumResult {
    pub folder: PathBuf,
    pub tracks: Vec<TrackResult>,
    pub log_path: PathBuf,
}

impl AlbumResult {
    pub fn suspicious(&self) -> usize {
        self.tracks.iter().map(|t| t.report.suspicious.len()).sum()
    }

    pub fn accurate(&self) -> usize {
        self.tracks.iter().filter(|t| t.ar_confidence.is_some()).count()
    }
}

/// Makes a string safe as a Windows, macOS and Linux file name.
pub fn safe_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let t = cleaned.trim().trim_end_matches('.').trim();
    let t: String = t.chars().take(120).collect();
    if t.is_empty() { "_".into() } else { t }
}

fn msf(sectors: u64) -> String {
    format!("{:02}:{:02}:{:02}", sectors / 4500, sectors / 75 % 60, sectors % 75)
}

pub fn rip_album(
    drive: &mut Drive,
    disc: &AudioDisc,
    job: &AlbumRip,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<AlbumResult> {
    let folder_name = match (job.info.artist.is_empty(), job.info.album.is_empty()) {
        (false, false) => format!("{} - {}", job.info.artist, job.info.album),
        (true, false) => job.info.album.clone(),
        (false, true) => format!("{} - Audio CD", job.info.artist),
        (true, true) => "Audio CD".into(),
    };
    let folder = job.output_root.join(safe_name(&folder_name));
    std::fs::create_dir_all(&folder)?;
    let c2_supported = drive.cd_capabilities().map(|c| c.c2_pointers).unwrap_or(false);
    on_event(Event::Log(format!(
        "{} mode, read offset {:+} samples, C2 error pointers {}",
        if job.rip.secure { "Secure" } else { "Fast" },
        job.rip.read_offset,
        if job.rip.use_c2 && c2_supported { "on" } else { "off (not supported)" }
    )));
    rip::ripping_phase(on_event);
    let settings = RipSettings { use_c2: job.rip.use_c2 && c2_supported, ..job.rip };

    let audio: Vec<_> = disc.audio_tracks().cloned().collect();
    let first_number = audio.first().map(|t| t.number).unwrap_or(1);
    let last_number = audio.last().map(|t| t.number).unwrap_or(1);
    let chosen: Vec<_> = audio.iter().enumerate().filter(|(_, t)| job.only.is_empty() || job.only.contains(&t.number)).collect();
    let total_sectors: u64 = chosen.iter().map(|(_, t)| t.sectors as u64).sum();
    let mut done_sectors = 0u64;
    let mut results = Vec::new();
    for (i, track) in &chosen {
        let (title, artist) = job.info.track(*i, track.number);
        let file = folder.join(format!("{:02} - {}.{}", track.number, safe_name(&title), job.format.extension()));
        on_event(Event::Log(format!("Track {:02}: {}", track.number, file.file_name().unwrap_or_default().to_string_lossy())));
        let tags = Tags {
            title: Some(title.clone()),
            artist: Some(artist),
            album: Some(job.info.album.clone()).filter(|s| !s.is_empty()),
            album_artist: Some(job.info.artist.clone()).filter(|s| !s.is_empty()),
            track: Some(track.number as u32),
            track_total: Some(audio.len() as u32),
            date: job.info.date.clone(),
            isrc: None,
        };
        let mut writer = AudioWriter::create(&file, job.format, &tags)?;
        let samples = track.sectors as u64 * rip::FRAMES_PER_SECTOR as u64;
        let mut ar = TrackCrc::new(samples, track.number == first_number, track.number == last_number);
        let mut crc = Crc32::default();
        let before = done_sectors;
        let report = rip::rip_track(
            drive,
            disc,
            track,
            &settings,
            &mut |pcm| {
                ar.update(pcm);
                crc.update(pcm);
                writer.write_pcm(pcm)
            },
            cancel,
            &mut |e| match e {
                Event::Progress { done, .. } => on_event(Event::Progress { done: before + done, total: total_sectors }),
                other => on_event(other),
            },
        );
        let report = match report {
            Ok(r) => r,
            Err(e) => {
                drop(writer);
                let _ = std::fs::remove_file(&file);
                return Err(e);
            }
        };
        writer.finish()?;
        done_sectors += track.sectors as u64;
        let (ar_v1, ar_v2) = ar.finish();
        let index = disc.audio_tracks().position(|t| t.number == track.number).unwrap_or(0);
        let ar_confidence = job.accuraterip.as_ref().and_then(|db| db.confidence(index, ar_v1, ar_v2));
        on_event(Event::Log(format!(
            "  CRC32 {:08X}, AccurateRip {:08X}/{:08X}: {}",
            crc.finish(),
            ar_v1,
            ar_v2,
            match (&job.accuraterip, ar_confidence) {
                (_, Some(c)) => format!("accurately ripped (confidence {c})"),
                (Some(_), None) => "not matched".into(),
                (None, _) => "not checked".into(),
            }
        )));
        results.push(TrackResult { number: track.number, file, report, crc32: crc.finish(), ar_v1, ar_v2, ar_confidence });
    }

    write_cue(&folder, &folder_name, job, &results)?;
    let log_path = folder.join(format!("{}.log", safe_name(&folder_name)));
    std::fs::write(&log_path, log_text(disc, job, &results))?;
    on_event(Event::Log(format!("Saved to {}", folder.display())));
    Ok(AlbumResult { folder, tracks: results, log_path })
}

fn write_cue(folder: &Path, name: &str, job: &AlbumRip, results: &[TrackResult]) -> Result<()> {
    let mut cue = String::new();
    if let Some(d) = &job.info.date {
        let _ = writeln!(cue, "REM DATE {d}");
    }
    let _ = writeln!(cue, "REM COMMENT \"Bitflare {}\"", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(cue, "PERFORMER \"{}\"", job.info.artist.replace('"', "'"));
    let _ = writeln!(cue, "TITLE \"{}\"", job.info.album.replace('"', "'"));
    for (i, r) in results.iter().enumerate() {
        let (title, artist) = job.info.track(i, r.number);
        let file = r.file.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let _ = writeln!(cue, "FILE \"{file}\" WAVE");
        let _ = writeln!(cue, "  TRACK {:02} AUDIO", r.number);
        let _ = writeln!(cue, "    TITLE \"{}\"", title.replace('"', "'"));
        let _ = writeln!(cue, "    PERFORMER \"{}\"", artist.replace('"', "'"));
        let _ = writeln!(cue, "    INDEX 01 00:00:00");
    }
    std::fs::write(folder.join(format!("{}.cue", safe_name(name))), cue).map_err(BurnError::from)
}

fn log_text(disc: &AudioDisc, job: &AlbumRip, results: &[TrackResult]) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "Bitflare {} audio extraction log", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(s);
    let _ = writeln!(s, "{} / {}", job.info.artist, job.info.album);
    let _ = writeln!(s, "Drive: {}", job.drive_name);
    let _ = writeln!(s, "Read mode: {}", if job.rip.secure { "secure" } else { "fast" });
    let _ = writeln!(s, "Read offset correction: {:+} samples", job.rip.read_offset);
    let _ = writeln!(s, "Use C2 error pointers: {}", if job.rip.use_c2 { "yes, if supported" } else { "no" });
    let _ = writeln!(s, "Output: {}", job.format.extension().to_uppercase());
    let _ = writeln!(s);
    let _ = writeln!(s, "TOC");
    let _ = writeln!(s, "  Track |   Start  |  Length  | Start sector | End sector");
    for t in &disc.tracks {
        let _ = writeln!(
            s,
            "  {:>5} | {} | {} | {:>12} | {:>10}{}",
            t.number,
            msf(t.start as u64),
            msf(t.sectors as u64),
            t.start,
            t.start + t.sectors.saturating_sub(1),
            if t.audio { "" } else { "  (data)" }
        );
    }
    let ids = bc_meta::accuraterip::disc_ids(&disc.toc());
    let _ = writeln!(s, "  AccurateRip disc ID {:08x}-{:08x}-{:08x}", ids.id1, ids.id2, ids.cddb);
    let _ = writeln!(s);
    for r in results {
        let _ = writeln!(s, "Track {:02}  {}", r.number, r.file.file_name().unwrap_or_default().to_string_lossy());
        let _ = writeln!(s, "  Peak level {:.1} %", r.report.peak * 100.0);
        let _ = writeln!(s, "  Copy CRC {:08X}", r.crc32);
        let _ = writeln!(
            s,
            "  AccurateRip v1 {:08X}, v2 {:08X}: {}",
            r.ar_v1,
            r.ar_v2,
            match (&job.accuraterip, r.ar_confidence) {
                (_, Some(c)) => format!("accurately ripped (confidence {c})"),
                (Some(_), None) => "no match in the database".into(),
                (None, _) => "database not checked".into(),
            }
        );
        if r.report.c2_errors > 0 {
            let _ = writeln!(s, "  C2 errors reported: {}", r.report.c2_errors);
        }
        if r.report.retried_blocks > 0 {
            let _ = writeln!(s, "  Blocks that needed extra reads: {}", r.report.retried_blocks);
        }
        if r.report.suspicious.is_empty() {
            let _ = writeln!(s, "  Copy OK");
        } else {
            let list: Vec<String> = r.report.suspicious.iter().map(|l| l.to_string()).collect();
            let _ = writeln!(s, "  SUSPICIOUS sectors (did not read the same twice): {}", list.join(", "));
        }
        let _ = writeln!(s);
    }
    let bad: usize = results.iter().map(|r| r.report.suspicious.len()).sum();
    let accurate = results.iter().filter(|r| r.ar_confidence.is_some()).count();
    let _ = writeln!(
        s,
        "{} of {} tracks accurately ripped, {}",
        accurate,
        results.len(),
        if bad == 0 { "no errors".to_string() } else { format!("{bad} suspicious sectors") }
    );
    s
}

/// Album names from the disc's CD-Text, when it has any.
pub fn cd_text_info(drive: &mut Drive, disc: &AudioDisc) -> Option<AlbumInfo> {
    let t = drive.cd_text().ok()?;
    if t.album.is_none() && t.titles.iter().all(Option::is_none) {
        return None;
    }
    let artist = t.album_performer.clone().unwrap_or_default();
    let tracks = disc
        .audio_tracks()
        .map(|tr| {
            let i = tr.number as usize - 1;
            (
                t.titles.get(i).cloned().flatten().unwrap_or_default(),
                t.performers.get(i).cloned().flatten().unwrap_or_default(),
            )
        })
        .collect();
    Some(AlbumInfo { album: t.album.unwrap_or_default(), artist, date: None, tracks })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rip::CdTrackInfo;
    use bc_scsi::cdb::op;
    use bc_scsi::mock::{MockTransport, Reply};

    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("AC/DC: Live?"), "AC_DC_ Live_");
        assert_eq!(safe_name("  ...  "), "_");
        assert_eq!(safe_name("Track."), "Track");
    }

    #[test]
    fn rips_an_album_to_flac_with_cue_and_log() {
        let mock = MockTransport::new()
            .compute(op::READ_CD, |cdb| {
                let n = u32::from_be_bytes([0, cdb[6], cdb[7], cdb[8]]) as usize;
                let lba = i32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]);
                Reply::Data((0..n * 2352).map(|i| ((i as i32 + lba * 7) % 251) as u8).collect())
            })
            .on_opcode(op::MODE_SENSE_10, Reply::Check(bc_scsi::Sense { key: 5, asc: 0x24, ascq: 0 }));
        let mut d = Drive::new(Box::new(mock));
        let disc = AudioDisc {
            tracks: vec![
                CdTrackInfo { number: 1, start: 0, sectors: 30, audio: true, pre_emphasis: false },
                CdTrackInfo { number: 2, start: 30, sectors: 20, audio: true, pre_emphasis: false },
            ],
            leadout: 50,
        };
        let root = std::env::temp_dir().join(format!("bc-burn-album-{}", std::process::id()));
        let job = AlbumRip {
            rip: RipSettings::default(),
            format: Format::Flac,
            output_root: root.clone(),
            only: vec![],
            info: AlbumInfo { album: "Live: Best?".into(), artist: "Band".into(), date: None, tracks: vec![("Intro".into(), String::new())] },
            accuraterip: None,
            drive_name: "Test drive".into(),
        };
        let r = rip_album(&mut d, &disc, &job, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(r.folder, root.join("Band - Live_ Best_"));
        let names: Vec<_> = r.tracks.iter().map(|t| t.file.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["01 - Intro.flac", "02 - Track 02.flac"]);
        let info = bc_audio::probe(&r.tracks[0].file).unwrap();
        assert_eq!((info.sectors, info.title.as_deref()), (30, Some("Intro")));
        let log = std::fs::read_to_string(&r.log_path).unwrap();
        assert!(log.contains("Copy OK") && log.contains("database not checked"), "{log}");
        let cue = std::fs::read_to_string(r.folder.join("Band - Live_ Best_.cue")).unwrap();
        assert!(cue.contains("FILE \"02 - Track 02.flac\" WAVE"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
