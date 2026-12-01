//! Renders subtitle text to a palettised bitmap for PGS.
//!
//! Text is split into bidi runs (`unicode-bidi`), each run into font segments by script, and
//! each segment is shaped with `rustybuzz` (Arabic joining, Devanagari conjuncts, Thai marks).
//! Glyph outlines are drawn with `tiny-skia`: a black outline under white fill, semi-bold.
//! Fonts: Noto Sans, Noto Sans Arabic, Noto Sans Devanagari, Noto Sans Thai (SIL OFL 1.1).

use rustybuzz::{Direction, Face, UnicodeBuffer, Variation};
use tiny_skia::{FillRule, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};
use unicode_bidi::BidiInfo;

static LATIN: &[u8] = include_bytes!("../fonts/NotoSans.ttf");
static ARABIC: &[u8] = include_bytes!("../fonts/NotoSansArabic.ttf");
static DEVANAGARI: &[u8] = include_bytes!("../fonts/NotoSansDevanagari.ttf");
static THAI: &[u8] = include_bytes!("../fonts/NotoSansThai.ttf");

/// Font size in pixels on the 1920×1080 canvas.
const FONT_PX: f32 = 56.0;
const LINE_GAP: f32 = 1.28;
const OUTLINE_PX: f32 = 5.0;
const MAX_WIDTH: f32 = 1780.0;
const BOTTOM_MARGIN: u32 = 72;
pub const CANVAS_W: u32 = 1920;
pub const CANVAS_H: u32 = 1080;
/// Palette levels: fewer levels make longer runs and much smaller PGS streams. Subtitle
/// edges on a TV look the same with 4 alpha × 4 grey levels as with hundreds of colours.
const ALPHA_LEVELS: u32 = 4;
const GREY_LEVELS: u32 = 4;
/// Synthetic italic slant (tan of ~12°).
const ITALIC_SKEW: f32 = 0.21;

pub struct Fonts {
    faces: Vec<Face<'static>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontId {
    Latin = 0,
    Arabic = 1,
    Devanagari = 2,
    Thai = 3,
}

impl Fonts {
    pub fn new() -> Fonts {
        let faces = [LATIN, ARABIC, DEVANAGARI, THAI]
            .iter()
            .map(|d| {
                let mut f = Face::from_slice(d, 0).expect("embedded font");
                f.set_variations(&[Variation { tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"), value: 600.0 }]);
                f
            })
            .collect();
        Fonts { faces }
    }

    fn preferred(c: char) -> Option<FontId> {
        match c as u32 {
            0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => Some(FontId::Arabic),
            0x0900..=0x097F | 0xA8E0..=0xA8FF => Some(FontId::Devanagari),
            0x0E00..=0x0E7F => Some(FontId::Thai),
            _ if c.is_alphabetic() => Some(FontId::Latin),
            _ => None,
        }
    }

    fn has(&self, f: FontId, c: char) -> bool {
        self.faces[f as usize].glyph_index(c).is_some()
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Self::new()
    }
}

/// A rendered subtitle: palette indices (0 = transparent) and where it goes on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
    /// (Y, Cr, Cb, alpha) per palette index, BT.709 limited range.
    pub palette: Vec<[u8; 4]>,
}

/// Plain text and whether it is italic, from SRT-style markup.
pub fn parse_markup(raw: &str) -> (Vec<String>, bool) {
    let italic = raw.contains("<i>") || raw.contains("{\\i1}");
    let mut text = String::with_capacity(raw.len());
    let mut in_tag = false;
    for c in raw.replace("\\N", "\n").replace("\r\n", "\n").replace('\r', "\n").chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if in_tag => {}
            _ => text.push(c),
        }
    }
    let lines = text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    (lines, italic)
}

/// A shaped piece of a line: glyphs of one font, in visual order.
struct Piece {
    font: FontId,
    glyphs: Vec<(u16, f32, f32, f32)>, // glyph id, x advance, x offset, y offset (font units)
}

