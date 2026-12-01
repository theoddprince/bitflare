//! Matroska (MKV) demuxer: track list, then every frame in file order.
//!
//! Handles SimpleBlock and BlockGroup (with BlockDuration, needed for subtitles), Xiph /
//! EBML / fixed-size lacing, clusters and segments of unknown size, and per-track
//! ContentCompression (zlib and header stripping).

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum MkvError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("not a Matroska file: {0}")]
    Format(String),
}

pub type Result<T> = std::result::Result<T, MkvError>;

fn bad(msg: impl Into<String>) -> MkvError {
    MkvError::Format(msg.into())
}

mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TITLE: u32 = 0x7BA9;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const NAME: u32 = 0x536E;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const FLAG_FORCED: u32 = 0x55AA;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
    pub const CONTENT_ENCODINGS: u32 = 0x6D80;
    pub const CONTENT_ENCODING: u32 = 0x6240;
    pub const CONTENT_COMPRESSION: u32 = 0x5034;
    pub const CONTENT_COMP_ALGO: u32 = 0x4254;
    pub const CONTENT_COMP_SETTINGS: u32 = 0x4255;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CLUSTER_TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compression {
    None,
    Zlib,
    /// These bytes were removed from the start of every frame and must be put back.
    HeaderStripping(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub number: u64,
    pub kind: TrackKind,
    pub codec_id: String,
    pub codec_private: Vec<u8>,
    /// ISO 639-2 code (e.g. "eng"), or the BCP 47 tag when that is all the file has.
    pub language: String,
    pub name: String,
    pub default_duration_ns: Option<u64>,
    pub codec_delay_ns: u64,
    pub default: bool,
    pub forced: bool,
    pub width: u32,
    pub height: u32,
    pub sample_rate: f64,
    pub channels: u32,
    pub compression: Compression,
}

impl Track {
    fn new() -> Track {
        Track {
            number: 0,
            kind: TrackKind::Other(0),
            codec_id: String::new(),
            codec_private: Vec::new(),
            language: "eng".into(),
            name: String::new(),
            default_duration_ns: None,
            codec_delay_ns: 0,
            default: true,
            forced: false,
            width: 0,
            height: 0,
            sample_rate: 8000.0,
            channels: 1,
            compression: Compression::None,
        }
    }

    /// Frame rate from DefaultDuration, when the file states it.
    pub fn fps(&self) -> Option<f64> {
        self.default_duration_ns.filter(|&d| d > 0).map(|d| 1e9 / d as f64)
    }
}

/// One frame (or one laced sub-frame) of a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub track: u64,
    /// Presentation time in nanoseconds from the start of the file.
    pub time_ns: i64,
    pub duration_ns: Option<u64>,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    pub timestamp_scale: u64,
    pub duration_ns: Option<u64>,
    pub title: Option<String>,
}

