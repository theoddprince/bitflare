//! Erasing (BLANK) and formatting (FORMAT UNIT) of rewritable media.
//!
//! | Media | Quick | Full |
//! |---|---|---|
//! | CD-RW, DVD-RW | BLANK minimal | BLANK full disc |
//! | DVD+RW | FORMAT type 26h | FORMAT type 26h (the drive formats in the background) |
//! | BD-RE | quick (re)format | full certification of every sector |
//! | DVD-RAM | FORMAT type 00h | FORMAT type 00h |

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bc_drive::{Drive, FormatCapacities, FormatState, MediaState, Profile};
use bc_scsi::cdb::{self, blank_type};
use bc_scsi::{DataDir, ScsiError, sense};

use crate::{BurnError, Event, Phase, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseMode {
    Quick,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Blank { full: bool },
    Format { blocks: u32, format_type: u8, subtype: u8, param: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErasePlan {
    pub profile: Profile,
    pub operation: Operation,
    /// What will happen, in words, for the confirmation step.
    pub description: String,
    /// A rough duration, such as "about a minute".
    pub estimate: &'static str,
}

/// BD-RE format types.
const BD_FULL_WITH_SPARE: u8 = 0x00;
const BD_WITH_SPARE: u8 = 0x30;
const BD_WITHOUT_SPARE: u8 = 0x31;
/// Format subtypes of types 30h/31h.
const QUICK_REFORMAT: u8 = 0b00;
const FULL_CERTIFICATION: u8 = 0b11;
const DVD_PLUS_RW_FORMAT: u8 = 0x26;
const FULL_FORMAT: u8 = 0x00;

const PATIENCE: Duration = Duration::from_secs(8 * 3600);

/// Decides how to erase the inserted disc. `spare_areas` only matters for BD-RE: with spare
/// areas the drive can remap bad sectors, without them the disc holds a little more.
pub fn plan(drive: &mut Drive, mode: EraseMode, spare_areas: bool) -> Result<ErasePlan> {
    match drive.media_state()? {
        MediaState::Ready => {}
        MediaState::NoMedium => return Err(BurnError::Media("No disc in the drive.".into())),
        MediaState::BecomingReady => return Err(BurnError::Media("The disc is still spinning up. Try again in a moment.".into())),
        MediaState::NotReady(s) => return Err(BurnError::Media(format!("The drive is not ready ({s})."))),
    }
    let (profile, _) = drive.profiles()?;
    let full = mode == EraseMode::Full;
    let name = profile.name();
    let (operation, description, estimate) = match profile {
        Profile::CD_RW | Profile::DVD_RW_SEQ | Profile::DVD_RW_RO => (
            Operation::Blank { full },
            if full {
                format!("Erase every sector of the {name}. The disc becomes blank.")
            } else {
                format!("Quick-erase the {name}: its table of contents is removed and the disc becomes blank. Old data stays physically on the disc until it is overwritten.")
            },
            match (full, profile) {
                (false, _) => "about a minute",
                (true, Profile::CD_RW) => "10-20 minutes",
                (true, _) => "20-60 minutes",
            },
        ),
        Profile::DVD_PLUS_RW | Profile::DVD_PLUS_RW_DL => {
            let caps = drive.format_capacities()?;
            let blocks = caps.find(DVD_PLUS_RW_FORMAT).map(|f| f.blocks).unwrap_or(caps.current_blocks);
            (
                Operation::Format {
                    blocks,
                    format_type: DVD_PLUS_RW_FORMAT,
                    subtype: 0,
                    param: 0,
                },
                format!("Format the {name}. Everything on it is replaced by an empty disc ready for a new burn."),
                "about a minute (the drive finishes in the background)",
            )
        }
        Profile::BD_RE => bd_re_plan(&drive.format_capacities()?, full, spare_areas)?,
        Profile::DVD_RAM => {
            let caps = drive.format_capacities()?;
            let f = caps.find(FULL_FORMAT).ok_or_else(|| BurnError::Media("The drive offers no format for this DVD-RAM.".into()))?;
            (
                Operation::Format {
                    blocks: f.blocks,
                    format_type: FULL_FORMAT,
                    subtype: 0,
                    param: f.param,
                },
                format!("Format the {name}."),
                "up to an hour",
            )
        }
        Profile::NONE => return Err(BurnError::Media("No disc in the drive.".into())),
        p if p.is_recordable() => {
            return Err(BurnError::Media(format!("A {} is write-once and cannot be erased.", p.name())));
        }
        p => return Err(BurnError::Media(format!("A {} cannot be erased.", p.name()))),
    };
    Ok(ErasePlan {
        profile,
        operation,
        description,
        estimate,
    })
}

fn bd_re_plan(caps: &FormatCapacities, full: bool, spare: bool) -> Result<(Operation, String, &'static str)> {
    let missing = |t: u8| BurnError::Media(format!("The drive does not offer BD-RE format type {t:02X}h for this disc."));
    let formatted = caps.state == FormatState::Formatted;
    let (desc, subtype) = match (spare, full, formatted) {
        // Quick reformat keeps the existing layout; a blank disc needs its first format.
        (true, false, true) => (caps.find(BD_WITH_SPARE).ok_or_else(|| missing(BD_WITH_SPARE))?, QUICK_REFORMAT),
        (true, false, false) => (
            caps.find(BD_FULL_WITH_SPARE)
                .or_else(|| caps.find(BD_WITH_SPARE))
                .ok_or_else(|| missing(BD_WITH_SPARE))?,
            0,
        ),
        (true, true, _) => (caps.find(BD_WITH_SPARE).ok_or_else(|| missing(BD_WITH_SPARE))?, FULL_CERTIFICATION),
        (false, full, _) => (
            caps.find(BD_WITHOUT_SPARE).ok_or_else(|| missing(BD_WITHOUT_SPARE))?,
            if full { FULL_CERTIFICATION } else { QUICK_REFORMAT },
        ),
    };
    let layout = if spare {
        "with spare areas, so the drive can replace worn sectors"
    } else {
        "without spare areas, for the most capacity"
    };
    let what = if full {
        format!("Format the BD-RE {layout}, and certify every sector. The drive checks the whole disc, which takes a long time.")
    } else {
        format!("Quick-format the BD-RE {layout}. Everything on it is replaced by an empty disc.")
    };
    Ok((
        Operation::Format {
            blocks: desc.blocks,
            format_type: desc.format_type,
            subtype,
            param: desc.param,
        },
        what,
        if full { "1-3 hours" } else { "about a minute" },
    ))
}

fn is_in_progress(s: &bc_scsi::Sense) -> bool {
    s.key == sense::key::NOT_READY && s.asc == 0x04 && matches!(s.ascq, 0x04 | 0x07 | 0x08)
}

/// Runs the plan. Erasing cannot be interrupted once the drive has started; `cancel` is only
/// honoured before the command is sent.
pub fn erase(drive: &mut Drive, plan: &ErasePlan, cancel: &AtomicBool, on_event: &mut dyn FnMut(Event)) -> Result<()> {
    on_event(Event::Phase(Phase::Preparing));
    if !drive.transport().can_write() {
        return Err(BurnError::NoWriteAccess);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(BurnError::Cancelled);
    }
    on_event(Event::Log(format!("{}: {}", plan.profile.name(), plan.description)));
    let t = drive.transport();
    match t.lock_exclusive() {
        Ok(()) => on_event(Event::Log("Drive locked for exclusive use".into())),
        Err(e) => on_event(Event::Log(format!("Could not lock the drive ({e}); continuing"))),
    }
    let _ = t.command(&cdb::prevent_allow_medium_removal(true), DataDir::None, &mut []);

    on_event(Event::Phase(Phase::Erasing));
    let sent = match plan.operation {
        Operation::Blank { full } => {
            let kind = if full { blank_type::FULL } else { blank_type::MINIMAL };
            on_event(Event::Log(format!("BLANK ({})", if full { "full" } else { "minimal" })));
            t.command(&cdb::blank(true, kind), DataDir::None, &mut [])
        }
        Operation::Format {
            blocks,
            format_type,
            subtype,
            param,
        } => {
            on_event(Event::Log(format!(
                "FORMAT UNIT type {format_type:02X}h, subtype {subtype}, {blocks} blocks"
            )));
            let mut list = cdb::format_parameters(true, blocks, format_type, subtype, param);
            t.command(&cdb::format_unit(), DataDir::Out, &mut list)
        }
    };
    let result = sent.map_err(BurnError::from).and_then(|_| wait_done(drive, on_event));
    let _ = drive.transport().command(&cdb::prevent_allow_medium_removal(false), DataDir::None, &mut []);
    result?;
    on_event(Event::Log("Done: the disc is empty".into()));
    Ok(())
}

/// Polls until the drive reports ready again, turning its progress indicator into events.
fn wait_done(drive: &mut Drive, on_event: &mut dyn FnMut(Event)) -> Result<()> {
    const STEPS: u64 = 1000;
    let start = Instant::now();
    let mut last_progress = 0;
    loop {
        match drive.transport().command(&cdb::test_unit_ready(), DataDir::None, &mut []) {
            Ok(_) => break,
            Err(ScsiError::CheckCondition(s)) if is_in_progress(&s) || s.key == sense::key::UNIT_ATTENTION => {}
            Err(e) => return Err(e.into()),
        }
        if start.elapsed() > PATIENCE {
            return Err(BurnError::Media("The drive did not finish erasing in 8 hours.".into()));
        }
        if let Some(f) = drive.operation_progress() {
            let done = (f.clamp(0.0, 1.0) * STEPS as f32) as u64;
            if done != last_progress {
                last_progress = done;
                on_event(Event::Progress { done, total: STEPS });
            }
        }
        std::thread::sleep(Duration::from_millis(if cfg!(test) { 1 } else { 1000 }));
    }
    on_event(Event::Progress { done: STEPS, total: STEPS });
    on_event(Event::Log(format!("Finished in {:.0} s", start.elapsed().as_secs_f64())));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bc_scsi::cdb::op;
    use bc_scsi::mock::{MockTransport, Reply};

    fn with_profile(profile: u16) -> MockTransport {
        let p = profile.to_be_bytes();
        let mut c = vec![0, 0, 0, 12, 0, 0, p[0], p[1]];
        c.extend([0x00, 0x00, 0x03, 4, p[0], p[1], 0x01, 0]);
        MockTransport::new()
            .on_opcode(op::TEST_UNIT_READY, Reply::Data(vec![]))
            .on_opcode(op::GET_CONFIGURATION, Reply::Data(c))
            .on_opcode(op::PREVENT_ALLOW_MEDIUM_REMOVAL, Reply::Data(vec![]))
            .on_opcode(op::BLANK, Reply::Data(vec![]))
            .on_opcode(op::FORMAT_UNIT, Reply::Data(vec![]))
            .on_opcode(op::REQUEST_SENSE, Reply::Data(vec![0x70; 18]))
    }

    fn bd_re_caps(state: u8) -> Vec<u8> {
        let mut d = vec![0, 0, 0, 24];
        d.extend(12_219_392u32.to_be_bytes());
        d.extend([state, 0, 0x08, 0]);
        d.extend(11_826_176u32.to_be_bytes());
        d.extend([BD_WITH_SPARE << 2, 0, 0x30, 0]);
        d.extend(12_219_392u32.to_be_bytes());
        d.extend([BD_WITHOUT_SPARE << 2, 0, 0, 0]);
        d
    }

    #[test]
    fn cd_rw_quick_erase_is_minimal_blank() {
        let mut d = Drive::new(Box::new(with_profile(0x000A)));
        let p = plan(&mut d, EraseMode::Quick, true).unwrap();
        assert_eq!(p.operation, Operation::Blank { full: false });
        erase(&mut d, &p, &AtomicBool::new(false), &mut |_| {}).unwrap();
    }

    #[test]
    fn bd_re_choices() {
        let mock = with_profile(0x0043).on_opcode(op::READ_FORMAT_CAPACITIES, Reply::Data(bd_re_caps(2)));
        let mut d = Drive::new(Box::new(mock));
        let quick = plan(&mut d, EraseMode::Quick, true).unwrap();
        assert!(matches!(quick.operation, Operation::Format { format_type: 0x30, subtype: 0, blocks: 11_826_176, param: 0x3000 }));
        let no_spare = plan(&mut d, EraseMode::Full, false).unwrap();
        assert!(matches!(no_spare.operation, Operation::Format { format_type: 0x31, subtype: 3, .. }));
    }

    #[test]
    fn write_once_media_is_refused() {
        let mut d = Drive::new(Box::new(with_profile(0x0041)));
        let e = plan(&mut d, EraseMode::Quick, true).unwrap_err();
        assert!(e.to_string().contains("write-once"), "{e}");
    }

    #[test]
    fn blank_waits_while_in_progress_and_reports_progress() {
        let busy = Reply::Check(bc_scsi::Sense { key: sense::key::NOT_READY, asc: 0x04, ascq: 0x07 });
        let mut half = vec![0x70u8; 18];
        half[15] = 0x80;
        half[16] = 0x80;
        half[17] = 0x00;
        let mock = with_profile(0x0014)
            .queue(op::TEST_UNIT_READY, [Reply::Data(vec![]), busy.clone(), busy])
            .queue(op::REQUEST_SENSE, [Reply::Data(half)]);
        let mut d = Drive::new(Box::new(mock));
        let p = plan(&mut d, EraseMode::Full, true).unwrap();
        let mut events = Vec::new();
        erase(&mut d, &p, &AtomicBool::new(false), &mut |e| events.push(e)).unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::Progress { done: 500, total: 1000 })));
        assert!(events.iter().any(|e| matches!(e, Event::Progress { done: 1000, total: 1000 })));
    }

    #[test]
    fn dvd_plus_rw_format_completes() {
        // The mock drive is ready at once, so only the final progress event is seen.
        let mock = with_profile(0x001A).on_opcode(op::READ_FORMAT_CAPACITIES, Reply::Data(bd_re_caps(2)));
        let mut d = Drive::new(Box::new(mock));
        let p = plan(&mut d, EraseMode::Quick, true).unwrap();
        assert!(matches!(p.operation, Operation::Format { format_type: 0x26, .. }));
        let mut events = Vec::new();
        erase(&mut d, &p, &AtomicBool::new(false), &mut |e| events.push(e)).unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::Progress { done: 1000, total: 1000 })));
    }
}
