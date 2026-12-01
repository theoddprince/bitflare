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

/// Muxes one episode into `stream_path` and writes its clip info.
fn author_clip(
    src: &Path,
    stream_path: &Path,
    clpi_path: &Path,
    opts: &AuthorOptions,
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
    let wanted = |t: &Track| {
        t.kind == TrackKind::Subtitle
            && t.codec_id == "S_TEXT/UTF8"
            && opts.subtitle_languages.as_ref().is_none_or(|l| l.iter().any(|x| x == &t.language))
    };
    let sub_tracks: Vec<Track> = m.tracks.iter().filter(|t| wanted(t)).cloned().collect();
    for t in m.tracks.iter().filter(|t| t.kind == TrackKind::Subtitle && t.codec_id != "S_TEXT/UTF8") {
        log(format!("note: subtitle track {} ({}) uses {}, which cannot be converted yet; skipped", t.number, t.language, t.codec_id));
    }
    let mut cues: Vec<Vec<Cue>> = vec![Vec::new(); sub_tracks.len()];
    let mut indices = Vec::new();
    while let Some(f) = m.next_frame()? {
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthorError::Cancelled);
        }
        if f.track == video.number {
            indices.push((f.time_ns as f64 / dur_ns).round() as i64);
        } else if let Some(k) = sub_tracks.iter().position(|t| t.number == f.track) {
            let end = f.time_ns + f.duration_ns.unwrap_or(2_000_000_000) as i64;
            cues[k].push(Cue { start_ns: f.time_ns, end_ns: end, text: String::from_utf8_lossy(&f.data).into_owned() });
        }
    }
    for c in &mut cues {
        c.sort_by_key(|c| c.start_ns);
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
    let video_coding = video_coding(&video, fps)?;
    let rate = match video_coding {
        Coding::H264 { rate, .. } => rate,
        _ => 2,
    };
    let mut streams = vec![
        Stream { pid: ts::VIDEO_PID, coding: video_coding },
        Stream {
            pid: ts::AUDIO_PID,
            coding: Coding::Lpcm { format: 3, rate: 1, lang: bdmv::lang(&audio.language) },
        },
    ];
    let mut es = vec![
        EsInfo { pid: ts::VIDEO_PID, stream_type: stream_type::H264, lang: None },
        EsInfo { pid: ts::AUDIO_PID, stream_type: stream_type::LPCM, lang: Some(bdmv::lang(&audio.language)) },
    ];
    let mut pg_tracks = Vec::new();
    for (k, (t, c)) in sub_tracks.iter().zip(cues).enumerate() {
        let pid = ts::PG_PID + k as u16;
        streams.push(Stream { pid, coding: Coding::Pg { lang: bdmv::lang(&t.language) } });
        es.push(EsInfo { pid, stream_type: stream_type::PG, lang: Some(bdmv::lang(&t.language)) });
        pg_tracks.push((pid, c));
    }
    let (sub_events, sub_bytes) = render_subtitles(&pg_tracks, base, rate, cancel)?;
    if !pg_tracks.is_empty() {
        log(format!(
            "{} subtitle languages, {} subtitle events, {:.1} MB of PGS graphics",
            pg_tracks.len(),
            sub_events.len(),
            sub_bytes as f64 / 1e6
        ));
    }
    let mut sub_events = sub_events.into_iter().peekable();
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
            progress(pos);
        }
    }
    if let (Some(frame), Some(start)) = (packer.flush(), audio_start) {
        let k = packer.emitted / lpcm::FRAME_SAMPLES as u64 - 1;
        let pts = start + k * lpcm::FRAME_TICKS;
        heap.push(Reverse(Queued { arrival: (pts * ts::SYSTEM_PER_PTS).saturating_sub(AUDIO_LEAD), seq, pid: ts::AUDIO_PID, stream_id: 0xBD, pts, dts: None, intra: false, data: frame }));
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
pub fn author(episodes: &[PathBuf], out: &Path, opts: &AuthorOptions, cancel: &AtomicBool, on: &mut dyn FnMut(Progress)) -> Result<Vec<ClipResult>> {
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
            opts,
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
    let mut objects: Vec<MovieObject> = (0..n)
        .map(|i| {
            let mut commands = vec![Command::PlayPlaylist(i + 1)];
            if i + 1 < n {
                commands.push(Command::JumpTitle(i + 2));
            } else if opts.menu {
                commands.push(Command::JumpObject(n));
            }
            MovieObject { resume_intention: true, menu_call_mask: false, title_search_mask: false, commands }
        })
        .collect();
    if opts.menu {
        objects.push(MovieObject { resume_intention: false, menu_call_mask: true, title_search_mask: true, commands: vec![Command::PlayPlaylist(n + 1)] });
    }
    let mobj = bdmv::movie_objects(&objects);
    let titles: Vec<IndexEntry> = (0..n).map(|i| IndexEntry { object: i as u16, interactive: false }).collect();
    let first = if opts.menu { IndexEntry { object: n as u16, interactive: true } } else { IndexEntry { object: 0, interactive: false } };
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
    pub audio_codec: Option<String>,
    /// ISO 639-2 codes and names of the text subtitle tracks.
    pub subtitles: Vec<(String, String)>,
    /// A problem that stops this file from going on a Blu-ray, in words.
    pub problem: Option<String>,
}

impl EpisodeInfo {
    /// Bytes on disc: the video as is, LPCM audio, and `languages` subtitle tracks
    /// (≈16 MB per language-hour, measured), plus transport stream overhead.
    pub fn estimated_bytes(&self, languages: usize) -> u64 {
        let video = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0) as f64;
        let audio = self.seconds * 192_000.0 * 1.2;
        let subs = languages as f64 * self.seconds / 3600.0 * 16e6;
        (video + audio + subs) as u64
    }
}

