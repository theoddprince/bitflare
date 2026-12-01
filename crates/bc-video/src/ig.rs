//! Interactive Graphics (IG) stream: Blu-ray menus. Layout follows libbluray's
//! decoders/ig_decode.c: the ICS (interactive composition segment) holds pages, button
//! overlap groups and buttons; objects and the palette use the PGS ODS/PDS formats.

use crate::bdmv::Command;
use crate::pgs::{self, ICS};
use crate::render::{CANVAS_H, CANVAS_W};

pub const NONE: u16 = 0xFFFF;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    pub id: u16,
    pub x: u16,
    pub y: u16,
    pub up: u16,
    pub down: u16,
    pub left: u16,
    pub right: u16,
    pub normal: u16,
    pub selected: u16,
    pub activated: u16,
    /// Number the viewer can type on the remote to pick this button, or [`NONE`].
    pub numeric: u16,
    pub commands: Vec<Command>,
}

/// The ICS for one always-on menu page. Every button gets its own button overlap group.
pub fn ics(number: u16, rate: u8, buttons: &[Button], default_selected: u16) -> Vec<u8> {
    let mut page = Vec::new();
    page.push(0); // page id
    page.push(0); // version
    page.extend([0u8; 8]); // UO mask
    page.extend([0, 0]); // in effects: no windows, no effects
    page.extend([0, 0]); // out effects
    page.push(0); // animation frame rate code
    page.extend(default_selected.to_be_bytes());
    page.extend(NONE.to_be_bytes()); // no default activated button
    page.push(0); // palette id
    page.push(buttons.len() as u8);
    for b in buttons {
        page.extend(b.id.to_be_bytes()); // BOG default valid button
        page.push(1);
        page.extend(b.id.to_be_bytes());
        page.extend(b.numeric.to_be_bytes());
        page.push(0x00); // auto_action_flag off
        for v in [b.x, b.y, b.up, b.down, b.left, b.right, b.normal, b.normal] {
            page.extend(v.to_be_bytes());
        }
        page.push(0x00); // normal_repeat_flag
        page.push(0xFF); // no selected sound
        page.extend(b.selected.to_be_bytes());
        page.extend(b.selected.to_be_bytes());
        page.push(0x00); // selected_repeat_flag
        page.push(0xFF); // no activated sound
        page.extend(b.activated.to_be_bytes());
        page.extend(b.activated.to_be_bytes());
        page.extend((b.commands.len() as u16).to_be_bytes());
        for c in &b.commands {
            page.extend(c.encode());
        }
    }

    let mut comp = Vec::new();
    comp.push(0x00); // stream_model 0 (multiplexed), ui_model 0 (always on)
    comp.extend([0u8; 5]); // composition_timeout_pts: none
    comp.extend([0u8; 5]); // selection_timeout_pts: none
    comp.extend([0u8; 3]); // user_timeout_duration: none
    comp.push(1); // one page
    comp.extend(page);

    let mut body = Vec::new();
    body.extend((CANVAS_W as u16).to_be_bytes());
    body.extend((CANVAS_H as u16).to_be_bytes());
    body.push(rate << 4);
    body.extend(number.to_be_bytes());
    body.push(0x80); // epoch start
    body.push(0xC0); // first and last in sequence
    body.extend(&(comp.len() as u32).to_be_bytes()[1..]);
    body.extend(comp);
    pgs::segment(ICS, &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::BitReader;

    #[test]
    fn ics_reads_back_like_libbluray() {
        let b = Button {
            id: 3,
            x: 330,
            y: 280,
            up: 2,
            down: 4,
            left: 3,
            right: 10,
            normal: 6,
            selected: 7,
            activated: 8,
            numeric: 4,
            commands: vec![Command::JumpTitle(4)],
        };
        let seg = ics(0, 2, &[b], 3);
        assert_eq!(seg[0], ICS);
        assert_eq!(u16::from_be_bytes([seg[1], seg[2]]) as usize, seg.len() - 3);
        let mut r = BitReader::new(&seg[3..]);
        assert_eq!((r.get(16), r.get(16), r.get(4)), (Some(1920), Some(1080), Some(2)));
        r.skip(4);
        assert_eq!((r.get(16), r.get(2)), (Some(0), Some(2)), "number, epoch start");
        r.skip(6);
        assert_eq!((r.get(1), r.get(1)), (Some(1), Some(1)), "first and last in sequence");
        r.skip(6);
        let data_len = r.get(24).unwrap() as usize;
        assert_eq!(data_len, seg.len() - 3 - 12);
        assert_eq!((r.get(1), r.get(1)), (Some(0), Some(0)), "multiplexed, always on");
        r.skip(6 + 40 + 40 + 24);
        assert_eq!(r.get(8), Some(1), "one page");
        r.skip(16 + 64 + 32 + 8);
        assert_eq!(r.get(16), Some(3), "default selected button");
        r.skip(16 + 8);
        assert_eq!(r.get(8), Some(1), "one BOG");
        assert_eq!((r.get(16), r.get(8)), (Some(3), Some(1)));
        assert_eq!((r.get(16), r.get(16)), (Some(3), Some(4)), "button id, numeric value");
        r.skip(8);
        let pos: Vec<u64> = (0..6).map(|_| r.get(16).unwrap()).collect();
        assert_eq!(pos, [330, 280, 2, 4, 3, 10]);
        r.skip(16 + 16 + 8 + 8 + 16 + 16 + 8 + 8 + 16 + 16);
        assert_eq!(r.get(16), Some(1), "one navigation command");
        assert_eq!(r.get(16), Some(0x2181), "JumpTitle");
    }
}
