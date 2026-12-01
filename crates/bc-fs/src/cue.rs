//! Cue sheet parser (the `.cue` half of a BIN/CUE image).

use std::fmt;

/// CD frames (sectors) per second.
pub const FRAMES_PER_SECOND: u32 = 75;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackMode {
    Audio,
    Mode1_2048,
    Mode1_2352,
    Mode2_2336,
    Mode2_2352,
    Cdg,
    Other(String),
}

impl TrackMode {
    fn parse(s: &str) -> TrackMode {
        match s.to_ascii_uppercase().as_str() {
            "AUDIO" => TrackMode::Audio,
            "MODE1/2048" => TrackMode::Mode1_2048,
            "MODE1/2352" => TrackMode::Mode1_2352,
            "MODE2/2336" => TrackMode::Mode2_2336,
            "MODE2/2352" => TrackMode::Mode2_2352,
            "CDG" => TrackMode::Cdg,
            other => TrackMode::Other(other.to_string()),
        }
    }

    /// Bytes per sector in the BIN file, when known.
    pub fn sector_size(&self) -> Option<u64> {
        match self {
            TrackMode::Audio | TrackMode::Mode1_2352 | TrackMode::Mode2_2352 => Some(2352),
            TrackMode::Mode1_2048 => Some(2048),
            TrackMode::Mode2_2336 => Some(2336),
            TrackMode::Cdg => Some(2448),
            TrackMode::Other(_) => None,
        }
    }

    pub fn is_audio(&self) -> bool {
        *self == TrackMode::Audio
    }
}

impl fmt::Display for TrackMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TrackMode::Audio => "AUDIO",
            TrackMode::Mode1_2048 => "MODE1/2048",
            TrackMode::Mode1_2352 => "MODE1/2352",
            TrackMode::Mode2_2336 => "MODE2/2336",
            TrackMode::Mode2_2352 => "MODE2/2352",
            TrackMode::Cdg => "CDG",
            TrackMode::Other(s) => s,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueTrack {
    pub number: u8,
    pub mode: TrackMode,
    /// `(index number, position in frames from the start of the file)`.
    pub indexes: Vec<(u8, u32)>,
    /// Silence the burner generates before the track (PREGAP), in frames.
    pub pregap: u32,
    pub postgap: u32,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub isrc: Option<String>,
}

