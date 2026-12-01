//! The episode menu: a still background clip with an Interactive Graphics stream on top.
//!
//! The title and one button per episode are drawn with the subtitle renderer's fonts and
//! quantised to a shared palette. Buttons are laid out in a grid with remote-control
//! navigation; each one jumps to its episode's title.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::bdmv::{self, Coding, Command, Stream};
use crate::ig::{self, Button, NONE};
use crate::pgs::{self, END};
use crate::render::{CANVAS_H, CANVAS_W, Fonts};
use crate::still;
use crate::ts::{self, EsInfo, M2tsWriter, stream_type};

/// Background colour of the still (BT.709 limited range): a dark navy.
const BG: (u8, u8, u8) = (30, 140, 118);
/// Largest button height and label size; smaller when many episodes must fit.
const BUTTON_H: u32 = 78;
const LABEL_PX: f32 = 40.0;
const TITLE_H: u32 = 170;
/// Space between the title and the buttons.
const TITLE_GAP: u32 = 30;
/// TV-safe area (about 5% in from every edge): televisions may crop what lies outside.
const SAFE_X: u32 = 96;
const SAFE_Y: u32 = 54;
const COL_GAP: u32 = 32;
const ACCENT: (u8, u8, u8) = (255, 106, 26);
/// 90 kHz: where the menu clip's timeline starts.
const START_PTS: u64 = 90_000;
/// The still clip is one second long; the play item holds its last frame.
const FRAMES: u32 = 24;

#[derive(Clone, Copy)]
enum State {
    Normal,
    Selected,
    Activated,
}

fn rgba(c: (u8, u8, u8), a: u8) -> Color {
    Color::from_rgba8(c.0, c.1, c.2, a)
}

fn rounded_rect(w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    let k = 0.5523 * r;
    pb.move_to(r, 0.0);
    pb.line_to(w - r, 0.0);
    pb.cubic_to(w - r + k, 0.0, w, r - k, w, r);
    pb.line_to(w, h - r);
    pb.cubic_to(w, h - r + k, w - r + k, h, w - r, h);
    pb.line_to(r, h);
    pb.cubic_to(r - k, h, 0.0, h - r + k, 0.0, h - r);
    pb.line_to(0.0, r);
    pb.cubic_to(0.0, r - k, r - k, 0.0, r, 0.0);
    pb.close();
    pb.finish()
}

