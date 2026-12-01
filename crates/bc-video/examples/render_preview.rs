//! Renders sample subtitle lines to a PNG preview: `render_preview <out.png>`.

use bc_video::render::{CANVAS_W, Fonts};

fn main() {
    let out = std::env::args().nth(1).expect("usage: render_preview <out.png>");
    let f = Fonts::new();
    let lines = [
        "<i>I have some additional reporting to do,\r\nso I think I need to stay here one more day.</i>",
        "[هذه القصة خيالية، وجميع الشخصيات\r\nوالأحداث لا تمت للواقع بصلة]",
        "[यह एक काल\u{94d}पनिक कहानी ह\u{948}। सभी पात\u{94d}रो\u{902} और\r\nघटनाओ\u{902} का वास\u{94d}तविकता स\u{947} कोई स\u{902}ब\u{902}ध नही\u{902} ह\u{948}]",
        "[เร\u{e37}\u{e48}องน\u{e35}\u{e49}เป\u{e47}นเร\u{e37}\u{e48}องสมมต\u{e34}\r\nต\u{e31}วละครและเหต\u{e38}การณ\u{e4c}ไม\u{e48}เก\u{e35}\u{e48}ยวก\u{e31}บเร\u{e37}\u{e48}องจร\u{e34}ง]",
        "Wesołych Świąt! — Crăciun fericit! — Frohe Weihnachten!",
    ];
    let bitmaps: Vec<_> = lines.iter().filter_map(|l| f.render(l)).collect();
    let h: u32 = bitmaps.iter().map(|b| b.height as u32 + 12).sum();
    let mut pix = tiny_skia::Pixmap::new(CANVAS_W, h).unwrap();
    pix.fill(tiny_skia::Color::from_rgba8(40, 70, 95, 255));
    let mut top = 0u32;
    for b in &bitmaps {
        for y in 0..b.height as u32 {
            for x in 0..b.width as u32 {
                let i = b.pixels[(y * b.width as u32 + x) as usize] as usize;
                let [yy, _, _, a] = b.palette[i];
                if a == 0 { continue; }
                let g = ((yy as u32).saturating_sub(16) * 255 / 219) as u8;
                let idx = (((top + y) * CANVAS_W + b.x as u32 + x) * 4) as usize;
                let d = pix.data_mut();
                let af = a as u32;
                for c in 0..3 { d[idx + c] = ((g as u32 * af + d[idx + c] as u32 * (255 - af)) / 255) as u8; }
            }
        }
        top += b.height as u32 + 12;
    }
    pix.save_png(&out).unwrap();
    println!("{} cues -> {out}", bitmaps.len());
}
