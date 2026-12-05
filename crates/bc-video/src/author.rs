//! Authors a BDMV folder from MKV episodes: one clip, playlist and title per episode, each
//! episode continuing into the next.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::ffmpeg::{self, Action, Plan};
use crate::bdmv::{self, Coding, Command, IndexEntry, Mark, MovieObject, PlayItem, Stream};
use crate::h264::{self, AvcConfig};
use crate::lpcm::{self, AacDecoder, LpcmPacker};
use crate::mkv::{MkvReader, Track, TrackKind};
use crate::pgs::{self, Cue};
use crate::render::Fonts;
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
/// Subtitle graphics arrive this long before they are shown (27 MHz).
const SUBTITLE_LEAD: u64 = 27_000_000;

/// What to put on the disc besides video and the first audio track.
#[derive(Debug, Clone, Default)]
pub struct AuthorOptions {
    /// Subtitle languages (ISO 639-2, e.g. "eng") to convert; `None` for every text track.
    pub subtitle_languages: Option<Vec<String>>,
    /// Add an episode menu (shown at start and with the remote's Top Menu button).
    pub menu: bool,
    /// Title on the menu; taken from the first file's title when empty.
    pub title: String,
    /// FFmpeg, for episodes that need converting (HEVC video, DTS audio, ASS subtitles…).
    pub ffmpeg: Option<ffmpeg::Ffmpeg>,
    /// Disc capacity in bytes; re-encoded video is sized to fill it.
    pub capacity: Option<u64>,
}

/// A readable series title from an MKV title or file name: "A Bona Fide Killer 2026 S01E01"
/// or "A.Bona.Fide.Killer.2026.S01E01.1080p..." become "A Bona Fide Killer".
pub fn series_title(name: &str) -> String {
    let words: Vec<&str> = name.split(['.', ' ', '_']).filter(|w| !w.is_empty()).collect();
    let mut out = Vec::new();
    for w in words {
        let lower = w.to_ascii_lowercase();
        let is_year = w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()) && (w.starts_with("19") || w.starts_with("20"));
        let is_episode = lower.starts_with('s') && lower[1..].chars().next().is_some_and(|c| c.is_ascii_digit()) && lower.contains('e');
        if is_year || is_episode || lower.ends_with('p') && lower[..lower.len() - 1].chars().all(|c| c.is_ascii_digit()) && lower.len() > 1 {
            break;
        }
        out.push(w);
    }
    if out.is_empty() { name.to_string() } else { out.join(" ") }
}

/// A rendered subtitle event: PGS segments to send at `pts` on `pid`.
struct SubEvent {
    pts: u64,
    pid: u16,
    segments: Vec<Vec<u8>>,
}

/// Renders every cue of every selected track, in parallel, into timed PGS display sets.
fn render_subtitles(tracks: &[(u16, Vec<Cue>)], base: i64, rate: u8, cancel: &AtomicBool) -> Result<(Vec<SubEvent>, u64)> {
    let to_pts = |ns: i64| (base + (ns as f64 * 90_000.0 / 1e9).round() as i64).max(0) as u64;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);
    let mut events = Vec::new();
    let mut bytes = 0u64;
    for (pid, cues) in tracks {
        let chunk = cues.len().div_ceil(threads).max(1);
        let rendered: Vec<Option<crate::render::Bitmap>> = std::thread::scope(|scope| {
            let handles: Vec<_> = cues
                .chunks(chunk)
                .map(|part| {
                    scope.spawn(move || {
                        let fonts = Fonts::new();
                        part.iter()
                            .map(|c| if cancel.load(Ordering::Relaxed) { None } else { fonts.render(&c.text) })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().expect("render thread")).collect()
        });
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthorError::Cancelled);
        }
        let mut number = 0u16;
        for (i, (cue, bmp)) in cues.iter().zip(&rendered).enumerate() {
            let Some(bmp) = bmp else { continue };
            let show = pgs::show(bmp, number, rate);
            number = number.wrapping_add(1);
            bytes += show.iter().map(|s| s.len() as u64).sum::<u64>();
            events.push(SubEvent { pts: to_pts(cue.start_ns), pid: *pid, segments: show });
            // A following cue that starts before this one ends replaces it; no clear then.
            let next_start = cues.get(i + 1).map(|n| n.start_ns);
            if next_start.is_none_or(|n| n > cue.end_ns) {
                events.push(SubEvent { pts: to_pts(cue.end_ns), pid: *pid, segments: pgs::clear(bmp, number, rate) });
                number = number.wrapping_add(1);
            }
        }
    }
    events.sort_by_key(|e| e.pts);
    Ok((events, bytes))
}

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

/// One audio track of a clip: AAC is decoded to LPCM, AC3 goes through as it is.
struct AudioOut {
    track: u64,
    pid: u16,
    lpcm: Option<(AacDecoder, LpcmPacker, Option<u64>)>,
}

fn is_aac(t: &Track) -> bool {
    t.codec_id == "A_AAC" || t.codec_id.starts_with("A_AAC/")
}