struct Outline<'a> {
    pb: &'a mut PathBuilder,
    scale: f32,
    x: f32,
    y: f32,
    skew: f32,
}

impl Outline<'_> {
    fn pt(&self, x: f32, y: f32) -> (f32, f32) {
        let py = self.y - y * self.scale;
        (self.x + x * self.scale + (self.y - py) * self.skew, py)
    }
}

impl rustybuzz::ttf_parser::OutlineBuilder for Outline<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.pt(x, y);
        self.pb.move_to(a, b);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.pt(x, y);
        self.pb.line_to(a, b);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (a, b) = self.pt(x1, y1);
        let (c, d) = self.pt(x, y);
        self.pb.quad_to(a, b, c, d);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (a, b) = self.pt(x1, y1);
        let (c, d) = self.pt(x2, y2);
        let (e, f) = self.pt(x, y);
        self.pb.cubic_to(a, b, c, d, e, f);
    }
    fn close(&mut self) {
        self.pb.close();
    }
}

impl Fonts {
    /// Splits a run into font segments; neutral characters stick to their neighbours.
    fn segments(&self, run: &str) -> Vec<(FontId, String)> {
        let chars: Vec<char> = run.chars().collect();
        let mut fonts: Vec<Option<FontId>> = chars.iter().map(|&c| Self::preferred(c)).collect();
        // Neutrals take the font of the previous strong character, or the next one.
        let mut last = None;
        for f in fonts.iter_mut() {
            match f {
                Some(x) => last = Some(*x),
                None => *f = last,
            }
        }
        let mut next = None;
        for f in fonts.iter_mut().rev() {
            match f {
                Some(x) => next = Some(*x),
                None => *f = next,
            }
        }
        let mut out: Vec<(FontId, String)> = Vec::new();
        for (c, f) in chars.into_iter().zip(fonts) {
            let mut f = f.unwrap_or(FontId::Latin);
            if !self.has(f, c) {
                f = [FontId::Latin, FontId::Arabic, FontId::Devanagari, FontId::Thai].into_iter().find(|&g| self.has(g, c)).unwrap_or(FontId::Latin);
            }
            match out.last_mut() {
                Some((lf, s)) if *lf == f => s.push(c),
                _ => out.push((f, c.to_string())),
            }
        }
        out
    }

    fn shape_line(&self, line: &str) -> Vec<Piece> {
        let info = BidiInfo::new(line, None);
        let mut pieces = Vec::new();
        for para in &info.paragraphs {
            let (levels, runs) = info.visual_runs(para, para.range.clone());
            for run in runs {
                let rtl = levels[run.start].is_rtl();
                let mut segs: Vec<Piece> = self
                    .segments(&line[run.clone()])
                    .into_iter()
                    .map(|(font, text)| {
                        let mut buf = UnicodeBuffer::new();
                        buf.push_str(&text);
                        buf.set_direction(if rtl { Direction::RightToLeft } else { Direction::LeftToRight });
                        buf.guess_segment_properties();
                        let out = rustybuzz::shape(&self.faces[font as usize], &[], buf);
                        let glyphs = out
                            .glyph_infos()
                            .iter()
                            .zip(out.glyph_positions())
                            .map(|(i, p)| (i.glyph_id as u16, p.x_advance as f32, p.x_offset as f32, p.y_offset as f32))
                            .collect();
                        Piece { font, glyphs }
                    })
                    .collect();
                if rtl {
                    segs.reverse();
                }
                pieces.extend(segs);
            }
        }
        pieces
    }

    fn scale(&self, f: FontId, px: f32) -> f32 {
        px / self.faces[f as usize].units_per_em() as f32
    }

    fn line_width(&self, pieces: &[Piece], px: f32) -> f32 {
        pieces.iter().map(|p| p.glyphs.iter().map(|g| g.1).sum::<f32>() * self.scale(p.font, px)).sum()
    }

