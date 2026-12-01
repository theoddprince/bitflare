//! Writers for the BDMV navigation files: clip info (CLPI), playlists (MPLS), movie objects
//! and the index. Field order and widths follow libbluray's parsers
//! (src/libbluray/bdnav/{clpi,mpls,index}_parse.c, hdmv/mobj_parse.c).
//!
//! Times in clip info and playlists are 45 kHz (PTS / 2).

use crate::bits::BitWriter;
use crate::ts::EntryPoint;

const VERSION: &[u8; 4] = b"0200";

/// One elementary stream of a clip, as described in CLPI and MPLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coding {
    /// `format` 6 = 1080p, `rate` 2 = 24 Hz / 1 = 23.976, `aspect` 3 = 16:9.
    H264 { format: u8, rate: u8, aspect: u8 },
    /// `format` 3 = stereo, `rate` 1 = 48 kHz.
    Lpcm { format: u8, rate: u8, lang: [u8; 3] },
    /// Dolby Digital, passed through: `format` 3 = stereo, 6 = multichannel.
    Ac3 { format: u8, rate: u8, lang: [u8; 3] },
    Pg { lang: [u8; 3] },
    Ig { lang: [u8; 3] },
}

impl Coding {
    pub fn coding_type(&self) -> u8 {
        match self {
            Coding::H264 { .. } => 0x1B,
            Coding::Lpcm { .. } => 0x80,
            Coding::Ac3 { .. } => 0x81,
            Coding::Pg { .. } => 0x90,
            Coding::Ig { .. } => 0x91,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    pub pid: u16,
    pub coding: Coding,
}

pub fn lang(code: &str) -> [u8; 3] {
    let b = code.as_bytes();
    if b.len() == 3 { [b[0], b[1], b[2]] } else { *b"und" }
}

fn header(w: &mut BitWriter, tag: &[u8; 4]) {
    w.bytes(tag);
    w.bytes(VERSION);
}

/// Pads with zeros to `at` bytes.
fn pad_to(w: &mut BitWriter, at: usize) {
    while w.len() < at {
        w.u8(0);
    }
}

/// Starts a block with a u32 length; returns where to patch it.
fn begin32(w: &mut BitWriter) -> usize {
    let at = w.len();
    w.u32(0);
    at
}

fn end32(w: &mut BitWriter, at: usize) {
    let len = (w.len() - at - 4) as u32;
    w.patch_u32(at, len);
}

// ---------------------------------------------------------------------------------------
// Clip info
// ---------------------------------------------------------------------------------------

pub struct ClipInfo<'a> {
    pub streams: &'a [Stream],
    pub num_source_packets: u32,
    /// Bytes per second.
    pub ts_recording_rate: u32,
    /// 45 kHz.
    pub presentation_start: u32,
    pub presentation_end: u32,
    /// Random access points of the video stream (90 kHz PTS).
    pub entry_points: &'a [EntryPoint],
    pub video_pid: u16,
}

fn clip_stream_attr(w: &mut BitWriter, c: &Coding) {
    let len_at = w.len();
    w.u8(0);
    w.u8(c.coding_type());
    match c {
        Coding::H264 { format, rate, aspect } => {
            w.put(4, *format as u64);
            w.put(4, *rate as u64);
            w.put(4, *aspect as u64);
            w.zeros(2);
            w.put(1, 0); // oc_flag
            w.zeros(17);
        }
        Coding::Lpcm { format, rate, lang } | Coding::Ac3 { format, rate, lang } => {
            w.put(4, *format as u64);
            w.put(4, *rate as u64);
            w.bytes(lang);
        }
        Coding::Pg { lang } | Coding::Ig { lang } => {
            w.bytes(lang);
            w.u8(0);
        }
    }
    w.bytes(&[0u8; 12]); // ISRC
    // Pad the attribute block to 21 bytes after the length byte, as authored discs do.
    while w.len() - len_at - 1 < 21 {
        w.u8(0);
    }
    let len = (w.len() - len_at - 1) as u8;
    w.patch_u8(len_at, len);
}

/// (ref_ep_fine_id or I_end_position_offset, PTS bits, SPN bits) of one EP map entry.
type EpEntry = (u32, u32, u32);

/// EP map coarse/fine entries from the random access points.
fn ep_map(points: &[EntryPoint]) -> (Vec<EpEntry>, Vec<EpEntry>) {
    let mut coarse = Vec::new();
    let mut fine = Vec::new();
    let mut last: Option<(u64, u32)> = None;
    for (i, p) in points.iter().enumerate() {
        let pts_coarse = (p.pts >> 19) & 0x3FFF;
        let new_coarse = match last {
            None => true,
            Some((lc, ls)) => lc != pts_coarse || (ls & !0x1FFFF) != (p.spn & !0x1FFFF),
        };
        if new_coarse {
            coarse.push((i as u32, pts_coarse as u32, p.spn));
        }
        last = Some((pts_coarse, p.spn));
        // I_end_position_offset: how far the I picture extends (coarse steps of 128 KiB).
        let bytes = p.packets as u64 * 192;
        let end = (bytes.div_ceil(131_072)).clamp(1, 7) as u32;
        fine.push((end, ((p.pts >> 9) & 0x7FF) as u32, p.spn & 0x1FFFF));
    }
    (coarse, fine)
}

pub fn clip_info(c: &ClipInfo) -> Vec<u8> {
    let mut w = BitWriter::new();
    header(&mut w, b"HDMV");
    // sequence, program, cpi, clip mark, extension start addresses: patched below.
    for _ in 0..5 {
        w.u32(0);
    }
    pad_to(&mut w, 40);

    // ClipInfo
    let at = begin32(&mut w);
    w.u16(0);
    w.u8(1); // clip_stream_type: AV stream
    w.u8(1); // application_type: main TS for a movie
    w.zeros(31);
    w.put(1, 0); // is_atc_delta
    w.u32(c.ts_recording_rate);
    w.u32(c.num_source_packets);
    w.bytes(&[0u8; 128]);
    w.u16(30); // TS_type_info_block length
    w.u8(0x80);
    w.bytes(b"HDMV");
    w.bytes(&[0u8; 25]);
    end32(&mut w, at);

    let seq = w.len();
    let at = begin32(&mut w);
    w.u8(0);
    w.u8(1); // one ATC sequence
    w.u32(0); // SPN_ATC_start
    w.u8(1); // one STC sequence
    w.u8(0); // offset_stc_id
    w.u16(crate::ts::PCR_PID);
    w.u32(0); // SPN_STC_start
    w.u32(c.presentation_start);
    w.u32(c.presentation_end);
    end32(&mut w, at);

    let prog = w.len();
    let at = begin32(&mut w);
    w.u8(0);
    w.u8(1); // one program
    w.u32(0); // SPN_program_sequence_start
    w.u16(crate::ts::PMT_PID);
    w.u8(c.streams.len() as u8);
    w.u8(0); // num_groups
    for s in c.streams {
        w.u16(s.pid);
        clip_stream_attr(&mut w, &s.coding);
    }
    end32(&mut w, at);

    let cpi = w.len();
    let at = begin32(&mut w);
    w.zeros(12);
    w.put(4, 1); // CPI type: EP map
    let ep_map_pos = w.len();
    w.u8(0);
    w.u8(1); // one stream
    let (coarse, fine) = ep_map(c.entry_points);
    w.u16(c.video_pid);
    w.zeros(10);
    w.put(4, 1); // ep_stream_type: video
    w.u16(coarse.len() as u16);
    w.put(18, fine.len() as u64);
    let start_field = w.len();
    w.u32(0); // ep_map_stream_start_addr, patched below
    let stream_start = w.len();
    w.patch_u32(start_field, (stream_start - ep_map_pos) as u32);
    w.u32((4 + coarse.len() * 8) as u32); // fine table start, relative to the stream block
    for (ref_fine, pts, spn) in &coarse {
        w.put(18, *ref_fine as u64);
        w.put(14, *pts as u64);
        w.u32(*spn);
    }
    for (end, pts, spn) in &fine {
        w.put(1, 0);
        w.put(3, *end as u64);
        w.put(11, *pts as u64);
        w.put(17, *spn as u64);
    }
    end32(&mut w, at);

    let mark = w.len();
    w.u32(0); // empty ClipMark

    let mut out = w.into_bytes();
    for (i, v) in [seq, prog, cpi, mark].iter().enumerate() {
        out[8 + i * 4..12 + i * 4].copy_from_slice(&(*v as u32).to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------------------------------
// Playlists
// ---------------------------------------------------------------------------------------

pub struct PlayItem<'a> {
    /// Five-digit clip name, e.g. "00001".
    pub clip: &'a str,
    /// 45 kHz.
    pub in_time: u32,
    pub out_time: u32,
    pub streams: &'a [Stream],
    /// Hold the last frame forever (menus).
    pub still: bool,
}

fn stream_entry(w: &mut BitWriter, pid: u16) {
    w.u8(9);
    w.u8(1); // stream in the play item's clip
    w.u16(pid);
    w.bytes(&[0u8; 6]);
}

fn playlist_stream_attr(w: &mut BitWriter, c: &Coding) {
    w.u8(5);
    w.u8(c.coding_type());
    match c {
        Coding::H264 { format, rate, .. } => {
            w.put(4, *format as u64);
            w.put(4, *rate as u64);
            w.bytes(&[0, 0, 0]);
        }
        Coding::Lpcm { format, rate, lang } | Coding::Ac3 { format, rate, lang } => {
            w.put(4, *format as u64);
            w.put(4, *rate as u64);
            w.bytes(lang);
        }
        Coding::Pg { lang } | Coding::Ig { lang } => {
            w.bytes(lang);
            w.u8(0);
        }
    }
}

fn stn(w: &mut BitWriter, streams: &[Stream]) {
    let by = |f: fn(&Coding) -> bool| streams.iter().filter(|s| f(&s.coding)).collect::<Vec<_>>();
    let video = by(|c| matches!(c, Coding::H264 { .. }));
    let audio = by(|c| matches!(c, Coding::Lpcm { .. } | Coding::Ac3 { .. }));
    let pg = by(|c| matches!(c, Coding::Pg { .. }));
    let ig = by(|c| matches!(c, Coding::Ig { .. }));
    let at = w.len();
    w.u16(0);
    w.u16(0);
    for n in [video.len(), audio.len(), pg.len(), ig.len(), 0, 0, 0, 0] {
        w.u8(n as u8);
    }
    w.bytes(&[0u8; 4]);
    for s in video.iter().chain(&audio).chain(&pg).chain(&ig) {
        stream_entry(w, s.pid);
        playlist_stream_attr(w, &s.coding);
    }
    let len = (w.len() - at - 2) as u16;
    w.patch_u16(at, len);
}

fn uo_mask(w: &mut BitWriter) {
    w.bytes(&[0u8; 8]);
}

/// A chapter (entry mark) at `time` (45 kHz) in play item `item`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub item: u16,
    pub time: u32,
}

pub fn playlist(items: &[PlayItem], marks: &[Mark]) -> Vec<u8> {
    let mut w = BitWriter::new();
    header(&mut w, b"MPLS");
    w.u32(0); // playlist start
    w.u32(0); // mark start
    w.u32(0); // extension start
    w.bytes(&[0u8; 20]);
    // AppInfoPlayList
    let at = begin32(&mut w);
    w.u8(0);
    w.u8(1); // sequential playback
    w.u16(0);
    uo_mask(&mut w);
    w.put(1, 0); // random_access_flag
    w.put(1, 1); // audio_mix_flag
    w.put(1, 0); // lossless_bypass_flag
    w.put(1, 0);
    w.put(1, 0);
    w.zeros(11);
    end32(&mut w, at);

    let list_pos = w.len();
    let at = begin32(&mut w);
    w.u16(0);
    w.u16(items.len() as u16);
    w.u16(0); // sub paths
    for it in items {
        let len_at = w.len();
        w.u16(0);
        w.bytes(it.clip.as_bytes());
        w.bytes(b"M2TS");
        w.zeros(11);
        w.put(1, 0); // is_multi_angle
        w.put(4, 1); // connection_condition
        w.u8(0); // stc_id
        w.u32(it.in_time);
        w.u32(it.out_time);
        uo_mask(&mut w);
        w.put(1, 0); // random_access_flag
        w.zeros(7);
        w.u8(if it.still { 2 } else { 0 }); // still mode: 2 = infinite
        w.u16(0);
        stn(&mut w, it.streams);
        let len = (w.len() - len_at - 2) as u16;
        w.patch_u16(len_at, len);
    }
    end32(&mut w, at);

    let mark_pos = w.len();
    let at = begin32(&mut w);
    w.u16(marks.len() as u16);
    for m in marks {
        w.u8(0);
        w.u8(1); // entry mark (chapter)
        w.u16(m.item);
        w.u32(m.time);
        w.u16(0xFFFF);
        w.u32(0);
    }
    end32(&mut w, at);

    let mut out = w.into_bytes();
    out[8..12].copy_from_slice(&(list_pos as u32).to_be_bytes());
    out[12..16].copy_from_slice(&(mark_pos as u32).to_be_bytes());
    out
}

// ---------------------------------------------------------------------------------------
// Movie objects and index
// ---------------------------------------------------------------------------------------

/// HDMV navigation commands (12 bytes each), encoded as libbluray's mobj_parse_cmd reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    PlayPlaylist(u32),
    JumpTitle(u32),
    JumpObject(u32),
}

impl Command {
    pub fn encode(&self) -> [u8; 12] {
        // op_cnt 1, group 0 (branch), sub-group: 1 = jump, 2 = play; immediate operand.
        let (sub_grp, branch_opt, dst) = match *self {
            Command::JumpObject(o) => (1u8, 0u8, o),
            Command::JumpTitle(t) => (1, 1, t),
            Command::PlayPlaylist(p) => (2, 0, p),
        };
        let mut b = [0u8; 12];
        b[0] = (1 << 5) | sub_grp;
        b[1] = 0x80 | branch_opt;
        b[4..8].copy_from_slice(&dst.to_be_bytes());
        b
    }
}

pub struct MovieObject {
    pub resume_intention: bool,
    pub menu_call_mask: bool,
    pub title_search_mask: bool,
    pub commands: Vec<Command>,
}

pub fn movie_objects(objects: &[MovieObject]) -> Vec<u8> {
    let mut w = BitWriter::new();
    header(&mut w, b"MOBJ");
    w.u32(0); // extension start
    pad_to(&mut w, 40);
    let at = begin32(&mut w);
    w.u32(0);
    w.u16(objects.len() as u16);
    for o in objects {
        w.put(1, o.resume_intention as u64);
        w.put(1, o.menu_call_mask as u64);
        w.put(1, o.title_search_mask as u64);
        w.zeros(13);
        w.u16(o.commands.len() as u16);
        for c in &o.commands {
            w.bytes(&c.encode());
        }
    }
    end32(&mut w, at);
    w.into_bytes()
}

/// An entry of the index: an HDMV movie object, played as a movie or as an interactive menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    pub object: u16,
    pub interactive: bool,
}

