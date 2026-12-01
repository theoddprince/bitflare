//! Opens existing disc image files (`.iso`, BIN/CUE) as a streamed [`Image`].

use std::path::{Path, PathBuf};

use crate::cd::{CdLayout, CdTrack, RawChunk, TrackKind};
use crate::cue::{self, TrackMode};
use crate::image::{Chunk, Image, SECTOR};

#[derive(Debug, thiserror::Error)]
pub enum ImageFileError {
    #[error("cannot read {path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("{0}")]
    Cue(#[from] cue::CueError),
    #[error("{0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Iso,
    BinCue,
}

impl ImageFormat {
    pub fn name(self) -> &'static str {
        match self {
            ImageFormat::Iso => "ISO image",
            ImageFormat::BinCue => "BIN/CUE image",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageFile {
    pub path: PathBuf,
    pub format: ImageFormat,
    /// The 2048-byte sectors of the first (usually only) track.
    pub image: Image,
    /// Further data tracks of a multi-track BIN/CUE; these need a CD.
    pub extra_tracks: Vec<Image>,
    /// Extra facts worth telling the user, such as "track 1, MODE1/2352".
    pub note: String,
    /// Set for BIN/CUE images with audio tracks, which are burned disc-at-once to a CD;
    /// `image` is then empty.
    pub audio: Option<CdLayout>,
}

impl ImageFile {
    pub fn tracks(&self) -> Vec<&Image> {
        std::iter::once(&self.image).chain(&self.extra_tracks).collect()
    }

    /// Bytes of user data across all tracks.
    pub fn bytes(&self) -> u64 {
        match &self.audio {
            Some(l) => l.bytes(),
            None => self.tracks().iter().map(|t| t.bytes()).sum(),
        }
    }

    /// The user data of every track, one after another (for checksums).
    pub fn reader(&self) -> Box<dyn std::io::Read + '_> {
        if let Some(l) = &self.audio {
            return Box::new(l.reader());
        }
        self.tracks()
            .into_iter()
            .map(|t| Box::new(t.reader()) as Box<dyn std::io::Read + '_>)
            .reduce(|a, b| Box::new(std::io::Read::chain(a, b)))
            .expect("at least one track")
    }
}

/// File extensions [`open`] understands, for file dialogs.
pub const EXTENSIONS: &[&str] = &["iso", "img", "udf", "cue"];

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> ImageFileError + '_ {
    move |source| ImageFileError::Io {
        path: path.to_path_buf(),
        source,
    }
}

pub fn open(path: &Path) -> Result<ImageFile, ImageFileError> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext == "cue" { open_cue(path) } else { open_iso(path) }
}

fn open_iso(path: &Path) -> Result<ImageFile, ImageFileError> {
    let len = std::fs::metadata(path).map_err(io_err(path))?.len();
    if len == 0 {
        return Err(ImageFileError::Unsupported(format!("{} is empty.", path.display())));
    }
    let mut image = Image::default();
    image.push(Chunk::File {
        path: path.to_path_buf(),
        len,
    });
    let note = if len % SECTOR == 0 {
        format!("{} sectors of 2048 bytes", len / SECTOR)
    } else {
        format!("{} bytes, padded to a whole sector", len)
    };
    Ok(ImageFile {
        path: path.to_path_buf(),
        format: ImageFormat::Iso,
        image,
        extra_tracks: Vec::new(),
        note,
        audio: None,
    })
}

fn open_cue(path: &Path) -> Result<ImageFile, ImageFileError> {
    let text = std::fs::read(path).map_err(io_err(path))?;
    let sheet = cue::parse(&String::from_utf8_lossy(&text))?;
    if sheet.tracks().any(|t| t.mode.is_audio()) {
        return open_audio_cue(path, &sheet);
    }
    let later = "Only MODE1 data tracks can be burned; MODE2 (CD-ROM XA) is not supported.";
    let mut images = Vec::new();
    let mut modes = Vec::new();
    for file in &sheet.files {
        if file.file_type != "BINARY" {
            return Err(ImageFileError::Unsupported(format!("Cue FILE type {} is not supported; expected BINARY.", file.file_type)));
        }
        let bin = path.parent().unwrap_or(Path::new(".")).join(&file.name);
        let bin_len = std::fs::metadata(&bin).map_err(io_err(&bin))?.len();
        for (i, track) in file.tracks.iter().enumerate() {
            let (stride, skip) = match track.mode {
                TrackMode::Mode1_2048 => (2048, 0),
                TrackMode::Mode1_2352 => (2352, 16),
                ref m => return Err(ImageFileError::Unsupported(format!("Track {} uses mode {m}. {later}", track.number))),
            };
            let offset = track.start().unwrap_or(0) as u64 * stride;
            // A track ends where the next one in the same file begins (its pregap included);
            // the burner writes its own pregaps.
            let end = match file.tracks.get(i + 1) {
                Some(next) => next.indexes.iter().map(|(_, f)| *f).min().unwrap_or(0) as u64 * stride,
                None => bin_len,
            };
            let sectors = end.saturating_sub(offset) / stride;
            if sectors == 0 {
                return Err(ImageFileError::Unsupported(format!("Track {} holds no complete sectors.", track.number)));
            }
            let mut image = Image::default();
            image.push(if stride == SECTOR && offset == 0 && file.tracks.len() == 1 {
                Chunk::File { path: bin.clone(), len: sectors * SECTOR }
            } else {
                Chunk::Raw { path: bin.clone(), offset, stride, skip, sectors }
            });
            images.push(image);
            modes.push(track.mode.to_string());
        }
    }
    let mut images = images.into_iter();
    let image = images.next().expect("cue::parse guarantees a track");
    let extra_tracks: Vec<Image> = images.collect();
    let total: u64 = image.sectors() + extra_tracks.iter().map(|t| t.sectors()).sum::<u64>();
    let note = if extra_tracks.is_empty() {
        format!("1 data track, {}, {} sectors", modes[0], total)
    } else {
        format!("{} data tracks ({}), {} sectors; needs a CD-R or CD-RW", modes.len(), modes.join(", "), total)
    };
    Ok(ImageFile {
        path: path.to_path_buf(),
        format: ImageFormat::BinCue,
        image,
        extra_tracks,
        note,
        audio: None,
    })
}

/// Audio and mixed-mode BIN/CUE: every track becomes part of a disc-at-once layout. Pregap
/// audio stored in the BIN (between INDEX 00 and 01) is replaced by silence of the same length.
fn open_audio_cue(path: &Path, sheet: &cue::CueSheet) -> Result<ImageFile, ImageFileError> {
    let mut layout = CdLayout {
        title: sheet.title.clone(),
        performer: sheet.performer.clone(),
        ..Default::default()
    };
    let mut counts = (0, 0);
    for file in &sheet.files {
        if file.file_type != "BINARY" && file.file_type != "WAVE" {
            return Err(ImageFileError::Unsupported(format!("Cue FILE type {} is not supported.", file.file_type)));
        }
        let bin = path.parent().unwrap_or(Path::new(".")).join(&file.name);
        let bin_len = std::fs::metadata(&bin).map_err(io_err(&bin))?.len();
        // WAVE files: skip the 44-byte header of a canonical PCM WAV.
        let header = if file.file_type == "WAVE" { 44 } else { 0 };
        for (i, track) in file.tracks.iter().enumerate() {
            let (kind, stride, skip) = match track.mode {
                TrackMode::Audio => (TrackKind::Audio, 2352, 0),
                TrackMode::Mode1_2352 => (TrackKind::Data, 2352, 16),
                TrackMode::Mode1_2048 => (TrackKind::Data, 2048, 0),
                ref m => {
                    return Err(ImageFileError::Unsupported(format!(
                        "Track {} uses mode {m}; only AUDIO and MODE1 tracks are supported.",
                        track.number
                    )));
                }
            };
            let start = track.start().unwrap_or(0) as u64;
            let index0 = track.indexes.iter().find(|(n, _)| *n == 0).map(|(_, f)| *f as u64).unwrap_or(start);
            let end = match file.tracks.get(i + 1) {
                Some(next) => next.indexes.iter().map(|(_, f)| *f).min().unwrap_or(0) as u64 * stride,
                None => bin_len - header,
            };
            let offset = header + start * stride;
            let sectors = if kind == TrackKind::Audio {
                end.saturating_sub(start * stride).div_ceil(stride)
            } else {
                end.saturating_sub(start * stride) / stride
            };
            if sectors == 0 {
                return Err(ImageFileError::Unsupported(format!("Track {} holds no sectors.", track.number)));
            }
            match kind {
                TrackKind::Audio => counts.0 += 1,
                TrackKind::Data => counts.1 += 1,
            }
            layout.tracks.push(CdTrack {
                kind,
                pregap: (start - index0) as u32 + track.pregap,
                body: vec![RawChunk::File { path: bin.clone(), offset, stride, skip, sectors }],
                isrc: track.isrc.clone(),
                title: track.title.clone(),
                performer: track.performer.clone(),
            });
        }
    }
    layout.normalize();
    let minutes = layout.audio_seconds() / 60.0;
    let note = match counts {
        (a, 0) => format!("audio CD, {a} tracks, {minutes:.1} minutes; needs a CD-R or CD-RW"),
        (a, d) => format!("mixed-mode CD, {d} data and {a} audio tracks, {minutes:.1} minutes; needs a CD-R or CD-RW"),
    };
    Ok(ImageFile {
        path: path.to_path_buf(),
        format: ImageFormat::BinCue,
        image: Image::default(),
        extra_tracks: Vec::new(),
        note,
        audio: Some(layout),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bc-fs-imgfile-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn iso_is_padded() {
        let d = temp("iso");
        let p = d.join("x.iso");
        std::fs::write(&p, vec![1u8; 3000]).unwrap();
        let f = open(&p).unwrap();
        assert_eq!(f.format, ImageFormat::Iso);
        assert_eq!(f.image.sectors(), 2);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn mode1_2352_bin_cue() {
        let d = temp("cue");
        let mut bin = Vec::new();
        for i in 0..4u8 {
            bin.extend([0u8; 16]);
            bin.extend([i; 2048]);
            bin.extend([0u8; 288]);
        }
        std::fs::write(d.join("disc.bin"), &bin).unwrap();
        std::fs::write(d.join("disc.cue"), "FILE \"disc.bin\" BINARY\n TRACK 01 MODE1/2352\n  INDEX 01 00:00:00\n").unwrap();
        let f = open(&d.join("disc.cue")).unwrap();
        assert_eq!(f.image.sectors(), 4);
        let mut out = Vec::new();
        f.image.reader().read_to_end(&mut out).unwrap();
        assert!(out[3 * 2048..].iter().all(|&b| b == 3));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn two_data_tracks() {
        let d = temp("multi");
        let mut bin = Vec::new();
        for i in 0..5u8 {
            bin.extend([0u8; 16]);
            bin.extend([i; 2048]);
            bin.extend([0u8; 288]);
        }
        std::fs::write(d.join("m.bin"), &bin).unwrap();
        std::fs::write(
            d.join("m.cue"),
            "FILE m.bin BINARY\nTRACK 01 MODE1/2352\nINDEX 01 00:00:00\nTRACK 02 MODE1/2352\nINDEX 00 00:00:02\nINDEX 01 00:00:03\n",
        )
        .unwrap();
        let f = open(&d.join("m.cue")).unwrap();
        assert_eq!(f.image.sectors(), 2);
        assert_eq!(f.extra_tracks[0].sectors(), 2);
        let mut out = Vec::new();
        f.reader().read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), 4 * 2048);
        assert!(out[2 * 2048..3 * 2048].iter().all(|&b| b == 3));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn audio_cue_becomes_a_cd_layout() {
        let d = temp("audio");
        std::fs::write(d.join("a.bin"), vec![1u8; 2352 * 300 + 100]).unwrap();
        std::fs::write(
            d.join("a.cue"),
            "TITLE \"Album\"\nFILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nISRC USABC1234567\nINDEX 00 00:02:00\nINDEX 01 00:03:00\n",
        )
        .unwrap();
        let f = open(&d.join("a.cue")).unwrap();
        let l = f.audio.as_ref().unwrap();
        assert_eq!(l.title.as_deref(), Some("Album"));
        let t: Vec<_> = l.tracks.iter().map(|t| (t.pregap, t.body_sectors())).collect();
        // Track 1 gets the mandatory 2 s pregap; track 2 keeps its 1 s pregap as silence and
        // its body rounds the 100 trailing bytes up to a sector.
        assert_eq!(t, [(150, 150), (75, 76)]);
        assert_eq!(l.tracks[1].isrc.as_deref(), Some("USABC1234567"));
        assert!(f.note.starts_with("audio CD, 2 tracks"));
        std::fs::remove_dir_all(d).unwrap();
    }
}