    /// Width in pixels of one line of text at `px`.
    pub fn text_width(&self, line: &str, px: f32) -> f32 {
        self.line_width(&self.shape_line(line), px)
    }

    /// Outline of one line of text, centred on `center_x` with its baseline at `baseline`.
    pub fn text_path(&self, line: &str, px: f32, center_x: f32, baseline: f32) -> Option<tiny_skia::Path> {
        let pieces = self.shape_line(line);
        let mut x = center_x - self.line_width(&pieces, px) / 2.0;
        let mut path = PathBuilder::new();
        for p in &pieces {
            let scale = self.scale(p.font, px);
            let face = &self.faces[p.font as usize];
            for &(gid, adv, dx, dy) in &p.glyphs {
                let mut o = Outline { pb: &mut path, scale, x: x + dx * scale, y: baseline - dy * scale, skew: 0.0 };
                face.outline_glyph(rustybuzz::ttf_parser::GlyphId(gid), &mut o);
                x += adv * scale;
            }
        }
        path.finish()
    }

    /// Renders a cue. Returns `None` when there is nothing to show.
    pub fn render(&self, raw: &str) -> Option<Bitmap> {
        let (lines, italic) = parse_markup(raw);
        if lines.is_empty() {
            return None;
        }
        let shaped: Vec<Vec<Piece>> = lines.iter().map(|l| self.shape_line(l)).collect();
        let widest = shaped.iter().map(|p| self.line_width(p, FONT_PX)).fold(0.0f32, f32::max);
        let px = if widest > MAX_WIDTH { FONT_PX * MAX_WIDTH / widest } else { FONT_PX };
        let line_h = px * LINE_GAP;
        let pad = OUTLINE_PX + 4.0;
        let skew_pad = if italic { px * ITALIC_SKEW } else { 0.0 };
        let w = (shaped.iter().map(|p| self.line_width(p, px)).fold(0.0f32, f32::max) + 2.0 * pad + skew_pad).ceil() as u32;
        let h = (line_h * lines.len() as f32 + 2.0 * pad + px * 0.35).ceil() as u32;
        let mut pix = Pixmap::new(w.max(1), h.max(1))?;
        let mut path = PathBuilder::new();
        for (i, pieces) in shaped.iter().enumerate() {
            let width = self.line_width(pieces, px);
            let mut x = (w as f32 - width) / 2.0;
            let baseline = pad + px * 1.0 + i as f32 * line_h;
            for p in pieces {
                let scale = self.scale(p.font, px);
                let face = &self.faces[p.font as usize];
                for &(gid, adv, dx, dy) in &p.glyphs {
                    let mut o = Outline { pb: &mut path, scale, x: x + dx * scale, y: baseline - dy * scale, skew: if italic { ITALIC_SKEW } else { 0.0 } };
                    face.outline_glyph(rustybuzz::ttf_parser::GlyphId(gid), &mut o);
                    x += adv * scale;
                }
            }
        }
        let path = path.finish()?;
        let mut paint = Paint { anti_alias: true, ..Default::default() };
        paint.set_color_rgba8(0, 0, 0, 255);
        let stroke = Stroke { width: OUTLINE_PX * 2.0, line_join: LineJoin::Round, ..Default::default() };
        pix.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        paint.set_color_rgba8(255, 255, 255, 255);
        pix.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        Some(self.to_bitmap(&pix, w, h))
    }