fn button_image(fonts: &Fonts, label: &str, lay: &Layout, state: State) -> Pixmap {
    let (w, h) = (lay.bw, lay.bh);
    let mut pix = Pixmap::new(w, h).expect("button size");
    let shape = rounded_rect(w as f32 - 2.0, h as f32 - 2.0, (h as f32 * 0.18).min(14.0)).expect("rect");
    let t = Transform::from_translate(1.0, 1.0);
    let mut paint = Paint { anti_alias: true, ..Default::default() };
    let (fill, text) = match state {
        State::Normal => (rgba((255, 255, 255), 28), rgba((255, 255, 255), 255)),
        State::Selected => (rgba(ACCENT, 255), rgba((255, 255, 255), 255)),
        State::Activated => (rgba((255, 255, 255), 255), rgba((20, 20, 20), 255)),
    };
    paint.set_color(fill);
    pix.fill_path(&shape, &paint, FillRule::Winding, t, None);
    if matches!(state, State::Normal) {
        paint.set_color(rgba((255, 255, 255), 90));
        pix.stroke_path(&shape, &paint, &Stroke { width: 2.0, ..Default::default() }, t, None);
    }
    if let Some(p) = fonts.text_path(label, lay.font, w as f32 / 2.0, h as f32 / 2.0 + lay.font * 0.35) {
        paint.set_color(text);
        pix.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    pix
}

fn title_image(fonts: &Fonts, title: &str, subtitle: &str) -> Pixmap {
    let px = 76.0;
    let px = if fonts.text_width(title, px) > 1700.0 { px * 1700.0 / fonts.text_width(title, px) } else { px };
    let w = 1760u32;
    let mut pix = Pixmap::new(w, 170).expect("title size");
    let mut paint = Paint { anti_alias: true, ..Default::default() };
    if let Some(p) = fonts.text_path(title, px, w as f32 / 2.0, 86.0) {
        paint.set_color(rgba((255, 255, 255), 255));
        pix.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(p) = fonts.text_path(subtitle, 34.0, w as f32 / 2.0, 146.0) {
        paint.set_color(rgba((190, 200, 215), 255));
        pix.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    if let Some(r) = Rect::from_xywh(w as f32 / 2.0 - 60.0, 104.0, 120.0, 4.0) {
        paint.set_color(rgba(ACCENT, 255));
        pix.fill_rect(r, &paint, Transform::identity(), None);
    }
    pix
}

/// Where the buttons go: a grid, filled column by column, that fits the TV-safe area.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Layout {
    cols: u32,
    rows: u32,
    bw: u32,
    bh: u32,
    gap: u32,
    font: f32,
    left: u32,
    /// Top of the title; the buttons start `TITLE_H + TITLE_GAP` below it.
    top: u32,
}

impl Layout {
    /// The grid for `n` buttons whose widest label is `widest`: the one with the largest
    /// label size, and of those the fewest columns.
    fn new(fonts: &Fonts, n: usize, widest: &str) -> Layout {
        let n = n.max(1) as u32;
        let safe_w = CANVAS_W - 2 * SAFE_X;
        let grid_space = CANVAS_H - 2 * SAFE_Y - TITLE_H - TITLE_GAP;
        let mut best: Option<Layout> = None;
        for cols in 1..=n.min(10) {
            let rows = n.div_ceil(cols);
            if cols > 1 && (cols - 1) * rows >= n {
                continue; // a column would be empty
            }
            let bw = ((safe_w - (cols - 1) * COL_GAP) / cols).min(760);
            // Gaps between rows are 23% of a button's height.
            let bh = ((grid_space as f32 / (rows as f32 + (rows - 1) as f32 * 0.23)) as u32).min(BUTTON_H);
            let mut font = LABEL_PX.min(bh as f32 * 0.5);
            let room = bw as f32 - 2.0 * (bh as f32 * 0.3).max(12.0);
            let w = fonts.text_width(widest, font);
            if w > room {
                font *= room / w;
            }
            let font = font.floor();
            if best.is_none_or(|b| font > b.font) {
                let gap = if rows > 1 { ((grid_space - rows * bh) / (rows - 1)).min(bh * 23 / 100) } else { 0 };
                let grid_w = cols * bw + (cols - 1) * COL_GAP;
                let grid_h = rows * bh + (rows - 1) * gap;
                let top = SAFE_Y + (grid_space - grid_h) / 2;
                best = Some(Layout { cols, rows, bw, bh, gap, font, left: (CANVAS_W - grid_w) / 2, top });
            }
        }
        best.expect("at least one column")
    }

    /// Top-left corner of button `i`, and its column and row.
    fn place(&self, i: usize) -> (u32, u32, usize, usize) {
        let (col, row) = (i / self.rows as usize, i % self.rows as usize);
        let x = self.left + col as u32 * (self.bw + COL_GAP);
        let y = self.top + TITLE_H + TITLE_GAP + row as u32 * (self.bh + self.gap);
        (x, y, col, row)
    }
}

fn widest<'a>(fonts: &Fonts, labels: &'a [String]) -> &'a str {
    labels.iter().max_by(|a, b| fonts.text_width(a, LABEL_PX).total_cmp(&fonts.text_width(b, LABEL_PX))).map(|s| s.as_str()).unwrap_or("")
}

/// Shared palette across images: (Y, Cr, Cb, alpha) entries; index 0 is transparent.
struct Quantizer {
    map: HashMap<[u8; 4], u8>,
    palette: Vec<[u8; 4]>,
}

fn ycbcr(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let cb = (b - y) / 1.8556;
    let cr = (r - y) / 1.5748;
    ((16.0 + 219.0 * y).round() as u8, (128.0 + 224.0 * cb).round() as u8, (128.0 + 224.0 * cr).round() as u8)
}

impl Quantizer {
    /// Builds a palette from the colours of all images, each reduced to 4 bits per channel.
    fn new(images: &[&Pixmap]) -> Quantizer {
        let mut counts: HashMap<[u8; 4], u64> = HashMap::new();
        for img in images {
            for p in img.pixels() {
                if p.alpha() < 16 {
                    continue;
                }
                *counts.entry(Self::key(p)).or_default() += 1;
            }
        }
        let mut colours: Vec<([u8; 4], u64)> = counts.into_iter().collect();
        colours.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        colours.truncate(255);
        let mut palette = vec![[16, 128, 128, 0]];
        let mut map = HashMap::new();
        for (i, (k, _)) in colours.iter().enumerate() {
            let (y, cb, cr) = ycbcr(k[0], k[1], k[2]);
            palette.push([y, cr, cb, k[3]]);
            map.insert(*k, (i + 1) as u8);
        }
        Quantizer { map, palette }
    }

