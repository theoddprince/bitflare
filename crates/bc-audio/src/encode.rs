//! Writes CD audio (44.1 kHz, 16-bit, stereo, little-endian PCM) to WAV or FLAC files.
//!
//! The FLAC writer streams: frames go to disk as they are encoded, and the STREAMINFO block
//! (length, frame sizes, MD5 of the audio) is rewritten when the file is finished.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, StreamInfo};
use flacenc::error::Verify;
use flacenc::source::{Context, Fill, FrameBuf};

use crate::CD_RATE;

const BLOCK: usize = 4096;

/// Tags written into FLAC files (Vorbis comments).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub track_total: Option<u32>,
    pub date: Option<String>,
    pub isrc: Option<String>,
}

impl Tags {
    fn comments(&self) -> Vec<String> {
        let mut v = Vec::new();
        let mut put = |k: &str, val: &Option<String>| {
            if let Some(x) = val.as_ref().filter(|x| !x.is_empty()) {
                v.push(format!("{k}={x}"));
            }
        };
        put("TITLE", &self.title);
        put("ARTIST", &self.artist);
        put("ALBUM", &self.album);
        put("ALBUMARTIST", &self.album_artist);
        put("DATE", &self.date);
        put("ISRC", &self.isrc);
        put("TRACKNUMBER", &self.track.map(|n| n.to_string()));
        put("TRACKTOTAL", &self.track_total.map(|n| n.to_string()));
        v
    }
}

fn wav_header(data_len: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&2u16.to_le_bytes());
    h[24..28].copy_from_slice(&CD_RATE.to_le_bytes());
    h[28..32].copy_from_slice(&(CD_RATE * 4).to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

/// Output format of a rip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Wav,
    Flac,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Wav => "wav",
            Format::Flac => "flac",
        }
    }
}

/// Streams CD audio into a WAV or FLAC file.
pub enum AudioWriter {
    Wav { file: BufWriter<File>, len: u64 },
    Flac(Box<FlacWriter>),
}

impl AudioWriter {
    pub fn create(path: &Path, format: Format, tags: &Tags) -> io::Result<AudioWriter> {
        Ok(match format {
            Format::Wav => {
                let mut file = BufWriter::new(File::create(path)?);
                file.write_all(&wav_header(0))?;
                AudioWriter::Wav { file, len: 0 }
            }
            Format::Flac => AudioWriter::Flac(Box::new(FlacWriter::create(path, tags)?)),
        })
    }

    /// Appends PCM bytes (whole 4-byte stereo frames).
    pub fn write_pcm(&mut self, pcm: &[u8]) -> io::Result<()> {
        match self {
            AudioWriter::Wav { file, len } => {
                file.write_all(pcm)?;
                *len += pcm.len() as u64;
                Ok(())
            }
            AudioWriter::Flac(f) => f.write_pcm(pcm),
        }
    }

    pub fn finish(self) -> io::Result<()> {
        match self {
            AudioWriter::Wav { mut file, len } => {
                let len = u32::try_from(len).map_err(|_| io::Error::other("track too long for WAV"))?;
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&wav_header(len))?;
                file.flush()
            }
            AudioWriter::Flac(f) => f.finish(),
        }
    }
}

fn other(e: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("FLAC encoder: {e:?}"))
}

pub struct FlacWriter {
    file: BufWriter<File>,
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    info: StreamInfo,
    fill: (FrameBuf, Context),
    pending: Vec<i32>,
    frame: usize,
}

impl FlacWriter {
    fn create(path: &Path, tags: &Tags) -> io::Result<FlacWriter> {
        let config = flacenc::config::Encoder::default().into_verified().map_err(other)?;
        let mut info = StreamInfo::new(CD_RATE as usize, 2, 16).map_err(other)?;
        info.set_block_sizes(BLOCK, BLOCK).map_err(other)?;
        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(b"fLaC")?;
        Self::write_stream_info(&mut file, &info)?;
        // VORBIS_COMMENT, the last metadata block.
        let vendor = concat!("Bitflare ", env!("CARGO_PKG_VERSION"));
        let comments = tags.comments();
        let mut body = Vec::new();
        body.extend((vendor.len() as u32).to_le_bytes());
        body.extend(vendor.as_bytes());
        body.extend((comments.len() as u32).to_le_bytes());
        for c in &comments {
            body.extend((c.len() as u32).to_le_bytes());
            body.extend(c.as_bytes());
        }
        let len = body.len() as u32;
        file.write_all(&[0x80 | 4, (len >> 16) as u8, (len >> 8) as u8, len as u8])?;
        file.write_all(&body)?;
        Ok(FlacWriter {
            file,
            config,
            info,
            fill: (FrameBuf::with_size(2, BLOCK).map_err(other)?, Context::new(16, 2)),
            pending: Vec::with_capacity(BLOCK * 2),
            frame: 0,
        })
    }