/// Splits a Matroska PGS block (one display set) into its segments.
fn pgs_segments(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let len = u16::from_be_bytes([data[i + 1], data[i + 2]]) as usize;
        let end = (i + 3 + len).min(data.len());
        out.push(data[i..end].to_vec());
        i = end;
    }
    out
}

enum SubSource {
    Text(Vec<Cue>),
    Pgs(Vec<(i64, Vec<u8>)>),
}

/// Muxes one episode into `stream_path` and writes its clip info. The file must already be in
/// a form Blu-ray takes: H.264 video, AAC (48 kHz stereo) or AC3 audio, text or PGS subtitles.
#[allow(clippy::too_many_arguments)]
fn author_clip(
    src: &Path,
    fps_hint: Option<f64>,
    stream_path: &Path,
    clpi_path: &Path,
    opts: &AuthorOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
    log: &mut dyn FnMut(String),
) -> Result<(ClipFiles, ClipResult)> {
    // Pass 1: video timing (frame grid and reorder delay) and subtitles.
    let mut m = MkvReader::open(src)?;
    let video = m.tracks.iter().find(|t| t.kind == TrackKind::Video).cloned().ok_or_else(|| AuthorError::Unsupported("no video track".into()))?;
    if video.codec_id != "V_MPEG4/ISO/AVC" {
        return Err(AuthorError::Unsupported(format!("video codec {} (only H.264 can go on a Blu-ray without re-encoding)", video.codec_id)));
    }
    let audios: Vec<Track> = m.tracks.iter().filter(|t| t.kind == TrackKind::Audio).cloned().collect();
    if audios.is_empty() {
        return Err(AuthorError::Unsupported("no audio track".into()));
    }
    for a in &audios {
        let native = (is_aac(a) && a.channels <= 2 || a.codec_id == "A_AC3") && a.sample_rate as u32 == lpcm::SAMPLE_RATE;
        if !native {
            return Err(AuthorError::Unsupported(format!("audio track {} is {} and needs converting first", a.number, a.codec_id)));
        }
    }
    let fps = video.fps().or(fps_hint).ok_or_else(|| AuthorError::Unsupported("the video track does not state its frame rate".into()))?;
    let dur_ns = 1e9 / fps;
    let wanted = |t: &Track| {
        t.kind == TrackKind::Subtitle
            && (t.codec_id == "S_TEXT/UTF8" || t.codec_id == "S_HDMV/PGS")
            && opts.subtitle_languages.as_ref().is_none_or(|l| l.iter().any(|x| x == &t.language))
    };
    let sub_tracks: Vec<Track> = m.tracks.iter().filter(|t| wanted(t)).cloned().collect();
    for t in m.tracks.iter().filter(|t| t.kind == TrackKind::Subtitle && t.codec_id != "S_TEXT/UTF8" && t.codec_id != "S_HDMV/PGS") {
        log(format!("note: subtitle track {} ({}) uses {}, which cannot go on a Blu-ray; skipped", t.number, t.language, t.codec_id));
    }
    let mut subs: Vec<SubSource> =
        sub_tracks.iter().map(|t| if t.codec_id == "S_HDMV/PGS" { SubSource::Pgs(Vec::new()) } else { SubSource::Text(Vec::new()) }).collect();
    let mut indices = Vec::new();
    while let Some(f) = m.next_frame()? {
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthorError::Cancelled);
        }
        if f.track == video.number {
            indices.push((f.time_ns as f64 / dur_ns).round() as i64);
        } else if let Some(k) = sub_tracks.iter().position(|t| t.number == f.track) {
            match &mut subs[k] {
                SubSource::Text(cues) => {
                    let end = f.time_ns + f.duration_ns.unwrap_or(2_000_000_000) as i64;
                    cues.push(Cue { start_ns: f.time_ns, end_ns: end, text: String::from_utf8_lossy(&f.data).into_owned() });
                }
                SubSource::Pgs(sets) => sets.push((f.time_ns, f.data)),
            }
        }
    }
    for s in &mut subs {
        match s {
            SubSource::Text(c) => c.sort_by_key(|c| c.start_ns),
            SubSource::Pgs(p) => p.sort_by_key(|p| p.0),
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
    let to_pts = |ns: i64| (base + (ns as f64 * 90_000.0 / 1e9).round() as i64).max(0) as u64;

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
    let video_coding = video_coding(&video, fps)?;
    let rate = match video_coding {
        Coding::H264 { rate, .. } => rate,
        _ => 2,
    };
    let mut streams = vec![Stream { pid: ts::VIDEO_PID, coding: video_coding }];
    let mut es = vec![EsInfo { pid: ts::VIDEO_PID, stream_type: stream_type::H264, lang: None }];
    let mut audio_out = Vec::new();
    for (k, a) in audios.iter().enumerate() {
        let pid = ts::AUDIO_PID + k as u16;
        let lang = bdmv::lang(&a.language);
        if a.codec_id == "A_AC3" {
            streams.push(Stream { pid, coding: Coding::Ac3 { format: if a.channels > 2 { 6 } else { 3 }, rate: 1, lang } });
            es.push(EsInfo { pid, stream_type: stream_type::AC3, lang: Some(lang) });
            audio_out.push(AudioOut { track: a.number, pid, lpcm: None });
        } else {
            streams.push(Stream { pid, coding: Coding::Lpcm { format: 3, rate: 1, lang } });
            es.push(EsInfo { pid, stream_type: stream_type::LPCM, lang: Some(lang) });
            let decoder = AacDecoder::new(&a.codec_private, a.sample_rate as u32)?;
            audio_out.push(AudioOut { track: a.number, pid, lpcm: Some((decoder, LpcmPacker::default(), None)) });
        }
    }
    let mut text_tracks = Vec::new();
    let mut sub_events = Vec::new();
    let mut pgs_bytes = 0u64;
    for (k, (t, s)) in sub_tracks.iter().zip(subs).enumerate() {
        let pid = ts::PG_PID + k as u16;
        streams.push(Stream { pid, coding: Coding::Pg { lang: bdmv::lang(&t.language) } });
        es.push(EsInfo { pid, stream_type: stream_type::PG, lang: Some(bdmv::lang(&t.language)) });
        match s {
            SubSource::Text(cues) => text_tracks.push((pid, cues)),
            SubSource::Pgs(sets) => {
                for (time, data) in sets {
                    pgs_bytes += data.len() as u64;
                    sub_events.push(SubEvent { pts: to_pts(time), pid, segments: pgs_segments(&data) });
                }
            }
        }
    }
    let (rendered, sub_bytes) = render_subtitles(&text_tracks, base, rate, cancel)?;
    if !sub_tracks.is_empty() {
        log(format!(
            "{} subtitle tracks, {} subtitle events, {:.1} MB of PGS graphics",
            sub_tracks.len(),
            rendered.len() + sub_events.len(),
            (sub_bytes + pgs_bytes) as f64 / 1e6
        ));
    }
    sub_events.extend(rendered);
    sub_events.sort_by_key(|e| e.pts);
    let mut sub_events = sub_events.into_iter().peekable();
    let first_dts = pts_of(min_index - delay);
    let start_ats = (first_dts * ts::SYSTEM_PER_PTS).saturating_sub(VIDEO_LEAD);
    let mut w = M2tsWriter::new(BufWriter::with_capacity(4 << 20, File::create(stream_path)?), es, start_ats, MUX_RATE);
    let mut m = MkvReader::open(src)?;
    let mut heap: BinaryHeap<Reverse<Queued>> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut newest = 0u64;
    let mut frame_no = 0i64;
    let mut samples = Vec::new();
    let mut frames = 0u64;
    let mut last_progress = 0u64;

    let write = |w: &mut M2tsWriter<BufWriter<File>>, q: Queued| -> std::io::Result<()> {
        w.write_pes(q.pid, q.stream_id, q.pts, q.dts, &q.data, q.arrival, q.intra).map(|_| ())
    };
    let audio_packet = |pid: u16, pts: u64, seq: u64, data: Vec<u8>| Queued {
        arrival: (pts * ts::SYSTEM_PER_PTS).saturating_sub(AUDIO_LEAD),
        seq,
        pid,
        stream_id: 0xBD,
        pts,
        dts: None,
        intra: false,
        data,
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
        } else if let Some(a) = audio_out.iter_mut().find(|a| a.track == f.track) {
            match &mut a.lpcm {
                None => {
                    let q = audio_packet(a.pid, to_pts(f.time_ns), seq, f.data);
                    newest = newest.max(q.arrival);
                    heap.push(Reverse(q));
                    seq += 1;
                }
                Some((decoder, packer, audio_start)) => {
                    let start = *audio_start.get_or_insert_with(|| to_pts(f.time_ns));
                    samples.clear();
                    decoder.decode(&f.data, &mut samples)?;
                    packer.push(&samples);
                    while let Some(frame) = packer.next_frame() {
                        let k = packer.emitted / lpcm::FRAME_SAMPLES as u64 - 1;
                        let q = audio_packet(a.pid, start + k * lpcm::FRAME_TICKS, seq, frame);
                        newest = newest.max(q.arrival);
                        heap.push(Reverse(q));
                        seq += 1;
                    }
                }
            }
        }
        // Subtitle display sets join the queue once the reader has caught up with them.
        while sub_events.peek().is_some_and(|e| (e.pts * ts::SYSTEM_PER_PTS).saturating_sub(SUBTITLE_LEAD) <= newest) {
            let e = sub_events.next().expect("peeked");
            let arrival = (e.pts * ts::SYSTEM_PER_PTS).saturating_sub(SUBTITLE_LEAD);
            for segment in e.segments {
                heap.push(Reverse(Queued { arrival, seq, pid: e.pid, stream_id: 0xBD, pts: e.pts, dts: None, intra: false, data: segment }));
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
            progress(pos, m.file_len());
        }
    }
    for a in &mut audio_out {
        if let Some((_, packer, Some(start))) = &mut a.lpcm
            && let Some(frame) = packer.flush()
        {
            let k = packer.emitted / lpcm::FRAME_SAMPLES as u64 - 1;
            heap.push(Reverse(audio_packet(a.pid, *start + k * lpcm::FRAME_TICKS, seq, frame)));
            seq += 1;
        }
    }
    for e in sub_events {
        let arrival = (e.pts * ts::SYSTEM_PER_PTS).saturating_sub(SUBTITLE_LEAD);
        for segment in e.segments {
            heap.push(Reverse(Queued { arrival, seq, pid: e.pid, stream_id: 0xBD, pts: e.pts, dts: None, intra: false, data: segment }));
            seq += 1;
        }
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
    progress(m.file_len(), m.file_len());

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

/// Subtitle tracks of an episode that the options keep.
pub fn selected_subtitles(info: &EpisodeInfo, languages: Option<&[String]>) -> usize {
    info.subtitles.iter().filter(|(c, _)| languages.is_none_or(|l| l.contains(c))).count()
}

/// Transport stream overhead on re-encoded video.
const VIDEO_OVERHEAD: f64 = 1.06;

/// Video bitrate (kbit/s) that fills `capacity` with these episodes, or `None` when none is
/// re-encoded. `subs` gives the number of subtitle tracks kept per episode; `written` bytes are
/// already used. May be below [`ffmpeg::MIN_KBPS`]; callers decide what to do then.
pub fn plan_kbps(infos: &[EpisodeInfo], subs: &dyn Fn(&EpisodeInfo) -> usize, capacity: u64, written: u64) -> Option<u32> {
    let seconds: f64 = infos.iter().filter(|i| i.plan.reencodes_video()).map(|i| i.seconds).sum();
    if seconds <= 0.0 {
        return None;
    }
    // With a bitrate of 0, a re-encoded episode estimates to its audio and subtitles only.
    let fixed: f64 = infos.iter().map(|i| i.estimated_bytes(subs(i), 0) as f64).sum();
    let room = capacity as f64 * 0.97 - written as f64 - fixed - 4e6;
    let kbps = room.max(0.0) * 8.0 / 1000.0 / VIDEO_OVERHEAD / seconds;
    Some((kbps as u32).min(ffmpeg::MAX_KBPS))
}

/// Builds `out/BDMV` (and `out/CERTIFICATE`) from the episodes, in order. Episodes that are not
/// Blu-ray-ready (HEVC video, DTS audio, ASS subtitles…) are prepared with `opts.ffmpeg` first.
pub fn author(episodes: &[PathBuf], out: &Path, opts: &AuthorOptions, cancel: &AtomicBool, on: &mut dyn FnMut(Progress)) -> Result<Vec<ClipResult>> {
    if episodes.is_empty() || episodes.len() > 999 {
        return Err(AuthorError::Unsupported(format!("{} episodes; 1 to 999 are possible", episodes.len())));
    }
    let infos = episodes.iter().map(|p| analyze(p)).collect::<Result<Vec<_>>>()?;
    if let Some(i) = infos.iter().find(|i| i.problem.is_some()) {
        return Err(AuthorError::Unsupported(format!("{}: {}", i.path.display(), i.problem.as_deref().unwrap_or_default())));
    }
    let ff = match (&opts.ffmpeg, infos.iter().any(|i| !i.plan.is_native())) {
        (Some(f), true) => Some(f),
        (None, true) => return Err(AuthorError::Unsupported("some episodes need converting, which needs FFmpeg".into())),
        _ => None,
    };
    let subs = |i: &EpisodeInfo| selected_subtitles(i, opts.subtitle_languages.as_deref());
    let capacity = opts.capacity.unwrap_or(u64::MAX / 4);
    if let Some(kbps) = plan_kbps(&infos, &subs, capacity, 0) {
        if kbps < ffmpeg::MIN_KBPS {
            return Err(AuthorError::Unsupported(format!(
                "too much video for one disc: it would be re-encoded at only {:.1} Mbit/s; use fewer episodes per disc or a bigger disc",
                kbps as f64 / 1000.0
            )));
        }
        if let Some(f) = ff {
            on(Progress::Log(format!("Video will be re-encoded to H.264 at about {:.1} Mbit/s with {}", kbps as f64 / 1000.0, f.encoder.label())));
        }
    }
    let bdmv_dir = out.join("BDMV");
    for d in ["PLAYLIST", "CLIPINF", "STREAM", "AUXDATA", "BDJO", "JAR", "META", "BACKUP/PLAYLIST", "BACKUP/CLIPINF", "BACKUP/BDJO", "BACKUP/JAR"] {
        fs::create_dir_all(bdmv_dir.join(d))?;
    }
    fs::create_dir_all(out.join("CERTIFICATE/BACKUP"))?;
    // Progress counts milliseconds of programme; re-encoding weighs four times as much as muxing.
    let weight = |i: &EpisodeInfo| if i.plan.reencodes_video() { 5.0 } else if i.plan.is_native() { 1.0 } else { 2.0 };
    let total: u64 = infos.iter().map(|i| (i.seconds * 1000.0 * weight(i)) as u64).sum::<u64>().max(1);
    let mut done_before = 0u64;
    let mut results: Vec<ClipResult> = Vec::new();
    let temp = out.join("prepare.mkv");
    for (i, (src, info)) in episodes.iter().zip(&infos).enumerate() {
        let name = format!("{:05}", i + 1);
        let file = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let ms = info.seconds * 1000.0;
        on(Progress::Log(format!("{name}: {file}")));
        let mut mux_src = src.clone();
        if let Some(ff) = ff.filter(|_| !info.plan.is_native()) {
            let written: u64 = results.iter().map(|r| r.bytes).sum();
            let kbps = plan_kbps(&infos[i..], &subs, capacity, written).unwrap_or(ffmpeg::MAX_KBPS).max(ffmpeg::MIN_KBPS);
            let prep_share = ms * (weight(info) - 1.0);
            let what = if info.plan.reencodes_video() {
                format!("Re-encoding episode {} of {} ({}, {:.1} Mbit/s)", i + 1, episodes.len(), ff.encoder.label(), kbps as f64 / 1000.0)
            } else {
                format!("Converting audio and subtitles of episode {} of {}", i + 1, episodes.len())
            };
            on(Progress::Phase(what));
            let started = std::time::Instant::now();
            let seconds = info.seconds.max(1.0);
            let fps = info.fps.unwrap_or(24.0);
            // On NVIDIA, first with every step on the card; if FFmpeg cannot do that for this
            // source, again with scaling on the CPU.
            let cuda = ff.encoder == ffmpeg::Encoder::Nvenc && info.plan.reencodes_video();
            let mut r = Err(String::new());
            for gpu in if cuda { &[true, false][..] } else { &[false][..] } {
                let args = ffmpeg::prepare_args(ff.encoder, src, &temp, &info.plan, kbps, fps, *gpu);
                r = ffmpeg::run(&ff.path, &args, Some(fps), cancel, &mut |s| {
                    on(Progress::Fraction { done: done_before + (prep_share * (s / seconds).min(1.0)) as u64, total });
                });
                match &r {
                    Err(e) if *gpu && !cancel.load(Ordering::Relaxed) => {
                        on(Progress::Log(format!("{name}: cannot keep the video on the graphics card ({e}); scaling on the CPU instead")));
                    }
                    _ => break,
                }
            }
            if let Err(e) = r {
                let _ = fs::remove_file(&temp);
                return Err(if cancel.load(Ordering::Relaxed) { AuthorError::Cancelled } else { AuthorError::Unsupported(e) });
            }
            on(Progress::Log(format!("{name}: prepared in {:.0} s", started.elapsed().as_secs_f64())));
            done_before += prep_share as u64;
            mux_src = temp.clone();
        }
        on(Progress::Phase(format!("Episode {} of {}", i + 1, episodes.len())));
        let clpi = bdmv_dir.join("CLIPINF").join(format!("{name}.clpi"));
        let mut log_lines = Vec::new();
        let r = author_clip(
            &mux_src,
            info.fps,
            &bdmv_dir.join("STREAM").join(format!("{name}.m2ts")),
            &clpi,
            opts,
            cancel,
            &mut |pos, len| on(Progress::Fraction { done: done_before + (ms * pos as f64 / len.max(1) as f64) as u64, total }),
            &mut |l| log_lines.push(l),
        );
        if mux_src != *src {
            let _ = fs::remove_file(&temp);
        }
        let (clip, mut result) = r?;
        result.source = src.clone();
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
        done_before += ms as u64;
        let mut marks = Vec::new();
        let mut t = clip.start;
        while t < clip.end {
            marks.push(Mark { item: 0, time: t });
            t += CHAPTER_EVERY;
        }
        let mpls = bdmv::playlist(&[PlayItem { clip: &name, in_time: clip.start, out_time: clip.end, streams: &clip.streams, still: false }], &marks);
        fs::write(bdmv_dir.join("PLAYLIST").join(format!("{name}.mpls")), mpls)?;
        results.push(result);
    }

    let n = episodes.len() as u32;
    // The menu is clip/playlist n + 1 and movie object n.
    if opts.menu {
        on(Progress::Phase("Episode menu".into()));
        let title = if opts.title.trim().is_empty() {
            MkvReader::open(&episodes[0])
                .ok()
                .and_then(|m| m.info.title.clone())
                .map(|t| series_title(&t))
                .unwrap_or_else(|| series_title(&episodes[0].file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()))
        } else {
            opts.title.trim().to_string()
        };
        let labels: Vec<String> = (1..=n).map(|i| format!("Episode {i}")).collect();
        let name = format!("{:05}", n + 1);
        let (streams, start, end) = crate::menu::write_menu_clip(
            &title,
            &labels,
            &bdmv_dir.join("STREAM").join(format!("{name}.m2ts")),
            &bdmv_dir.join("CLIPINF").join(format!("{name}.clpi")),
        )?;
        let mpls = bdmv::playlist(&[PlayItem { clip: &name, in_time: start, out_time: end, streams: &streams, still: true }], &[Mark { item: 0, time: start }]);
        fs::write(bdmv_dir.join("PLAYLIST").join(format!("{name}.mpls")), mpls)?;
        on(Progress::Log(format!("Menu \"{title}\" with {n} episode buttons")));
    }
    let (objects, first, titles) = navigation(n, opts.menu);
    let mobj = bdmv::movie_objects(&objects);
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

/// Redraws the episode menu of a Blu-ray folder made by [`author`] with a menu, leaving the
/// episodes alone. Returns the number of episode buttons.
pub fn rebuild_menu(out: &Path, title: &str) -> Result<u32> {
    // Either the folder holding BDMV, or BDMV itself.
    let bdmv_dir = if out.join("BDMV/STREAM").is_dir() { out.join("BDMV") } else { out.to_path_buf() };
    if !bdmv_dir.join("STREAM").is_dir() {
        return Err(AuthorError::Unsupported(format!("{} is not a Blu-ray folder (no BDMV\\STREAM in it)", out.display())));
    }
    let mut clips: Vec<u32> = fs::read_dir(bdmv_dir.join("STREAM"))?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".m2ts")?.parse().ok())
        .collect();
    clips.sort_unstable();
    let menu = clips.last().copied().unwrap_or(0);
    let name = format!("{menu:05}");
    let stream = bdmv_dir.join("STREAM").join(format!("{name}.m2ts"));
    // The menu is the last clip, numbered right after the episodes, and only a few MB.
    let is_menu = menu >= 2 && clips == (1..=menu).collect::<Vec<_>>() && fs::metadata(&stream).map(|m| m.len() < 16_000_000).unwrap_or(false);
    if !is_menu {
        return Err(AuthorError::Unsupported(format!("{} has no Bitflare episode menu", out.display())));
    }
    let n = menu - 1;
    let labels: Vec<String> = (1..=n).map(|i| format!("Episode {i}")).collect();
    let clpi = bdmv_dir.join("CLIPINF").join(format!("{name}.clpi"));
    let (streams, start, end) = crate::menu::write_menu_clip(title.trim(), &labels, &stream, &clpi)?;
    let mpls = bdmv::playlist(&[PlayItem { clip: &name, in_time: start, out_time: end, streams: &streams, still: true }], &[Mark { item: 0, time: start }]);
    fs::write(bdmv_dir.join("PLAYLIST").join(format!("{name}.mpls")), &mpls)?;
    fs::write(bdmv_dir.join("BACKUP/PLAYLIST").join(format!("{name}.mpls")), &mpls)?;
    fs::copy(&clpi, bdmv_dir.join("BACKUP/CLIPINF").join(format!("{name}.clpi")))?;
    Ok(n)
}

/// What a file will contribute to the disc, read from its header only.
#[derive(Debug, Clone)]
pub struct EpisodeInfo {
    pub path: PathBuf,
    pub title: Option<String>,
    pub seconds: f64,
    pub width: u32,
    pub height: u32,
    pub fps: Option<f64>,
    pub video_codec: String,
    /// Codec IDs of the audio tracks, in file order.
    pub audio_codecs: Vec<String>,
    /// Bitrate of each audio track in kbit/s where it can be read from the first frame (AC3).
    pub audio_kbps: Vec<Option<u32>>,
    /// ISO 639-2 codes and names of the subtitle tracks that can go on the disc.
    pub subtitles: Vec<(String, String)>,
    /// How FFmpeg must prepare the file (nothing to do when [`Plan::is_native`]).
    pub plan: Plan,
    /// Why the video is re-encoded, in words ("HEVC video").
    pub reencode_reason: Option<String>,
    /// A problem that stops this file from going on a Blu-ray at all, in words.
    pub problem: Option<String>,
}

impl EpisodeInfo {
    /// Bytes on disc with `subtitles` subtitle tracks (≈16 MB per track-hour), and, if the video
    /// is re-encoded, at `video_kbps`. Copied video is the file as it is plus LPCM audio.
    pub fn estimated_bytes(&self, subtitles: usize, video_kbps: u32) -> u64 {
        let hours = self.seconds / 3600.0;
        let subs = subtitles as f64 * hours * 16e6;
        let lpcm = self.seconds * 192_000.0 * 1.2;
        let ac3_640 = self.seconds * 80_000.0 * 1.05;
        let mut audio = 0.0;
        for ((codec, act), kbps) in self.audio_codecs.iter().zip(&self.plan.audio).zip(self.audio_kbps.iter().chain(std::iter::repeat(&None))) {
            audio += match act {
                Action::ToAc3 => ac3_640,
                Action::Drop => 0.0,
                _ if codec.starts_with("A_AAC") => lpcm,
                // A copied AC3 track (already in the file size unless the video is re-encoded).
                _ if self.plan.reencodes_video() => self.seconds * kbps.unwrap_or(640) as f64 * 125.0 * 1.05,
                _ => 0.0,
            };
        }
        let video = if self.plan.reencodes_video() {
            self.seconds * video_kbps as f64 * 125.0 * VIDEO_OVERHEAD
        } else {
            std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0) as f64
        };
        (video + audio + subs) as u64
    }
}

fn codec_name(id: &str) -> &str {
    match id {
        "V_MPEGH/ISO/HEVC" => "HEVC (H.265)",
        "V_AV1" => "AV1",
        "V_VP9" => "VP9",
        "V_VP8" => "VP8",
        "V_MPEG2" => "MPEG-2",
        "V_MPEG4/ISO/AVC" => "H.264",
        "V_MS/VFW/FOURCC" => "AVI-style (VfW)",
        other => other.trim_start_matches("V_"),
    }
}

/// Why `v` must be re-encoded for Blu-ray, or `None` when it can be copied.
fn reencode_reason(v: &Track) -> Option<String> {
    if v.codec_id != "V_MPEG4/ISO/AVC" {
        return Some(format!("{} video", codec_name(&v.codec_id)));
    }
    if !matches!((v.width, v.height), (1920, 1080) | (1440, 1080) | (1280, 720)) {
        return Some(format!("{}×{} picture", v.width, v.height));
    }
    let sps = AvcConfig::parse(&v.codec_private).ok().and_then(|c| c.sps.first().and_then(|s| h264::parse_sps(s)));
    match sps {
        None => Some("unreadable H.264 settings".into()),
        Some(s) if !matches!(s.profile, 66 | 77 | 100) => Some(if s.profile == 110 { "10-bit H.264".into() } else { format!("H.264 profile {}", s.profile) }),
        Some(s) if s.level > 41 => Some(format!("H.264 level {}.{}", s.level / 10, s.level % 10)),
        Some(s) if !s.frame_mbs_only => Some("interlaced H.264".into()),
        _ => None,
    }
}

/// Bitrate of an AC3 frame (kbit/s), from its frmsizecod.
fn ac3_kbps(frame: &[u8]) -> Option<u32> {
    const RATES: [u32; 19] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
    if frame.len() < 5 || frame[0] != 0x0B || frame[1] != 0x77 {
        return None;
    }
    RATES.get((frame[4] & 0x3F) as usize >> 1).copied()
}

/// Movie objects, the First Play / Top Menu entry and the title entries for `n` episodes.
///
/// Objects 0..n play the episodes, each jumping to the next title. Object n is the disc's
/// entry point, never a title itself: the episode menu, or without one an object that jumps
/// to title 1. Pointing First Play and Top Menu straight at the first title's own object is
/// valid on paper and plays in VLC, but Sony players refuse such a disc as unreadable.
fn navigation(n: u32, menu: bool) -> (Vec<MovieObject>, IndexEntry, Vec<IndexEntry>) {
    let mut objects: Vec<MovieObject> = (0..n)
        .map(|i| {
            let mut commands = vec![Command::PlayPlaylist(i + 1)];
            if i + 1 < n {
                commands.push(Command::JumpTitle(i + 2));
            } else if menu {
                commands.push(Command::JumpObject(n));
            }
            MovieObject { resume_intention: true, menu_call_mask: false, title_search_mask: false, commands }
        })
        .collect();
    let entry = if menu {
        Command::PlayPlaylist(n + 1)
    } else {
        Command::JumpTitle(1)
    };
    objects.push(MovieObject { resume_intention: false, menu_call_mask: true, title_search_mask: true, commands: vec![entry] });
    let titles = (0..n).map(|i| IndexEntry { object: i as u16, interactive: false }).collect();
    (objects, IndexEntry { object: n as u16, interactive: menu }, titles)
}

/// Reads an MKV's header (and the first audio frames) and works out how it goes on a Blu-ray.
pub fn analyze(path: &Path) -> Result<EpisodeInfo> {
    let mut m = MkvReader::open(path)?;
    let ac3: Vec<u64> = m.tracks.iter().filter(|t| t.kind == TrackKind::Audio && t.codec_id == "A_AC3").map(|t| t.number).collect();
    let mut rates: Vec<(u64, u32)> = Vec::new();
    let mut seen = 0;
    while rates.len() < ac3.len() && seen < 5_000 {
        let Ok(Some(f)) = m.next_frame() else { break };
        seen += 1;
        if ac3.contains(&f.track) && !rates.iter().any(|r| r.0 == f.track)
            && let Some(k) = ac3_kbps(&f.data)
        {
            rates.push((f.track, k));
        }
    }
    let video = m.tracks.iter().find(|t| t.kind == TrackKind::Video);
    let audios: Vec<&Track> = m.tracks.iter().filter(|t| t.kind == TrackKind::Audio).collect();
    let sub_tracks: Vec<&Track> = m.tracks.iter().filter(|t| t.kind == TrackKind::Subtitle).collect();
    let reason = video.and_then(reencode_reason);
    let audio_plan: Vec<Action> = audios
        .iter()
        .map(|a| {
            let rate_ok = a.sample_rate as u32 == lpcm::SAMPLE_RATE;
            if rate_ok && (a.codec_id == "A_AC3" || a.codec_id.starts_with("A_AAC") && a.channels <= 2) { Action::Copy } else { Action::ToAc3 }
        })
        .collect();
    let sub_plan: Vec<Action> = sub_tracks
        .iter()
        .map(|s| match s.codec_id.as_str() {
            "S_TEXT/UTF8" | "S_HDMV/PGS" => Action::Copy,
            "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => Action::ToText,
            _ => Action::Drop,
        })
        .collect();
    let subtitles = sub_tracks
        .iter()
        .zip(&sub_plan)
        .filter(|(_, a)| **a != Action::Drop)
        .map(|(t, _)| (t.language.clone(), if t.name.is_empty() { t.language.clone() } else { t.name.clone() }))
        .collect();
    let fps = video.and_then(|v| v.fps());
    let plan = Plan {
        video: match &reason {
            Some(_) => Action::Reencode { scale: video.is_some_and(|v| !matches!((v.width, v.height), (1920, 1080) | (1440, 1080) | (1280, 720))) },
            None => Action::Copy,
        },
        audio: audio_plan,
        subtitles: sub_plan,
    };
    let problem = match video {
        None => Some("no video track".into()),
        Some(_) if audios.is_empty() => Some("no audio track".into()),
        Some(v) => match fps {
            None => Some("the video does not state its frame rate".into()),
            Some(f) => {
                // Scaled video becomes 1080p; check only the frame rate then.
                let probe = Track { width: 1920, height: 1080, ..v.clone() };
                video_coding(if plan.reencodes_video() { &probe } else { v }, f).err().map(|e| e.to_string())
            }
        },
    };
    Ok(EpisodeInfo {
        path: path.to_path_buf(),
        title: m.info.title.clone(),
        seconds: m.info.duration_ns.unwrap_or(0) as f64 / 1e9,
        width: video.map(|v| v.width).unwrap_or(0),
        height: video.map(|v| v.height).unwrap_or(0),
        fps,
        video_codec: video.map(|v| v.codec_id.clone()).unwrap_or_default(),
        audio_codecs: audios.iter().map(|a| a.codec_id.clone()).collect(),
        audio_kbps: audios.iter().map(|a| rates.iter().find(|r| r.0 == a.number).map(|r| r.1)).collect(),
        subtitles,
        plan,
        reencode_reason: reason,
        problem,
    })
}

#[cfg(test)]
mod tests {
    use super::series_title;

    #[test]
    fn discs_start_from_their_own_object_with_or_without_a_menu() {
        use crate::bdmv::Command;
        for menu in [false, true] {
            let (objects, first, titles) = super::navigation(1, menu);
            assert_eq!(objects.len(), 2, "menu: {menu}");
            assert_eq!(titles.len(), 1);
            assert_eq!(titles[0].object, 0);
            // First Play and Top Menu never point at the movie's own title object.
            assert_eq!(first.object, 1);
            assert_eq!(first.interactive, menu);
            assert_eq!(objects[0].commands[0], Command::PlayPlaylist(1));
        }
        let (objects, _, _) = super::navigation(1, false);
        assert_eq!(objects[1].commands, vec![Command::JumpTitle(1)]);
        assert_eq!(objects[0].commands.len(), 1, "a single movie just ends");
        let (objects, _, _) = super::navigation(2, true);
        assert_eq!(objects[0].commands, vec![Command::PlayPlaylist(1), Command::JumpTitle(2)]);
        assert_eq!(objects[1].commands, vec![Command::PlayPlaylist(2), Command::JumpObject(2)]);
        assert_eq!(objects[2].commands, vec![Command::PlayPlaylist(3)]);
    }

    #[test]
    fn ac3_bitrates() {
        assert_eq!(super::ac3_kbps(&[0x0B, 0x77, 0x36, 0xAD, 0x24, 0x40]), Some(640));
        assert_eq!(super::ac3_kbps(&[0x0B, 0x77, 0, 0, 0x14]), Some(192));
        assert_eq!(super::ac3_kbps(&[0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn titles_from_names() {
        assert_eq!(series_title("A Bona Fide Killer 2026 S01E01"), "A Bona Fide Killer");
        assert_eq!(series_title("A.Bona.Fide.Killer.2026.S01E01.1080p.VIKI.WEB-DL.AAC2.0.H.264-DUSKLiGHT.mkv"), "A Bona Fide Killer");
        assert_eq!(series_title("Some.Show.S02E10.720p.mkv"), "Some Show");
    }
}