fn read_byte(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

/// Reads an element ID (marker bits kept). `None` at end of file.
fn read_id(r: &mut impl Read) -> Result<Option<u32>> {
    let first = match read_byte(r) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let len = first.leading_zeros() + 1;
    if len > 4 {
        return Err(bad(format!("invalid element ID byte {first:#04x}")));
    }
    let mut v = first as u32;
    for _ in 1..len {
        v = (v << 8) | read_byte(r)? as u32;
    }
    Ok(Some(v))
}

/// Reads an element size; `None` means "unknown size".
fn read_size(r: &mut impl Read) -> Result<Option<u64>> {
    let first = read_byte(r)?;
    let len = first.leading_zeros() + 1;
    if len > 8 {
        return Err(bad("invalid element size"));
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut v = (first & mask) as u64;
    let mut all_ones = (first & mask) == mask;
    for _ in 1..len {
        let b = read_byte(r)?;
        all_ones &= b == 0xFF;
        v = (v << 8) | b as u64;
    }
    Ok(if all_ones { None } else { Some(v) })
}

/// Variable-size integer inside block data (lacing sizes, track numbers).
fn vint(data: &[u8], at: &mut usize) -> Option<u64> {
    let first = *data.get(*at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = (first as u64) & (0xFF >> len);
    for k in 1..len {
        v = (v << 8) | *data.get(*at + k)? as u64;
    }
    *at += len;
    Some(v)
}

fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |v, &x| (v << 8) | x as u64)
}

fn float(b: &[u8]) -> f64 {
    match b.len() {
        4 => f32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f64,
        8 => f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        _ => 0.0,
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim_end_matches('\0').to_string()
}

/// Children of a master element held in memory: (id, payload).
fn children(data: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut cur = io::Cursor::new(data);
    while (cur.position() as usize) < data.len() {
        let Ok(Some(i)) = read_id(&mut cur) else { break };
        let Ok(Some(size)) = read_size(&mut cur) else { break };
        let start = cur.position() as usize;
        let end = (start + size as usize).min(data.len());
        out.push((i, &data[start..end]));
        cur.set_position(end as u64);
    }
    out
}

fn parse_track(data: &[u8]) -> Track {
    let mut t = Track::new();
    let mut bcp47 = None;
    for (i, v) in children(data) {
        match i {
            id::TRACK_NUMBER => t.number = uint(v),
            id::TRACK_TYPE => {
                t.kind = match uint(v) {
                    1 => TrackKind::Video,
                    2 => TrackKind::Audio,
                    17 => TrackKind::Subtitle,
                    n => TrackKind::Other(n),
                }
            }
            id::CODEC_ID => t.codec_id = text(v),
            id::CODEC_PRIVATE => t.codec_private = v.to_vec(),
            id::CODEC_DELAY => t.codec_delay_ns = uint(v),
            id::LANGUAGE => t.language = text(v),
            id::LANGUAGE_BCP47 => bcp47 = Some(text(v)),
            id::NAME => t.name = text(v),
            id::DEFAULT_DURATION => t.default_duration_ns = Some(uint(v)),
            id::FLAG_DEFAULT => t.default = uint(v) != 0,
            id::FLAG_FORCED => t.forced = uint(v) != 0,
            id::VIDEO => {
                for (k, x) in children(v) {
                    match k {
                        id::PIXEL_WIDTH => t.width = uint(x) as u32,
                        id::PIXEL_HEIGHT => t.height = uint(x) as u32,
                        _ => {}
                    }
                }
            }
            id::AUDIO => {
                for (k, x) in children(v) {
                    match k {
                        id::SAMPLING_FREQUENCY => t.sample_rate = float(x),
                        id::CHANNELS => t.channels = uint(x) as u32,
                        _ => {}
                    }
                }
            }
            id::CONTENT_ENCODINGS => {
                for (_, enc) in children(v).into_iter().filter(|(k, _)| *k == id::CONTENT_ENCODING) {
                    for (_, comp) in children(enc).into_iter().filter(|(k, _)| *k == id::CONTENT_COMPRESSION) {
                        let mut algo = 0;
                        let mut settings = Vec::new();
                        for (k, x) in children(comp) {
                            match k {
                                id::CONTENT_COMP_ALGO => algo = uint(x),
                                id::CONTENT_COMP_SETTINGS => settings = x.to_vec(),
                                _ => {}
                            }
                        }
                        t.compression = match algo {
                            0 => Compression::Zlib,
                            3 => Compression::HeaderStripping(settings),
                            _ => Compression::None,
                        };
                    }
                }
            }
            _ => {}
        }
    }
    // Files with only the newer BCP 47 tag ("de", "pt-BR"): map to ISO 639-2 where we can.
    if let Some(tag) = bcp47 {
        let primary = tag.split('-').next().unwrap_or("").to_ascii_lowercase();
        if let Some(code) = iso639_2(&primary) {
            t.language = code.to_string();
        } else if t.language == "eng" || t.language.is_empty() {
            t.language = primary;
        }
    }
    t
}

/// ISO 639-1 (two letters) to ISO 639-2/B (three letters), as Blu-ray stream tables expect.
pub fn iso639_2(code: &str) -> Option<&'static str> {
    Some(match code {
        "ar" | "ara" => "ara",
        "de" | "ger" | "deu" => "ger",
        "en" | "eng" => "eng",
        "es" | "spa" => "spa",
        "fr" | "fre" | "fra" => "fre",
        "hi" | "hin" => "hin",
        "id" | "ind" => "ind",
        "it" | "ita" => "ita",
        "ja" | "jpn" => "jpn",
        "ko" | "kor" => "kor",
        "ms" | "may" | "msa" => "may",
        "nl" | "dut" | "nld" => "dut",
        "pl" | "pol" => "pol",
        "pt" | "por" => "por",
        "ro" | "rum" | "ron" => "rum",
        "ru" | "rus" => "rus",
        "sv" | "swe" => "swe",
        "th" | "tha" => "tha",
        "tr" | "tur" => "tur",
        "vi" | "vie" => "vie",
        "zh" | "chi" | "zho" => "chi",
        _ => return None,
    })
}

/// Streams a Matroska file: [`MkvReader::open`] reads the header, then
/// [`MkvReader::next_frame`] returns frames in file order.
pub struct MkvReader {
    r: BufReader<File>,
    pub info: Info,
    pub tracks: Vec<Track>,
    file_len: u64,
    /// End of the segment, when its size is known.
    segment_end: Option<u64>,
    cluster_time: i64,
    /// End of the current cluster, when its size is known.
    cluster_end: Option<u64>,
    pending: std::collections::VecDeque<Frame>,
}

impl MkvReader {
    pub fn open(path: &Path) -> Result<MkvReader> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut r = BufReader::with_capacity(1 << 20, file);
        if read_id(&mut r)? != Some(id::EBML) {
            return Err(bad("missing EBML header"));
        }
        let size = read_size(&mut r)?.ok_or_else(|| bad("EBML header of unknown size"))?;
        r.seek_relative(size as i64)?;
        if read_id(&mut r)? != Some(id::SEGMENT) {
            return Err(bad("missing Segment"));
        }
        let seg_size = read_size(&mut r)?;
        let seg_start = r.stream_position()?;
        let mut m = MkvReader {
            r,
            info: Info { timestamp_scale: 1_000_000, duration_ns: None, title: None },
            tracks: Vec::new(),
            file_len,
            segment_end: seg_size.map(|s| seg_start + s),
            cluster_time: 0,
            cluster_end: None,
            pending: Default::default(),
        };
        // Read top-level elements up to the first cluster.
        let mut duration = None;
        loop {
            let pos = m.r.stream_position()?;
            let Some(i) = read_id(&mut m.r)? else { break };
            let size = read_size(&mut m.r)?;
            if i == id::CLUSTER {
                m.r.seek(SeekFrom::Start(pos))?;
                break;
            }
            let size = size.ok_or_else(|| bad(format!("element {i:#x} of unknown size before the first cluster")))?;
            match i {
                id::INFO | id::TRACKS => {
                    let mut buf = vec![0u8; size as usize];
                    m.r.read_exact(&mut buf)?;
                    if i == id::INFO {
                        for (k, v) in children(&buf) {
                            match k {
                                id::TIMESTAMP_SCALE => m.info.timestamp_scale = uint(v).max(1),
                                id::DURATION => duration = Some(float(v)),
                                id::TITLE => m.info.title = Some(text(v)),
                                _ => {}
                            }
                        }
                    } else {
                        m.tracks = children(&buf)
                            .into_iter()
                            .filter(|(k, _)| *k == id::TRACK_ENTRY)
                            .map(|(_, v)| parse_track(v))
                            .collect();
                    }
                }
                _ => {
                    m.r.seek_relative(size as i64)?;
                }
            }
        }
        m.info.duration_ns = duration.map(|d| (d * m.info.timestamp_scale as f64) as u64);
        if m.tracks.is_empty() {
            return Err(bad("no tracks"));
        }
        Ok(m)
    }

    pub fn track(&self, number: u64) -> Option<&Track> {
        self.tracks.iter().find(|t| t.number == number)
    }

    /// Bytes read so far, for progress.
    pub fn position(&mut self) -> u64 {
        self.r.stream_position().unwrap_or(0)
    }

    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        loop {
            if let Some(f) = self.pending.pop_front() {
                return Ok(Some(f));
            }
            let pos = self.r.stream_position()?;
            if self.segment_end.is_some_and(|e| pos >= e) || pos >= self.file_len {
                return Ok(None);
            }
            if self.cluster_end.is_some_and(|e| pos >= e) {
                self.cluster_end = None;
            }
            let Some(i) = read_id(&mut self.r)? else { return Ok(None) };
            let size = read_size(&mut self.r)?;
            match i {
                id::CLUSTER => {
                    let start = self.r.stream_position()?;
                    self.cluster_end = size.map(|s| start + s);
                }
                id::CLUSTER_TIMESTAMP => {
                    let v = self.read_payload(size)?;
                    self.cluster_time = uint(&v) as i64;
                }
                id::SIMPLE_BLOCK => {
                    let v = self.read_payload(size)?;
                    self.parse_block(&v, None, true)?;
                }
                id::BLOCK_GROUP => {
                    let v = self.read_payload(size)?;
                    let mut block = None;
                    let mut duration = None;
                    let mut has_reference = false;
                    for (k, x) in children(&v) {
                        match k {
                            id::BLOCK => block = Some(x.to_vec()),
                            id::BLOCK_DURATION => duration = Some(uint(x)),
                            id::REFERENCE_BLOCK => has_reference = true,
                            _ => {}
                        }
                    }
                    if let Some(b) = block {
                        self.parse_block(&b, duration, !has_reference)?;
                    }
                }
                _ => {
                    // Cues, tags, attachments, void, CRC, ...: skip.
                    let size = size.ok_or_else(|| bad(format!("element {i:#x} of unknown size")))?;
                    self.r.seek_relative(size as i64)?;
                }
            }
        }
    }

    fn read_payload(&mut self, size: Option<u64>) -> Result<Vec<u8>> {
        let size = size.ok_or_else(|| bad("block of unknown size"))?;
        if size > 256 << 20 {
            return Err(bad(format!("block of {size} bytes")));
        }
        let mut buf = vec![0u8; size as usize];
        self.r.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Splits a (Simple)Block into frames and queues them.
    fn parse_block(&mut self, b: &[u8], duration: Option<u64>, keyframe_if_group: bool) -> Result<()> {
        let mut at = 0;
        let track = vint(b, &mut at).ok_or_else(|| bad("bad block track number"))?;
        if b.len() < at + 3 {
            return Err(bad("short block"));
        }
        let rel = i16::from_be_bytes([b[at], b[at + 1]]) as i64;
        let flags = b[at + 2];
        at += 3;
        let keyframe = flags & 0x80 != 0 || (keyframe_if_group && duration.is_some());
        let lacing = (flags >> 1) & 0x03;
        let payload = &b[at..];
        let frames: Vec<&[u8]> = match lacing {
            0 => vec![payload],
            _ => split_lacing(payload, lacing).ok_or_else(|| bad("bad lacing"))?,
        };
        let scale = self.info.timestamp_scale as i64;
        let time_ns = (self.cluster_time + rel) * scale;
        let track_info = self.tracks.iter().find(|t| t.number == track);
        let frame_dur = track_info.and_then(|t| t.default_duration_ns);
        let compression = track_info.map(|t| t.compression.clone()).unwrap_or(Compression::None);
        for (n, data) in frames.into_iter().enumerate() {
            let data = match &compression {
                Compression::None => data.to_vec(),
                Compression::HeaderStripping(h) => [h.as_slice(), data].concat(),
                Compression::Zlib => {
                    let mut out = Vec::new();
                    flate2::read::ZlibDecoder::new(data).read_to_end(&mut out)?;
                    out
                }
            };
            self.pending.push_back(Frame {
                track,
                time_ns: time_ns + n as i64 * frame_dur.unwrap_or(0) as i64,
                duration_ns: duration.map(|d| d * scale as u64).or(frame_dur),
                keyframe: keyframe || lacing != 0,
                data,
            });
        }
        Ok(())
    }
}

