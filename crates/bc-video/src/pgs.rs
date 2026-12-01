//! PGS (Presentation Graphic Stream) subtitle encoding, the bitmap subtitle format of
//! Blu-ray. Segment layouts follow libbluray's decoders/pg_decode.c.
//!
//! Every subtitle is its own epoch: PCS (epoch start) + WDS + PDS + ODS + END at its start,
//! and PCS (no objects) + WDS + END to clear it. Each segment is carried in its own PES.

use crate::render::{Bitmap, CANVAS_H, CANVAS_W};

pub const PDS: u8 = 0x14;
pub const ODS: u8 = 0x15;
pub const PCS: u8 = 0x16;
pub const WDS: u8 = 0x17;
pub const ICS: u8 = 0x18;
pub const END: u8 = 0x80;

/// Largest segment payload: the length field is 16 bits.
const MAX_SEGMENT: usize = 0xFFFF;

pub fn segment(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut s = Vec::with_capacity(body.len() + 3);
    s.push(kind);
    s.extend((body.len() as u16).to_be_bytes());
    s.extend_from_slice(body);
    s
}

/// Run-length encodes palette indices line by line (codes as read by libbluray's _decode_rle).
pub fn rle(pixels: &[u8], width: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() / 4);
    for line in pixels.chunks(width) {
        let mut i = 0;
        while i < line.len() {
            let c = line[i];
            let mut n = 1;
            while i + n < line.len() && line[i + n] == c && n < 16383 {
                n += 1;
            }
            match (c, n) {
                (0, _) if n < 64 => out.extend([0x00, n as u8]),
                (0, _) => out.extend([0x00, 0x40 | (n >> 8) as u8, n as u8]),
                (_, 1) => out.push(c),
                (_, 2) => out.extend([c, c]),
                (_, _) if n < 64 => out.extend([0x00, 0x80 | n as u8, c]),
                _ => out.extend([0x00, 0xC0 | (n >> 8) as u8, n as u8, c]),
            }
            i += n;
        }
        out.extend([0x00, 0x00]); // end of line
    }
    out
}

/// Frame-rate code of the video descriptor (same table as the stream attributes).
fn rate_code(rate: u8) -> u8 {
    rate << 4
}

fn pcs(number: u16, epoch_start: bool, rate: u8, object: Option<(u16, u16)>) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend((CANVAS_W as u16).to_be_bytes());
    b.extend((CANVAS_H as u16).to_be_bytes());
    b.push(rate_code(rate));
    b.extend(number.to_be_bytes());
    b.push(if epoch_start { 0x80 } else { 0x00 });
    b.push(0x00); // palette_update_flag
    b.push(0x00); // palette id
    match object {
        Some((x, y)) => {
            b.push(1);
            b.extend(0u16.to_be_bytes()); // object id
            b.push(0); // window id
            b.push(0x00); // not cropped, not forced
            b.extend(x.to_be_bytes());
            b.extend(y.to_be_bytes());
        }
        None => b.push(0),
    }
    segment(PCS, &b)
}

fn wds(x: u16, y: u16, w: u16, h: u16) -> Vec<u8> {
    let mut b = vec![1, 0];
    for v in [x, y, w, h] {
        b.extend(v.to_be_bytes());
    }
    segment(WDS, &b)
}

pub fn pds(palette: &[[u8; 4]]) -> Vec<u8> {
    let mut b = vec![0, 0]; // palette id, version
    for (i, [y, cr, cb, a]) in palette.iter().enumerate() {
        b.extend([i as u8, *y, *cr, *cb, *a]);
    }
    segment(PDS, &b)
}

/// One object, split over as many ODS segments as its size needs.
fn ods(bmp: &Bitmap) -> Vec<Vec<u8>> {
    ods_with_id(0, bmp.width, bmp.height, &bmp.pixels)
}

/// Object `id` of `width`×`height` palette indices, as one or more ODS segments.
pub fn ods_with_id(id: u16, width: u16, height: u16, pixels: &[u8]) -> Vec<Vec<u8>> {
    let data = rle(pixels, width as usize);
    let mut full = Vec::with_capacity(data.len() + 4);
    full.extend(width.to_be_bytes());
    full.extend(height.to_be_bytes());
    full.extend(&data);
    let total = full.len() as u32;
    // First fragment: id(2) version(1) flags(1) length(3) + data; later: id version flags + data.
    let first_room = MAX_SEGMENT - 7;
    let next_room = MAX_SEGMENT - 4;
    let mut parts = Vec::new();
    let mut at = 0;
    while at < full.len() || parts.is_empty() {
        let first = at == 0;
        let room = if first { first_room } else { next_room };
        let end = (at + room).min(full.len());
        let last = end == full.len();
        let mut b = id.to_be_bytes().to_vec();
        b.extend([0, (if first { 0x80 } else { 0 }) | (if last { 0x40 } else { 0 })]);
        if first {
            b.extend(&total.to_be_bytes()[1..]);
        }
        b.extend(&full[at..end]);
        parts.push(segment(ODS, &b));
        at = end;
    }
    parts
}