/// Reads an MKV's header and checks whether it can go on a Blu-ray as authored here.
pub fn analyze(path: &Path) -> Result<EpisodeInfo> {
    let m = MkvReader::open(path)?;
    let video = m.tracks.iter().find(|t| t.kind == TrackKind::Video);
    let audio = m.tracks.iter().find(|t| t.kind == TrackKind::Audio);
    let mut info = EpisodeInfo {
        path: path.to_path_buf(),
        title: m.info.title.clone(),
        seconds: m.info.duration_ns.unwrap_or(0) as f64 / 1e9,
        width: video.map(|v| v.width).unwrap_or(0),
        height: video.map(|v| v.height).unwrap_or(0),
        fps: video.and_then(|v| v.fps()),
        video_codec: video.map(|v| v.codec_id.clone()).unwrap_or_default(),
        audio_codec: audio.map(|a| a.codec_id.clone()),
        subtitles: m
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Subtitle && t.codec_id == "S_TEXT/UTF8")
            .map(|t| (t.language.clone(), if t.name.is_empty() { t.language.clone() } else { t.name.clone() }))
            .collect(),
        problem: None,
    };
    info.problem = match (video, audio) {
        (None, _) => Some("no video track".into()),
        (Some(v), _) if v.codec_id != "V_MPEG4/ISO/AVC" => Some(format!("video is {} (H.264 needed)", v.codec_id)),
        (_, None) => Some("no audio track".into()),
        (_, Some(a)) if !a.codec_id.starts_with("A_AAC") => Some(format!("audio is {} (only AAC is converted so far)", a.codec_id)),
        (_, Some(a)) if a.sample_rate as u32 != lpcm::SAMPLE_RATE => Some(format!("audio is {} Hz (48 kHz needed)", a.sample_rate)),
        (Some(v), _) => video_coding(v, info.fps.unwrap_or(0.0)).err().map(|e| e.to_string()),
    };
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::series_title;

    #[test]
    fn titles_from_names() {
        assert_eq!(series_title("A Bona Fide Killer 2026 S01E01"), "A Bona Fide Killer");
        assert_eq!(series_title("A.Bona.Fide.Killer.2026.S01E01.1080p.VIKI.WEB-DL.AAC2.0.H.264-DUSKLiGHT.mkv"), "A Bona Fide Killer");
        assert_eq!(series_title("Some.Show.S02E10.720p.mkv"), "Some Show");
    }
}