fn split_lacing(p: &[u8], lacing: u8) -> Option<Vec<&[u8]>> {
    let count = *p.first()? as usize + 1;
    let mut at = 1;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        1 => {
            // Xiph: each size is a run of 255s plus a final byte.
            for _ in 0..count - 1 {
                let mut s = 0usize;
                loop {
                    let b = *p.get(at)? as usize;
                    at += 1;
                    s += b;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        3 => {
            // EBML: first size as vint, then signed differences.
            let first = vint(p, &mut at)? as i64;
            sizes.push(first as usize);
            let mut prev = first;
            for _ in 1..count - 1 {
                let start = at;
                let raw = vint(p, &mut at)? as i64;
                let len = (at - start) as u32;
                let bias = (1i64 << (7 * len - 1)) - 1;
                prev += raw - bias;
                sizes.push(usize::try_from(prev).ok()?);
            }
        }
        2 => {
            let total = p.len() - at;
            if !total.is_multiple_of(count) {
                return None;
            }
            sizes = vec![total / count; count - 1];
        }
        _ => return None,
    }
    let used: usize = sizes.iter().sum();
    let last = (p.len() - at).checked_sub(used)?;
    sizes.push(last);
    let mut out = Vec::with_capacity(count);
    for s in sizes {
        out.push(p.get(at..at + s)?);
        at += s;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let idb = id.to_be_bytes();
        let skip = idb.iter().take_while(|&&b| b == 0).count();
        v.extend(&idb[skip..]);
        // 8-byte size for simplicity.
        v.push(0x01);
        v.extend(&(payload.len() as u64).to_be_bytes()[1..]);
        v.extend(payload);
        v
    }

    fn sample_file() -> Vec<u8> {
        let track = |n: u8, kind: u8, codec: &str, extra: Vec<u8>| {
            let mut t = el(id::TRACK_NUMBER, &[n]);
            t.extend(el(id::TRACK_TYPE, &[kind]));
            t.extend(el(id::CODEC_ID, codec.as_bytes()));
            t.extend(extra);
            el(id::TRACK_ENTRY, &t)
        };
        let mut tracks = track(1, 1, "V_MPEG4/ISO/AVC", el(id::DEFAULT_DURATION, &41_666_667u32.to_be_bytes()));
        tracks.extend(track(2, 17, "S_TEXT/UTF8", {
            let mut v = el(id::LANGUAGE, b"ger");
            let mut comp = el(id::CONTENT_COMP_ALGO, &[3]);
            comp.extend(el(id::CONTENT_COMP_SETTINGS, b"Hal"));
            v.extend(el(id::CONTENT_ENCODINGS, &el(id::CONTENT_ENCODING, &el(id::CONTENT_COMPRESSION, &comp))));
            v
        }));
        let mut seg = el(id::INFO, &el(id::TIMESTAMP_SCALE, &[0x0F, 0x42, 0x40]));
        seg.extend(el(id::TRACKS, &tracks));
        let mut cluster = el(id::CLUSTER_TIMESTAMP, &[0x03, 0xE8]); // 1000 ms
        // SimpleBlock: track 1 (0x81), +42 ms, keyframe, Xiph lacing of 2 frames (3 + 2 bytes).
        cluster.extend(el(id::SIMPLE_BLOCK, &[0x81, 0x00, 0x2A, 0x82, 0x01, 0x03, b'a', b'b', b'c', b'd', b'e']));
        // BlockGroup: track 2, +100 ms, 2000 ms duration, header-stripped "lo".
        let mut group = el(id::BLOCK, &[0x82, 0x00, 0x64, 0x00, b'l', b'o']);
        group.extend(el(id::BLOCK_DURATION, &[0x07, 0xD0]));
        cluster.extend(el(id::BLOCK_GROUP, &group));
        seg.extend(el(id::CLUSTER, &cluster));
        let mut file = el(id::EBML, &el(0x4282, b"matroska"));
        // Segment of unknown size.
        file.extend([0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        file.extend(seg);
        file
    }

    #[test]
    fn reads_tracks_and_frames() {
        let p = std::env::temp_dir().join(format!("bc-video-mkv-{}.mkv", std::process::id()));
        std::fs::write(&p, sample_file()).unwrap();
        let mut m = MkvReader::open(&p).unwrap();
        assert_eq!(m.tracks.len(), 2);
        assert_eq!(m.tracks[0].kind, TrackKind::Video);
        assert!((m.tracks[0].fps().unwrap() - 24.0).abs() < 0.001);
        assert_eq!(m.tracks[1].language, "ger");
        let a = m.next_frame().unwrap().unwrap();
        let b = m.next_frame().unwrap().unwrap();
        assert_eq!((a.data.as_slice(), a.time_ns), (&b"abc"[..], 1_042_000_000));
        assert_eq!(b.data, b"de");
        assert_eq!(b.time_ns, 1_042_000_000 + 41_666_667);
        let s = m.next_frame().unwrap().unwrap();
        assert_eq!((s.track, s.data.as_slice()), (2, &b"Hallo"[..]));
        assert_eq!((s.time_ns, s.duration_ns), (1_100_000_000, Some(2_000_000_000)));
        assert!(m.next_frame().unwrap().is_none());
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn ebml_lacing_sizes() {
        // 3 frames: first size 4 (vint 0x84), second = 4 + (-1) -> raw 0xBE (bias 63), last = rest.
        let mut p = vec![2u8, 0x84, 0xBE];
        p.extend(b"aaaabbbcc");
        let parts = split_lacing(&p, 3).unwrap();
        assert_eq!(parts, vec![&b"aaaa"[..], &b"bbb"[..], &b"cc"[..]]);
    }
}