fn index_object(w: &mut BitWriter, e: &IndexEntry) {
    w.put(2, e.interactive as u64);
    w.zeros(14);
    w.u16(e.object);
    w.u32(0);
}

pub fn index(first_play: IndexEntry, top_menu: IndexEntry, titles: &[IndexEntry]) -> Vec<u8> {
    let mut w = BitWriter::new();
    header(&mut w, b"INDX");
    w.u32(0); // indexes start, patched
    w.u32(0); // extension start
    pad_to(&mut w, 40);
    // AppInfoBDMV
    w.u32(34);
    w.zeros(16);
    w.bytes(&[0u8; 32]);
    let indexes = w.len();
    let at = begin32(&mut w);
    for e in [first_play, top_menu] {
        w.put(2, 1); // HDMV object
        w.zeros(30);
        index_object(&mut w, &e);
    }
    w.u16(titles.len() as u16);
    for t in titles {
        w.put(2, 1);
        w.put(2, 0); // access permitted
        w.zeros(28);
        index_object(&mut w, t);
    }
    end32(&mut w, at);
    let mut out = w.into_bytes();
    out[8..12].copy_from_slice(&(indexes as u32).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::BitReader;

    fn streams() -> Vec<Stream> {
        vec![
            Stream { pid: 0x1011, coding: Coding::H264 { format: 6, rate: 2, aspect: 3 } },
            Stream { pid: 0x1100, coding: Coding::Lpcm { format: 3, rate: 1, lang: *b"kor" } },
            Stream { pid: 0x1200, coding: Coding::Pg { lang: *b"eng" } },
        ]
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    #[test]
    fn commands_match_known_encodings() {
        assert_eq!(Command::PlayPlaylist(1).encode(), [0x22, 0x80, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(Command::JumpTitle(2).encode()[..8], [0x21, 0x81, 0, 0, 0, 0, 0, 2]);
        assert_eq!(Command::JumpObject(0).encode()[..2], [0x21, 0x80]);
    }

    #[test]
    fn playlist_reads_back_like_libbluray() {
        let s = streams();
        let b = playlist(&[PlayItem { clip: "00001", in_time: 45_000, out_time: 45_000 + 45_000 * 60, streams: &s, still: false }], &[Mark { item: 0, time: 45_000 }]);
        assert_eq!(&b[..8], b"MPLS0200");
        let list = u32_at(&b, 8) as usize;
        let mark = u32_at(&b, 12) as usize;
        let mut r = BitReader::new(&b);
        r.seek_byte(list);
        let len = r.get(32).unwrap() as usize;
        assert_eq!(list + 4 + len, mark, "playlist block ends where the marks begin");
        r.skip(16);
        assert_eq!((r.get(16), r.get(16)), (Some(1), Some(0)));
        let _item_len = r.get(16).unwrap();
        let mut clip = [0u8; 9];
        for c in &mut clip {
            *c = r.get(8).unwrap() as u8;
        }
        assert_eq!(&clip, b"00001M2TS");
        r.skip(12);
        assert_eq!(r.get(4), Some(1), "connection condition");
        r.skip(8);
        assert_eq!((r.get(32), r.get(32)), (Some(45_000), Some(45_000 + 2_700_000)));
        r.skip(64 + 8 + 8 + 16);
        let _stn_len = r.get(16).unwrap();
        r.skip(16);
        let counts: Vec<u64> = (0..8).map(|_| r.get(8).unwrap()).collect();
        assert_eq!(counts, [1, 1, 1, 0, 0, 0, 0, 0]);
        // Marks
        r.seek_byte(mark);
        r.skip(32);
        assert_eq!(r.get(16), Some(1));
        r.skip(8);
        assert_eq!((r.get(8), r.get(16), r.get(32)), (Some(1), Some(0), Some(45_000)));
    }

    #[test]
    fn clip_info_ep_map_reads_back() {
        let s = streams();
        let points: Vec<EntryPoint> = (0..300u64)
            .map(|i| EntryPoint { pts: 90_000 + i * 450_000, spn: (i * 9_000) as u32, packets: 300 })
            .collect();
        let b = clip_info(&ClipInfo {
            streams: &s,
            num_source_packets: 3_000_000,
            ts_recording_rate: 6_000_000,
            presentation_start: 45_000,
            presentation_end: 45_000 * 1500,
            entry_points: &points,
            video_pid: 0x1011,
        });
        assert_eq!(&b[..8], b"HDMV0200");
        assert_eq!(u32_at(&b, 40 + 4 + 8 + 4), 3_000_000, "num_source_packets");
        let cpi = u32_at(&b, 16) as usize;
        let mut r = BitReader::new(&b);
        r.seek_byte(cpi + 4);
        r.skip(12);
        assert_eq!(r.get(4), Some(1));
        let ep_map_pos = r.bit_pos() / 8;
        r.skip(8);
        assert_eq!(r.get(8), Some(1));
        assert_eq!(r.get(16), Some(0x1011));
        r.skip(10);
        assert_eq!(r.get(4), Some(1));
        let num_coarse = r.get(16).unwrap() as usize;
        let num_fine = r.get(18).unwrap() as usize;
        let start = ep_map_pos + r.get(32).unwrap() as usize;
        assert_eq!(num_fine, 300);
        r.seek_byte(start);
        let fine_start = start + r.get(32).unwrap() as usize;
        let coarse: Vec<(u64, u64, u64)> = (0..num_coarse).map(|_| (r.get(18).unwrap(), r.get(14).unwrap(), r.get(32).unwrap())).collect();
        r.seek_byte(fine_start);
        let fine: Vec<(u64, u64)> = (0..num_fine).map(|_| {
            r.skip(4);
            (r.get(11).unwrap(), r.get(17).unwrap())
        }).collect();
        // Recombine every entry point the way libbluray does and compare.
        for (i, p) in points.iter().enumerate() {
            let c = coarse.iter().rev().find(|c| c.0 as usize <= i).unwrap();
            let pts45 = ((c.1 & !1) << 18) + (fine[i].0 << 8);
            assert!(pts45.abs_diff(p.pts / 2) < 512, "entry {i}: {pts45} vs {}", p.pts / 2);
            let spn = (c.2 & !0x1FFFF) | fine[i].1;
            assert_eq!(spn, p.spn as u64, "entry {i}");
        }
    }

    #[test]
    fn index_and_movie_objects_layout() {
        let idx = index(IndexEntry { object: 0, interactive: false }, IndexEntry { object: 0, interactive: false }, &[IndexEntry { object: 0, interactive: false }, IndexEntry { object: 1, interactive: false }]);
        assert_eq!(&idx[..8], b"INDX0200");
        assert_eq!(u32_at(&idx, 40), 34);
        let indexes = u32_at(&idx, 8) as usize;
        assert_eq!(indexes, 78);
        assert_eq!(u32_at(&idx, indexes) as usize, idx.len() - indexes - 4);
        assert_eq!(u16::from_be_bytes([idx[indexes + 28], idx[indexes + 29]]), 2, "two titles");

        let m = movie_objects(&[MovieObject { resume_intention: true, menu_call_mask: false, title_search_mask: false, commands: vec![Command::PlayPlaylist(1), Command::JumpTitle(2)] }]);
        assert_eq!(&m[..8], b"MOBJ0200");
        assert_eq!(u16::from_be_bytes([m[48], m[49]]), 1, "one object");
        assert_eq!(m[50] >> 7, 1, "resume intention");
        assert_eq!(u16::from_be_bytes([m[52], m[53]]), 2, "two commands");
        assert_eq!(&m[54..56], &[0x22, 0x80]);
    }
}