    fn key(p: &tiny_skia::PremultipliedColorU8) -> [u8; 4] {
        let c = p.demultiply();
        let q = |v: u8| (v & 0xF0) | (v >> 4);
        [q(c.red()), q(c.green()), q(c.blue()), q(c.alpha())]
    }

    fn index(&self, img: &Pixmap) -> Vec<u8> {
        img.pixels()
            .iter()
            .map(|p| {
                if p.alpha() < 16 {
                    return 0;
                }
                let k = Self::key(p);
                if let Some(&i) = self.map.get(&k) {
                    return i;
                }
                // Rare colours beyond 255: the nearest palette entry.
                self.map
                    .iter()
                    .min_by_key(|(c, _)| c.iter().zip(&k).map(|(a, b)| (*a as i32 - *b as i32).pow(2)).sum::<i32>())
                    .map(|(_, &i)| i)
                    .unwrap_or(0)
            })
            .collect()
    }
}

/// Writes the menu clip (`stream`, `clpi`) and returns its streams and 45 kHz time range.
pub fn write_menu_clip(title: &str, episodes: &[String], stream: &Path, clpi: &Path) -> std::io::Result<(Vec<Stream>, u32, u32)> {
    let fonts = Fonts::new();
    let n = episodes.len();
    if n > 250 {
        return Err(std::io::Error::other("a menu holds at most 250 episodes"));
    }
    let lay = Layout::new(&fonts, n, widest(&fonts, episodes));
    let (cols, rows) = (lay.cols as usize, lay.rows as usize);

    let title_img = title_image(&fonts, title, "Select an episode");
    let mut images: Vec<(u16, u16, u16, Pixmap)> = Vec::new(); // object id, x, y, image
    images.push((0, ((CANVAS_W - title_img.width()) / 2) as u16, lay.top as u16, title_img));
    let mut buttons = Vec::new();
    for (i, label) in episodes.iter().enumerate() {
        let (x, y, col, row) = lay.place(i);
        let (x, y) = (x as u16, y as u16);
        let base = 1 + 3 * i as u16;
        for (k, state) in [State::Normal, State::Selected, State::Activated].into_iter().enumerate() {
            images.push((base + k as u16, x, y, button_image(&fonts, label, &lay, state)));
        }
        let id = i as u16;
        let at = |c: usize, r: usize| if c < cols && r < rows && c * rows + r < n { (c * rows + r) as u16 } else { id };
        buttons.push(Button {
            id,
            x,
            y,
            up: if row > 0 { at(col, row - 1) } else { id },
            down: at(col, row + 1),
            left: if col > 0 { at(col - 1, row) } else { id },
            right: at(col + 1, row),
            normal: base,
            selected: base + 1,
            activated: base + 2,
            numeric: (i + 1) as u16,
            commands: vec![Command::JumpTitle(i as u32 + 1)],
        });
    }
    // The title is a button nobody can move to: it only has a normal look.
    buttons.push(Button {
        id: n as u16,
        x: images[0].1,
        y: images[0].2,
        up: n as u16,
        down: n as u16,
        left: n as u16,
        right: n as u16,
        normal: 0,
        selected: NONE,
        activated: NONE,
        numeric: NONE,
        commands: Vec::new(),
    });

    let refs: Vec<&Pixmap> = images.iter().map(|(_, _, _, p)| p).collect();
    let q = Quantizer::new(&refs);
    let mut segments = vec![ig::ics(0, 2, &buttons, 0), pgs::pds(&q.palette)];
    for (id, _, _, img) in &images {
        segments.extend(pgs::ods_with_id(*id, img.width() as u16, img.height() as u16, &q.index(img)));
    }
    segments.push(pgs::segment(END, &[]));

    let streams = vec![
        Stream { pid: ts::VIDEO_PID, coding: Coding::H264 { format: 6, rate: 2, aspect: 3 } },
        Stream { pid: ts::IG_PID, coding: Coding::Ig { lang: *b"eng" } },
    ];
    let es = vec![EsInfo { pid: ts::VIDEO_PID, stream_type: stream_type::H264, lang: None }, EsInfo { pid: ts::IG_PID, stream_type: stream_type::IG, lang: None }];
    let start_ats = (START_PTS * ts::SYSTEM_PER_PTS).saturating_sub(27_000_000);
    let mut w = M2tsWriter::new(BufWriter::new(File::create(stream)?), es, start_ats, 48_000_000);
    // The menu graphics arrive first, one second ahead; then the still frames.
    for s in &segments {
        w.write_pes(ts::IG_PID, 0xBD, START_PTS, None, s, start_ats, false)?;
    }
    let frames = still::still_frames(BG.0, BG.1, BG.2, FRAMES);
    for (k, f) in frames.iter().enumerate() {
        let pts = START_PTS + k as u64 * 3750;
        w.write_pes(ts::VIDEO_PID, 0xE0, pts, None, f, (pts * ts::SYSTEM_PER_PTS).saturating_sub(13_500_000), k == 0)?;
    }
    let entry_points = std::mem::take(&mut w.entry_points);
    let packets = w.packets.next_multiple_of(32);
    w.finish()?;
    let start = (START_PTS / 2) as u32;
    let end = ((START_PTS + FRAMES as u64 * 3750) / 2) as u32;
    std::fs::write(
        clpi,
        bdmv::clip_info(&bdmv::ClipInfo {
            streams: &streams,
            num_source_packets: packets as u32,
            ts_recording_rate: 6_000_000,
            presentation_start: start,
            presentation_end: end,
            entry_points: &entry_points,
            video_pid: ts::VIDEO_PID,
        }),
    )?;
    Ok((streams, start, end))
}