    /// Crops to the drawn area, quantises to a grey/alpha palette and places it bottom centre.
    fn to_bitmap(&self, pix: &Pixmap, w: u32, h: u32) -> Bitmap {
        let px = pix.pixels();
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
        for y in 0..h {
            for x in 0..w {
                if px[(y * w + x) as usize].alpha() > 0 {
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x);
                    y1 = y1.max(y);
                }
            }
        }
        if x1 < x0 {
            (x0, y0, x1, y1) = (0, 0, 0, 0);
        }
        // PGS objects must be at least 8×8.
        let bw = (x1 - x0 + 1).max(8);
        let bh = (y1 - y0 + 1).max(8);
        // Palette: 0 = transparent, then alpha levels × grey levels.
        let mut palette = vec![[16u8, 128, 128, 0]];
        for a in 1..=ALPHA_LEVELS {
            for g in 0..GREY_LEVELS {
                let y = (16 + g * 219 / (GREY_LEVELS - 1)) as u8;
                palette.push([y, 128, 128, (a * 255 / ALPHA_LEVELS) as u8]);
            }
        }
        let mut pixels = vec![0u8; (bw * bh) as usize];
        for y in 0..bh {
            for x in 0..bw {
                let (sx, sy) = (x0 + x, y0 + y);
                if sx >= w || sy >= h {
                    continue;
                }
                let p = px[(sy * w + sx) as usize];
                let a = p.alpha() as u32;
                // Faint edge pixels (below half a level) stay transparent.
                if a * ALPHA_LEVELS < 128 {
                    continue;
                }
                // Un-premultiply to get the grey level (fill is white, outline black).
                let grey = (p.red() as u32 * 255 / a).min(255);
                let al = ((a * ALPHA_LEVELS + 127) / 255).clamp(1, ALPHA_LEVELS);
                let gl = (grey * (GREY_LEVELS - 1) + 127) / 255;
                pixels[(y * bw + x) as usize] = (1 + (al - 1) * GREY_LEVELS + gl) as u8;
            }
        }
        let x = ((CANVAS_W - bw.min(CANVAS_W)) / 2) as u16;
        let y = CANVAS_H.saturating_sub(BOTTOM_MARGIN + bh) as u16;
        Bitmap { x, y, width: bw as u16, height: bh as u16, pixels, palette }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup() {
        assert_eq!(parse_markup("<i>One\r\ntwo</i>"), (vec!["One".to_string(), "two".to_string()], true));
        assert_eq!(parse_markup("Hi"), (vec!["Hi".to_string()], false));
    }

    fn opaque(b: &Bitmap) -> usize {
        b.pixels.iter().filter(|&&p| p != 0).count()
    }

    #[test]
    fn renders_every_script_in_the_series() {
        let f = Fonts::new();
        for text in [
            "Merry Christmas!",
            "[Child and animal scenes filmed safely]",
            "ميلاد مجيد!",
            "म\u{948}री क\u{94d}रिसमस!",
            "ส\u{e38}ขส\u{e31}นต\u{e4c}ว\u{e31}นคร\u{e34}สต\u{e4c}มาส",
            "Wesołych Świąt! Crăciun fericit!",
        ] {
            let b = f.render(text).unwrap_or_else(|| panic!("{text} rendered nothing"));
            assert!(opaque(&b) > 2000, "{text}: only {} pixels", opaque(&b));
            assert!(b.width as u32 <= CANVAS_W && (b.y as u32 + b.height as u32) <= CANVAS_H);
        }
    }

    #[test]
    fn arabic_is_shaped_not_isolated() {
        let f = Fonts::new();
        // Joined Arabic is narrower than the same letters forced apart by spaces.
        let joined = f.render("ميلاد").unwrap();
        let apart = f.render("م ي ل ا د").unwrap();
        assert!(joined.width < apart.width, "{} vs {}", joined.width, apart.width);
        // Devanagari conjunct: the shaped cluster uses fewer glyphs than code points.
        let pieces = f.shape_line("क\u{94d}ष");
        let glyphs: usize = pieces.iter().map(|p| p.glyphs.len()).sum();
        assert!(glyphs < 3, "क्ष shaped into {glyphs} glyphs");
    }

    #[test]
    fn long_lines_shrink_to_fit() {
        let f = Fonts::new();
        let b = f.render(&"a very long subtitle line ".repeat(8)).unwrap();
        assert!(b.width as f32 <= MAX_WIDTH + 2.0 * (OUTLINE_PX + 4.0) + 2.0);
    }
}