    fn write_stream_info(file: &mut BufWriter<File>, info: &StreamInfo) -> io::Result<()> {
        let mut sink = ByteSink::new();
        info.write(&mut sink).map_err(other)?;
        let bytes = sink.as_slice();
        file.write_all(&[0x00, 0, 0, bytes.len() as u8])?;
        file.write_all(bytes)
    }

    fn encode_block(&mut self, samples: &[i32]) -> io::Result<()> {
        self.fill.fill_interleaved(samples).map_err(other)?;
        let frame = flacenc::encode_fixed_size_frame(&self.config, &self.fill.0, self.frame, &self.info).map_err(other)?;
        self.info.update_frame_info(&frame);
        let mut sink = ByteSink::new();
        frame.write(&mut sink).map_err(other)?;
        self.file.write_all(sink.as_slice())?;
        self.frame += 1;
        Ok(())
    }

    fn write_pcm(&mut self, pcm: &[u8]) -> io::Result<()> {
        for s in pcm.as_chunks::<2>().0 {
            self.pending.push(i16::from_le_bytes(*s) as i32);
            if self.pending.len() == BLOCK * 2 {
                let block = std::mem::take(&mut self.pending);
                self.encode_block(&block)?;
                self.pending = block;
                self.pending.clear();
            }
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let block = std::mem::take(&mut self.pending);
            self.encode_block(&block)?;
        }
        // A fixed-block-size stream states the block size as both minimum and maximum; the
        // shorter last frame does not count (update_frame_info would record it as the minimum).
        self.info.set_block_sizes(BLOCK, BLOCK).map_err(other)?;
        self.info.set_md5_digest(&self.fill.1.md5_digest());
        self.info.set_total_samples(self.fill.1.total_samples());
        self.file.flush()?;
        self.file.seek(SeekFrom::Start(4))?;
        Self::write_stream_info(&mut self.file, &self.info)?;
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(frames: usize) -> Vec<u8> {
        (0..frames * 2)
            .flat_map(|i| (((i as f64 * 0.01).sin() * 12_000.0) as i16 + (i % 7) as i16).to_le_bytes())
            .collect()
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bc-audio-enc-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn flac_round_trips_through_the_decoder() {
        let d = temp("flac");
        let p = d.join("t.flac");
        let audio = pcm(44_100 + 123);
        let tags = Tags { title: Some("Ein Lied – ä".into()), track: Some(3), ..Default::default() };
        let mut w = AudioWriter::create(&p, Format::Flac, &tags).unwrap();
        for part in audio.chunks(9_996) {
            w.write_pcm(part).unwrap();
        }
        w.finish().unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() < audio.len() as u64);

        let info = crate::probe(&p).unwrap();
        assert_eq!(info.title.as_deref(), Some("Ein Lied – ä"));
        let mut back = Vec::new();
        crate::decode_to_cd(&p, &mut back, &|| false, &mut |_| {}).unwrap();
        assert_eq!(back, audio);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn wav_round_trips() {
        let d = temp("wav");
        let p = d.join("t.wav");
        let audio = pcm(1000);
        let mut w = AudioWriter::create(&p, Format::Wav, &Tags::default()).unwrap();
        w.write_pcm(&audio).unwrap();
        w.finish().unwrap();
        let mut back = Vec::new();
        crate::decode_to_cd(&p, &mut back, &|| false, &mut |_| {}).unwrap();
        assert_eq!(back, audio);
        std::fs::remove_dir_all(d).unwrap();
    }
}