/// Renders the menu as it looks with `selected` highlighted, for previews and tests.
pub fn preview(title: &str, episodes: &[String], selected: usize) -> Pixmap {
    let fonts = Fonts::new();
    let mut canvas = Pixmap::new(CANVAS_W, CANVAS_H).expect("canvas");
    canvas.fill(Color::from_rgba8(0, 18, 38, 255));
    let lay = Layout::new(&fonts, episodes.len(), widest(&fonts, episodes));
    let t = title_image(&fonts, title, "Select an episode");
    canvas.draw_pixmap(((CANVAS_W - t.width()) / 2) as i32, lay.top as i32, t.as_ref(), &Default::default(), Transform::identity(), None);
    for (i, label) in episodes.iter().enumerate() {
        let img = button_image(&fonts, label, &lay, if i == selected { State::Selected } else { State::Normal });
        let (x, y, _, _) = lay.place(i);
        canvas.draw_pixmap(x as i32, y as i32, img.as_ref(), &Default::default(), Transform::identity(), None);
    }
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_clip_is_written() {
        let d = std::env::temp_dir().join(format!("bc-video-menu-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let eps: Vec<String> = (1..=14).map(|i| format!("Episode {i}")).collect();
        let (streams, start, end) = write_menu_clip("A Bona Fide Killer", &eps, &d.join("m.m2ts"), &d.join("m.clpi")).unwrap();
        assert_eq!(streams.len(), 2);
        assert_eq!(end - start, 45_000);
        let len = std::fs::metadata(d.join("m.m2ts")).unwrap().len();
        assert_eq!(len % 6144, 0);
        assert!(len < 4_000_000, "menu clip is {len} bytes");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn every_button_fits_the_safe_area() {
        let fonts = Fonts::new();
        for n in 1..=120usize {
            let eps: Vec<String> = (1..=n).map(|i| format!("Episode {i}")).collect();
            let lay = Layout::new(&fonts, n, widest(&fonts, &eps));
            assert!(lay.cols * lay.rows >= n as u32);
            for i in 0..n {
                let (x, y, _, _) = lay.place(i);
                assert!(x >= SAFE_X && x + lay.bw <= CANVAS_W - SAFE_X, "{n} episodes: button {i} x {x}");
                assert!(y >= SAFE_Y && y + lay.bh <= CANVAS_H - SAFE_Y, "{n} episodes: button {i} y {y}");
            }
            assert!(fonts.text_width(widest(&fonts, &eps), lay.font) <= lay.bw as f32, "{n} episodes: label too wide");
            if n <= 60 {
                assert!(lay.font >= 28.0, "{n} episodes: labels {} px", lay.font);
            }
        }
        let lay = Layout::new(&fonts, 14, "Episode 14");
        assert_eq!((lay.bh, lay.font), (BUTTON_H, 39.0), "14 episodes keep full-size buttons");
    }
}