impl CueTrack {
    /// Position of INDEX 01 (the start of the track proper), in frames.
    pub fn start(&self) -> Option<u32> {
        self.indexes.iter().find(|(n, _)| *n == 1).map(|(_, f)| *f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueFile {
    pub name: String,
    pub file_type: String,
    pub tracks: Vec<CueTrack>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CueSheet {
    pub title: Option<String>,
    pub performer: Option<String>,
    pub catalog: Option<String>,
    pub files: Vec<CueFile>,
}

impl CueSheet {
    pub fn tracks(&self) -> impl Iterator<Item = &CueTrack> {
        self.files.iter().flat_map(|f| f.tracks.iter())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cue sheet line {line}: {message}")]
pub struct CueError {
    pub line: usize,
    pub message: String,
}

/// Splits a line into words, keeping "quoted strings" together.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.trim().chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            out.push(chars.by_ref().take_while(|&c| c != '"').collect());
        } else {
            let mut w = String::new();
            while let Some(&c) = chars.peek().filter(|c| !c.is_whitespace()) {
                w.push(c);
                chars.next();
            }
            out.push(w);
        }
    }
    out
}

/// Parses `mm:ss:ff` into frames.
pub fn parse_msf(s: &str) -> Option<u32> {
    let mut it = s.split(':').map(|p| p.parse::<u32>().ok());
    let (m, sec, f) = (it.next()??, it.next()??, it.next()??);
    if it.next().is_some() || sec >= 60 || f >= FRAMES_PER_SECOND {
        return None;
    }
    Some((m * 60 + sec) * FRAMES_PER_SECOND + f)
}

pub fn parse(text: &str) -> Result<CueSheet, CueError> {
    let mut sheet = CueSheet::default();
    for (i, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = i + 1;
        let err = |m: &str| CueError {
            line,
            message: m.to_string(),
        };
        let w = words(raw);
        let Some(cmd) = w.first() else { continue };
        let arg = |n: usize| w.get(n).cloned().ok_or_else(|| err(&format!("{cmd} is missing an argument")));
        let track = sheet.files.last_mut().and_then(|f| f.tracks.last_mut());
        match cmd.to_ascii_uppercase().as_str() {
            "REM" | "FLAGS" | "SONGWRITER" | "CDTEXTFILE" => {}
            "CATALOG" => sheet.catalog = Some(arg(1)?),
            "TITLE" => match track {
                Some(t) => t.title = Some(arg(1)?),
                None => sheet.title = Some(arg(1)?),
            },
            "PERFORMER" => match track {
                Some(t) => t.performer = Some(arg(1)?),
                None => sheet.performer = Some(arg(1)?),
            },
            "FILE" => sheet.files.push(CueFile {
                name: arg(1)?,
                file_type: w.get(2).cloned().unwrap_or_else(|| "BINARY".into()).to_ascii_uppercase(),
                tracks: Vec::new(),
            }),
            "TRACK" => {
                let number = arg(1)?.parse::<u8>().ok().filter(|n| (1..=99).contains(n)).ok_or_else(|| err("track number must be 1 to 99"))?;
                let mode = TrackMode::parse(&arg(2)?);
                let file = sheet.files.last_mut().ok_or_else(|| err("TRACK before any FILE"))?;
                file.tracks.push(CueTrack {
                    number,
                    mode,
                    indexes: Vec::new(),
                    pregap: 0,
                    postgap: 0,
                    title: None,
                    performer: None,
                    isrc: None,
                });
            }
            "INDEX" => {
                let t = track.ok_or_else(|| err("INDEX outside a TRACK"))?;
                let n = arg(1)?.parse::<u8>().map_err(|_| err("bad index number"))?;
                let pos = parse_msf(&arg(2)?).ok_or_else(|| err("bad time, expected mm:ss:ff"))?;
                t.indexes.push((n, pos));
            }
            "PREGAP" | "POSTGAP" => {
                let t = track.ok_or_else(|| err(&format!("{cmd} outside a TRACK")))?;
                let frames = parse_msf(&arg(1)?).ok_or_else(|| err("bad time, expected mm:ss:ff"))?;
                if cmd.eq_ignore_ascii_case("PREGAP") {
                    t.pregap = frames;
                } else {
                    t.postgap = frames;
                }
            }
            "ISRC" => {
                let t = track.ok_or_else(|| err("ISRC outside a TRACK"))?;
                t.isrc = Some(arg(1)?);
            }
            other => return Err(err(&format!("unknown command {other}"))),
        }
    }
    if sheet.files.iter().all(|f| f.tracks.is_empty()) {
        return Err(CueError {
            line: 0,
            message: "no tracks".into(),
        });
    }
    for t in sheet.tracks() {
        if t.start().is_none() {
            return Err(CueError {
                line: 0,
                message: format!("track {} has no INDEX 01", t.number),
            });
        }
    }
    Ok(sheet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_track() {
        let s = parse("FILE \"My Disc.bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\n").unwrap();
        assert_eq!(s.files[0].name, "My Disc.bin");
        let t = &s.files[0].tracks[0];
        assert_eq!(t.mode, TrackMode::Mode1_2352);
        assert_eq!(t.start(), Some(0));
    }

    #[test]
    fn album_with_metadata() {
        let s = parse(
            "\u{feff}REM GENRE Rock\nPERFORMER \"The Band\"\nTITLE \"Album\"\nFILE album.bin BINARY\n\
             TRACK 1 AUDIO\nTITLE \"One\"\nISRC USABC1234567\nINDEX 01 00:00:00\n\
             TRACK 2 AUDIO\nTITLE \"Two\"\nPREGAP 00:02:00\nINDEX 00 03:10:00\nINDEX 01 03:12:00\n",
        )
        .unwrap();
        assert_eq!(s.performer.as_deref(), Some("The Band"));
        let tracks: Vec<_> = s.tracks().collect();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title.as_deref(), Some("One"));
        assert_eq!(tracks[0].isrc.as_deref(), Some("USABC1234567"));
        assert!(tracks[1].mode.is_audio());
        assert_eq!(tracks[1].pregap, 150);
        assert_eq!(tracks[1].start(), Some((3 * 60 + 12) * 75));
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(parse("TRACK 01 AUDIO\n").unwrap_err().line, 1);
        assert_eq!(parse("FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:61:00\n").unwrap_err().line, 3);
        assert!(parse("FILE a.bin BINARY\nTRACK 01 AUDIO\n").is_err());
    }
}
