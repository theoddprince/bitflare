//! Opens existing disc image files (`.iso`, BIN/CUE) as a streamed [`Image`].

use std::path::{Path, PathBuf};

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
    /// The 2048-byte sectors that will be written to disc.
    pub image: Image,
    /// Extra facts worth telling the user, such as "track 1, MODE1/2352".
    pub note: String,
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
        note,
    })
}

fn open_cue(path: &Path) -> Result<ImageFile, ImageFileError> {
    let text = std::fs::read(path).map_err(io_err(path))?;
    let sheet = cue::parse(&String::from_utf8_lossy(&text))?;
    let tracks: Vec<_> = sheet.tracks().collect();
    let later = "Burning it needs raw CD writing, which arrives with CD burning and Audio CD support.";
    if tracks.iter().any(|t| t.mode.is_audio()) {
        return Err(ImageFileError::Unsupported(format!("This BIN/CUE image contains audio tracks. {later}")));
    }
    if tracks.len() != 1 || sheet.files.len() != 1 {
        return Err(ImageFileError::Unsupported(format!(
            "This BIN/CUE image has {} tracks. Only single-track data images are supported for now. {later}",
            tracks.len()
        )));
    }
    let file = &sheet.files[0];
    let track = tracks[0];
    if file.file_type != "BINARY" {
        return Err(ImageFileError::Unsupported(format!("Cue FILE type {} is not supported; expected BINARY.", file.file_type)));
    }
    let (stride, skip) = match track.mode {
        TrackMode::Mode1_2048 => (2048, 0),
        TrackMode::Mode1_2352 => (2352, 16),
        ref m => {
            return Err(ImageFileError::Unsupported(format!(
                "Track mode {m} is not supported for burning to DVD or Blu-ray. {later}"
            )));
        }
    };
    let bin = path.parent().unwrap_or(Path::new(".")).join(&file.name);
    let bin_len = std::fs::metadata(&bin).map_err(io_err(&bin))?.len();
    let offset = track.start().unwrap_or(0) as u64 * stride;
    let sectors = bin_len.saturating_sub(offset) / stride;
    if sectors == 0 {
        return Err(ImageFileError::Unsupported(format!("{} holds no complete sectors.", bin.display())));
    }
    let mut image = Image::default();
    image.push(if stride == SECTOR && offset == 0 {
        Chunk::File {
            path: bin.clone(),
            len: sectors * SECTOR,
        }
    } else {
        Chunk::Raw {
            path: bin.clone(),
            offset,
            stride,
            skip,
            sectors,
        }
    });
    Ok(ImageFile {
        path: path.to_path_buf(),
        format: ImageFormat::BinCue,
        image,
        note: format!("1 data track, {}, {} sectors", track.mode, sectors),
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
    fn audio_cue_is_refused_with_reason() {
        let d = temp("audio");
        std::fs::write(d.join("a.cue"), "FILE a.bin BINARY\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n").unwrap();
        let e = open(&d.join("a.cue")).unwrap_err();
        assert!(e.to_string().contains("audio"));
        std::fs::remove_dir_all(d).unwrap();
    }
}
