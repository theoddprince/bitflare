//! Authors a BDMV folder from MKV episodes: one clip, playlist and title per episode, each
//! episode continuing into the next.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::bdmv::{self, Coding, Command, IndexEntry, Mark, MovieObject, PlayItem, Stream};
use crate::h264::{self, AvcConfig};
use crate::lpcm::{self, AacDecoder, LpcmPacker};
use crate::mkv::{MkvReader, Track, TrackKind};
use crate::ts::{self, EsInfo, M2tsWriter, stream_type};

#[derive(Debug, thiserror::Error)]
pub enum AuthorError {
    #[error("{0}")]
    Mkv(#[from] crate::mkv::MkvError),
    #[error("{0}")]
    H264(#[from] h264::H264Error),
    #[error("{0}")]
    Audio(#[from] lpcm::AudioError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Unsupported(String),
    #[error("cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, AuthorError>;

#[derive(Debug, Clone)]
pub enum Progress {
    Phase(String),
    /// Bytes of source read so far, out of the total.
    Fraction { done: u64, total: u64 },
    Log(String),
}

/// 90 kHz: every clip's timeline starts here, leaving room for the decode delay.
const BASE_PTS: u64 = 90_000;
const MUX_RATE: u64 = 48_000_000;
/// How long before its decode time a picture starts to arrive (27 MHz).
const VIDEO_LEAD: u64 = 27_000_000 / 2;
const AUDIO_LEAD: u64 = 27_000_000 / 5;
/// How far ahead of the oldest queued packet the reader runs (27 MHz).
const REORDER_WINDOW: u64 = 27_000_000 * 8;
/// Chapter spacing within an episode (45 kHz).
const CHAPTER_EVERY: u32 = 45_000 * 300;

/// What one authored episode produced.
#[derive(Debug, Clone)]
pub struct ClipResult {
    pub source: PathBuf,
    pub frames: u64,
    pub seconds: f64,
    pub bytes: u64,
    /// PES packets that reached the decoder model late (should be 0).
    pub late: u64,
}

/// Frame-accurate 90 kHz time of a frame index.
fn frame_ticks(index: i64, fps: f64) -> i64 {
    (index as f64 * 90_000.0 / fps).round() as i64
}

fn video_coding(t: &Track, fps: f64) -> Result<Coding> {
    let format = match (t.width, t.height) {
        (1920, 1080) | (1440, 1080) => 6,
        (1280, 720) => 5,
        (w, h) => return Err(AuthorError::Unsupported(format!("{w}×{h} video is not a Blu-ray resolution (1080p or 720p needed)"))),
    };
    let rate = if (fps - 24.0).abs() < 0.01 {
        2
    } else if (fps - 23.976).abs() < 0.01 {
        1
    } else if (fps - 25.0).abs() < 0.01 {
        3
    } else if (fps - 29.97).abs() < 0.01 {
        4
    } else if (fps - 50.0).abs() < 0.01 {
        6
    } else if (fps - 59.94).abs() < 0.01 {
        7
    } else {
        return Err(AuthorError::Unsupported(format!("{fps:.3} fps is not a Blu-ray frame rate")));
    };
    Ok(Coding::H264 { format, rate, aspect: 3 })
}

/// A PES waiting in the reorder queue.
struct Queued {
    arrival: u64,
    seq: u64,
    pid: u16,
    stream_id: u8,
    pts: u64,
    dts: Option<u64>,
    intra: bool,
    data: Vec<u8>,
}

impl PartialEq for Queued {
    fn eq(&self, o: &Self) -> bool {
        (self.arrival, self.seq) == (o.arrival, o.seq)
    }
}
impl Eq for Queued {}
impl PartialOrd for Queued {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Queued {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.arrival, self.seq).cmp(&(o.arrival, o.seq))
    }
}

struct ClipFiles {
    /// 45 kHz presentation range.
    start: u32,
    end: u32,
    streams: Vec<Stream>,
}

/// Muxes one episode into `stream_path` and writes its clip info.
fn author_clip(
    src: &Path,
    stream_path: &Path,
    clpi_path: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
    log: &mut dyn FnMut(String),
) -> Result<(ClipFiles, ClipResult)> {
    // Pass 1: video timing (frame grid and reorder delay).
    let mut m = MkvReader::open(src)?;
    let video = m.tracks.iter().find(|t| t.kind == TrackKind::Video).cloned().ok_or_else(|| AuthorError::Unsupported("no video track".into()))?;
    if video.codec_id != "V_MPEG4/ISO/AVC" {
        return Err(AuthorError::Unsupported(format!("video codec {} (only H.264 can go on a Blu-ray without re-encoding)", video.codec_id)));
    }
    let audio = m.tracks.iter().find(|t| t.kind == TrackKind::Audio).cloned().ok_or_else(|| AuthorError::Unsupported("no audio track".into()))?;
    if audio.codec_id != "A_AAC" && !audio.codec_id.starts_with("A_AAC/") {
        return Err(AuthorError::Unsupported(format!("audio codec {} (only AAC is converted so far)", audio.codec_id)));
    }
    let fps = video.fps().ok_or_else(|| AuthorError::Unsupported("the video track does not state its frame rate".into()))?;
    let dur_ns = 1e9 / fps;
    let mut indices = Vec::new();
    while let Some(f) = m.next_frame()? {
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthorError::Cancelled);
        }
        if f.track == video.number {
            indices.push((f.time_ns as f64 / dur_ns).round() as i64);
        }
    }
    if indices.is_empty() {
        return Err(AuthorError::Unsupported("the video track has no frames".into()));
    }
    let min_index = *indices.iter().min().expect("non-empty");
    let max_index = *indices.iter().max().expect("non-empty");
    // DTS of decode-order frame i is frame (i - delay) on the grid; it must never pass the PTS.
    let delay = indices.iter().enumerate().map(|(i, &p)| (i as i64 + min_index) - p).max().unwrap_or(0).max(0);
    let base = BASE_PTS as i64 + frame_ticks(delay, fps) - frame_ticks(min_index, fps);
    let pts_of = |index: i64| (base + frame_ticks(index, fps)) as u64;

    // Pass 2: mux.
    let cfg = AvcConfig::parse(&video.codec_private)?;
    if let Some(sps) = h264::parse_sps(&cfg.sps[0]) {
        if sps.level > 41 {
            log(format!("note: H.264 level {}.{} is above Blu-ray's 4.1; some players may refuse it", sps.level / 10, sps.level % 10));
        }
        if sps.max_ref_frames > 4 {
            log(format!("note: {} reference frames (Blu-ray allows 4 at 1080p); some players may refuse it", sps.max_ref_frames));
        }
    }
    let mut decoder = AacDecoder::new(&audio.codec_private, audio.sample_rate as u32)?;
    let streams = vec![
        Stream { pid: ts::VIDEO_PID, coding: video_coding(&video, fps)? },
        Stream {
            pid: ts::AUDIO_PID,
            coding: Coding::Lpcm { format: 3, rate: 1, lang: bdmv::lang(&audio.language) },
        },
    ];
    let es = vec![
        EsInfo { pid: ts::VIDEO_PID, stream_type: stream_type::H264 },
        EsInfo { pid: ts::AUDIO_PID, stream_type: stream_type::LPCM },
    ];
    let first_dts = pts_of(min_index - delay);
    let start_ats = (first_dts * ts::SYSTEM_PER_PTS).saturating_sub(VIDEO_LEAD);
    let mut w = M2tsWriter::new(BufWriter::with_capacity(4 << 20, File::create(stream_path)?), es, start_ats, MUX_RATE);
    let mut m = MkvReader::open(src)?;
    let mut heap: BinaryHeap<Reverse<Queued>> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut newest = 0u64;
    let mut frame_no = 0i64;
    let mut packer = LpcmPacker::default();
    let mut audio_start: Option<u64> = None;
    let mut samples = Vec::new();
    let mut frames = 0u64;
    let mut last_progress = 0u64;

    let write = |w: &mut M2tsWriter<BufWriter<File>>, q: Queued| -> std::io::Result<()> {
        w.write_pes(q.pid, q.stream_id, q.pts, q.dts, &q.data, q.arrival, q.intra).map(|_| ())
    };
    while let Some(f) = m.next_frame()? {
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthorError::Cancelled);
        }
        if f.track == video.number {
            let au = h264::convert_frame(&cfg, &f.data)?;
            let index = indices[frame_no as usize];
            let dts = pts_of(min_index + frame_no - delay);
            let pts = pts_of(index);
            frame_no += 1;
            frames += 1;
            let arrival = (dts * ts::SYSTEM_PER_PTS).saturating_sub(VIDEO_LEAD);
            newest = newest.max(arrival);
            heap.push(Reverse(Queued { arrival, seq, pid: ts::VIDEO_PID, stream_id: 0xE0, pts, dts: Some(dts), intra: au.intra, data: au.data }));
            seq += 1;
        } else if f.track == audio.number {
            let start = *audio_start.get_or_insert_with(|| (base + (f.time_ns as f64 * 90_000.0 / 1e9).round() as i64).max(0) as u64);
            samples.clear();
            decoder.decode(&f.data, &mut samples)?;
            packer.push(&samples);
            while let Some(frame) = packer.next_frame() {
                let k = packer.emitted / lpcm::FRAME_SAMPLES as u64 - 1;
                let pts = start + k * lpcm::FRAME_TICKS;
                let arrival = (pts * ts::SYSTEM_PER_PTS).saturating_sub(AUDIO_LEAD);
                newest = newest.max(arrival);
                heap.push(Reverse(Queued { arrival, seq, pid: ts::AUDIO_PID, stream_id: 0xBD, pts, dts: None, intra: false, data: frame }));
                seq += 1;
            }
        }
        while heap.peek().is_some_and(|Reverse(q)| q.arrival + REORDER_WINDOW < newest) {
            let Reverse(q) = heap.pop().expect("peeked");
            write(&mut w, q)?;
        }
        let pos = m.position();
        if pos >= last_progress + (8 << 20) {
            last_progress = pos;
            progress(pos);
        }
    }
    if let (Some(frame), Some(start)) = (packer.flush(), audio_start) {
        let k = packer.emitted / lpcm::FRAME_SAMPLES as u64 - 1;
        let pts = start + k * lpcm::FRAME_TICKS;
        heap.push(Reverse(Queued { arrival: (pts * ts::SYSTEM_PER_PTS).saturating_sub(AUDIO_LEAD), seq, pid: ts::AUDIO_PID, stream_id: 0xBD, pts, dts: None, intra: false, data: frame }));
    }
    while let Some(Reverse(q)) = heap.pop() {
        write(&mut w, q)?;
    }
    let late = w.late;
    let entry_points = std::mem::take(&mut w.entry_points);
    let packets = {
        let p = w.packets;
        w.finish()?;
        p.next_multiple_of(32)
    };
    progress(m.file_len());

    let start = (pts_of(min_index) / 2) as u32;
    let end = (pts_of(max_index + 1) / 2) as u32;
    fs::write(
        clpi_path,
        bdmv::clip_info(&bdmv::ClipInfo {
            streams: &streams,
            num_source_packets: packets as u32,
            ts_recording_rate: (MUX_RATE / 8) as u32,
            presentation_start: start,
            presentation_end: end,
            entry_points: &entry_points,
            video_pid: ts::VIDEO_PID,
        }),
    )?;
    let bytes = fs::metadata(stream_path)?.len();
    Ok((
        ClipFiles { start, end, streams },
        ClipResult { source: src.to_path_buf(), frames, seconds: (end - start) as f64 / 45_000.0, bytes, late },
    ))
}