/// Segments that show `bmp` (composition `number`).
pub fn show(bmp: &Bitmap, number: u16, rate: u8) -> Vec<Vec<u8>> {
    let mut v = vec![pcs(number, true, rate, Some((bmp.x, bmp.y))), wds(bmp.x, bmp.y, bmp.width, bmp.height), pds(&bmp.palette)];
    v.extend(ods(bmp));
    v.push(segment(END, &[]));
    v
}

/// Segments that clear the subtitle shown in the window of `bmp`.
pub fn clear(bmp: &Bitmap, number: u16, rate: u8) -> Vec<Vec<u8>> {
    vec![pcs(number, false, rate, None), wds(bmp.x, bmp.y, bmp.width, bmp.height), segment(END, &[])]
}

/// One timed subtitle of a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cue {
    pub start_ns: i64,
    pub end_ns: i64,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes RLE exactly as libbluray's _decode_rle does.
    fn decode(data: &[u8], width: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut line = Vec::new();
        let mut i = 0;
        while i < data.len() {
            let c = data[i];
            i += 1;
            if c != 0 {
                line.push(c);
                continue;
            }
            let f = data[i];
            i += 1;
            let (len, color) = match f >> 6 {
                0 => ((f & 0x3F) as usize, 0),
                1 => {
                    let l = (((f & 0x3F) as usize) << 8) | data[i] as usize;
                    i += 1;
                    (l, 0)
                }
                2 => {
                    let c = data[i];
                    i += 1;
                    ((f & 0x3F) as usize, c)
                }
                _ => {
                    let l = (((f & 0x3F) as usize) << 8) | data[i] as usize;
                    let c = data[i + 1];
                    i += 2;
                    (l, c)
                }
            };
            if len == 0 && color == 0 {
                assert_eq!(line.len(), width, "line width");
                out.append(&mut line);
            } else {
                line.extend(std::iter::repeat_n(color, len));
            }
        }
        out
    }

    #[test]
    fn rle_round_trip() {
        let w = 300;
        let mut px = vec![0u8; w * 3];
        px[10] = 5;
        px[11] = 5;
        for p in px.iter_mut().take(200).skip(20) {
            *p = 9;
        }
        for p in px.iter_mut().skip(w).take(100) {
            *p = 200;
        }
        px[w * 2 + 299] = 1;
        assert_eq!(decode(&rle(&px, w), w), px);
    }

    #[test]
    fn big_objects_split_into_ods_fragments() {
        // Noise does not compress: ~200 KB of RLE needs several segments.
        let (w, h) = (1000u16, 200u16);
        let pixels: Vec<u8> = (0..w as u32 * h as u32).map(|i| (i * 7919 % 250 + 1) as u8).collect();
        let bmp = Bitmap { x: 0, y: 0, width: w, height: h, pixels, palette: vec![[16, 128, 128, 0]; 251] };
        let parts = ods(&bmp);
        assert!(parts.len() > 2);
        assert_eq!(parts[0][6], 0x80, "first fragment");
        assert_eq!(parts.last().unwrap()[6], 0x40, "last fragment");
        assert!(parts.iter().all(|p| p.len() <= MAX_SEGMENT + 3));
    }

    #[test]
    fn display_set_layout() {
        let bmp = Bitmap { x: 100, y: 900, width: 8, height: 8, pixels: vec![0; 64], palette: vec![[16, 128, 128, 0]] };
        let s = show(&bmp, 7, 2);
        let kinds: Vec<u8> = s.iter().map(|x| x[0]).collect();
        assert_eq!(kinds, [PCS, WDS, PDS, ODS, END]);
        let p = &s[0];
        assert_eq!(&p[3..7], &[0x07, 0x80, 0x04, 0x38], "1920x1080");
        assert_eq!(p[7], 0x20, "24 Hz");
        assert_eq!((u16::from_be_bytes([p[8], p[9]]), p[10]), (7, 0x80), "number, epoch start");
        let c = clear(&bmp, 8, 2);
        assert_eq!(c[0][13], 0, "no objects");
    }
}