/// Builds `out/BDMV` (and `out/CERTIFICATE`) from the episodes, in order.
pub fn author(episodes: &[PathBuf], out: &Path, cancel: &AtomicBool, on: &mut dyn FnMut(Progress)) -> Result<Vec<ClipResult>> {
    if episodes.is_empty() || episodes.len() > 999 {
        return Err(AuthorError::Unsupported(format!("{} episodes; 1 to 999 are possible", episodes.len())));
    }
    let bdmv_dir = out.join("BDMV");
    for d in ["PLAYLIST", "CLIPINF", "STREAM", "AUXDATA", "BDJO", "JAR", "META", "BACKUP/PLAYLIST", "BACKUP/CLIPINF", "BACKUP/BDJO", "BACKUP/JAR"] {
        fs::create_dir_all(bdmv_dir.join(d))?;
    }
    fs::create_dir_all(out.join("CERTIFICATE/BACKUP"))?;
    let total: u64 = episodes.iter().map(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0)).sum();
    let mut done_before = 0u64;
    let mut results = Vec::new();
    for (i, src) in episodes.iter().enumerate() {
        let name = format!("{:05}", i + 1);
        let file = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        on(Progress::Phase(format!("Episode {} of {}", i + 1, episodes.len())));
        on(Progress::Log(format!("{name}: {file}")));
        let clpi = bdmv_dir.join("CLIPINF").join(format!("{name}.clpi"));
        let mut log_lines = Vec::new();
        let (clip, result) = author_clip(
            src,
            &bdmv_dir.join("STREAM").join(format!("{name}.m2ts")),
            &clpi,
            cancel,
            &mut |pos| on(Progress::Fraction { done: done_before + pos, total }),
            &mut |l| log_lines.push(l),
        )?;
        for l in log_lines {
            on(Progress::Log(l));
        }
        on(Progress::Log(format!(
            "{name}: {} frames, {:.1} min, {:.2} GB{}",
            result.frames,
            result.seconds / 60.0,
            result.bytes as f64 / 1e9,
            if result.late > 0 { format!(", {} late packets", result.late) } else { String::new() }
        )));
        done_before += fs::metadata(src).map(|m| m.len()).unwrap_or(0);
        let mut marks = Vec::new();
        let mut t = clip.start;
        while t < clip.end {
            marks.push(Mark { item: 0, time: t });
            t += CHAPTER_EVERY;
        }
        let mpls = bdmv::playlist(&[PlayItem { clip: &name, in_time: clip.start, out_time: clip.end, streams: &clip.streams }], &marks);
        fs::write(bdmv_dir.join("PLAYLIST").join(format!("{name}.mpls")), mpls)?;
        results.push(result);
    }

    let n = episodes.len() as u32;
    let objects: Vec<MovieObject> = (0..n)
        .map(|i| {
            let mut commands = vec![Command::PlayPlaylist(i + 1)];
            if i + 1 < n {
                commands.push(Command::JumpTitle(i + 2));
            }
            MovieObject { resume_intention: true, menu_call_mask: false, title_search_mask: false, commands }
        })
        .collect();
    let mobj = bdmv::movie_objects(&objects);
    let titles: Vec<IndexEntry> = (0..n).map(|i| IndexEntry { object: i as u16, interactive: false }).collect();
    let first = IndexEntry { object: 0, interactive: false };
    let index = bdmv::index(first, first, &titles);
    fs::write(bdmv_dir.join("MovieObject.bdmv"), &mobj)?;
    fs::write(bdmv_dir.join("index.bdmv"), &index)?;
    // BACKUP holds copies of the navigation files.
    fs::write(bdmv_dir.join("BACKUP/MovieObject.bdmv"), &mobj)?;
    fs::write(bdmv_dir.join("BACKUP/index.bdmv"), &index)?;
    for sub in ["PLAYLIST", "CLIPINF"] {
        for e in fs::read_dir(bdmv_dir.join(sub))? {
            let e = e?;
            fs::copy(e.path(), bdmv_dir.join("BACKUP").join(sub).join(e.file_name()))?;
        }
    }
    on(Progress::Log(format!("Blu-ray folder ready: {}", out.display())));
    Ok(results)
}
