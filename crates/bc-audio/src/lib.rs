//! Decodes audio files (WAV, FLAC, MP3, Ogg Vorbis) into CD audio: 44.1 kHz, 16-bit,
//! stereo, little-endian, which is what MMC drives expect for CD-DA sectors.
//!
//! 44.1 kHz sources are passed through sample-exact; anything else is resampled with a
//! high-quality FFT resampler. Mono is duplicated to both channels; for more than two
//! channels the first two (front left and right) are used.

pub mod encode;

use std::fs::File;
use std::io::Write;
use std::path::Path;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag};

pub const CD_RATE: u32 = 44_100;
/// Bytes in one CD audio sector: 588 stereo frames of 16-bit samples.
pub const SECTOR_BYTES: u64 = 2352;
pub const FRAMES_PER_SECTOR: u64 = 588;

/// File extensions the decoder handles, for file dialogs.
pub const EXTENSIONS: &[&str] = &["wav", "flac", "mp3", "ogg", "oga"];

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("{path}: {message}")]
    Decode { path: String, message: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub sample_rate: u32,
    pub channels: usize,
    /// Length in CD audio sectors (1/75 s), rounded up.
    pub sectors: u64,
}

impl AudioInfo {
    pub fn seconds(&self) -> f64 {
        self.sectors as f64 / 75.0
    }
}

fn err(path: &Path, message: impl std::fmt::Display) -> AudioError {
    AudioError::Decode {
        path: path.display().to_string(),
        message: message.to_string(),
    }
}

struct Opened {
    format: Box<dyn FormatReader>,
    track_id: u32,
    rate: u32,
    channels: usize,
    frames: Option<u64>,
}

fn open(path: &Path) -> Result<Opened, AudioError> {
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| err(path, format!("not a supported audio file ({e})")))?;
    let track = format.default_track(TrackType::Audio).ok_or_else(|| err(path, "no audio track"))?;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| err(path, "no audio codec parameters"))?;
    let rate = params.sample_rate.ok_or_else(|| err(path, "unknown sample rate"))?;
    let channels = params.channels.as_ref().map(|c| c.count()).unwrap_or(2);
    Ok(Opened {
        track_id: track.id,
        frames: track.num_frames,
        rate,
        channels,
        format,
    })
}

fn sectors_for(frames: u64, rate: u32) -> u64 {
    let cd_frames = (frames as u128 * CD_RATE as u128).div_ceil(rate as u128) as u64;
    cd_frames.div_ceil(FRAMES_PER_SECTOR)
}

/// Reads the length and tags of an audio file. When the container does not state its length
/// (some MP3 files), the file is decoded once to measure it.
pub fn probe(path: &Path) -> Result<AudioInfo, AudioError> {
    let mut o = open(path)?;
    let mut info = AudioInfo {
        sample_rate: o.rate,
        channels: o.channels,
        ..Default::default()
    };
    if let Some(rev) = o.format.metadata().skip_to_latest() {
        for tag in &rev.media.tags {
            match &tag.std {
                Some(StandardTag::TrackTitle(s)) => info.title = Some(s.to_string()),
                Some(StandardTag::Artist(s)) => info.artist = Some(s.to_string()),
                Some(StandardTag::Album(s)) => info.album = Some(s.to_string()),
                _ => {}
            }
        }
    }
    let frames = match o.frames {
        Some(f) => f,
        None => {
            let mut sink = std::io::sink();
            decode_into(path, &mut o, &mut sink, &|| false, &mut |_| {})? / 4 * o.rate as u64 / CD_RATE as u64
        }
    };
    info.sectors = sectors_for(frames, o.rate);
    Ok(info)
}

/// Decodes `path` to CD audio, writing interleaved 16-bit little-endian stereo to `out`.
/// `progress` receives the fraction done when the length is known. Returns bytes written;
/// the output is not padded to a whole sector.
pub fn decode_to_cd(
    path: &Path,
    out: &mut dyn Write,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(f32),
) -> Result<u64, AudioError> {
    let mut o = open(path)?;
    decode_into(path, &mut o, out, cancelled, progress)
}

/// Picks two output channels from `n` input channels.
fn stereo<T: Copy>(frame: &[T]) -> [T; 2] {
    match frame.len() {
        0 => unreachable!("frames have at least one channel"),
        1 => [frame[0], frame[0]],
        _ => [frame[0], frame[1]],
    }
}

fn to_i16(x: f32) -> i16 {
    (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

fn write_samples(out: &mut dyn Write, samples: impl Iterator<Item = i16>, buf: &mut Vec<u8>) -> std::io::Result<u64> {
    buf.clear();
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    out.write_all(buf)?;
    Ok(buf.len() as u64)
}

fn decode_into(
    path: &Path,
    o: &mut Opened,
    out: &mut dyn Write,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(f32),
) -> Result<u64, AudioError> {
    let params = o
        .format
        .tracks()
        .iter()
        .find(|t| t.id == o.track_id)
        .and_then(|t| t.codec_params.as_ref())
        .and_then(|p| p.audio())
        .cloned()
        .ok_or_else(|| err(path, "track disappeared"))?;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .map_err(|e| err(path, format!("unsupported codec ({e})")))?;

    let passthrough = o.rate == CD_RATE;
    const CHUNK: usize = 4096;
    let mut resampler = if passthrough {
        None
    } else {
        Some(Fft::<f32>::new(o.rate as usize, CD_RATE as usize, CHUNK, 2, FixedSync::Input).map_err(|e| err(path, e))?)
    };
    let mut pending: Vec<f32> = Vec::new();
    let mut out_chunk: Vec<f32> = Vec::new();
    let mut to_skip = resampler.as_ref().map(|r| r.output_delay()).unwrap_or(0);
    let mut bytes = Vec::new();
    let mut written = 0u64;
    let mut frames_in = 0u64;
    let mut ints: Vec<i16> = Vec::new();
    let mut floats: Vec<f32> = Vec::new();

    // Runs the resampler over one input chunk (or a partial / silent one) and writes the result.
    let run = |rs: &mut Fft<f32>,
                   input: &[f32],
                   partial: Option<usize>,
                   out: &mut dyn Write,
                   to_skip: &mut usize,
                   out_chunk: &mut Vec<f32>,
                   bytes: &mut Vec<u8>|
     -> Result<u64, AudioError> {
        let need_in = rs.input_frames_next();
        let need_out = rs.output_frames_next();
        out_chunk.resize(need_out * 2, 0.0);
        let mut padded;
        let input = if input.len() < need_in * 2 {
            padded = input.to_vec();
            padded.resize(need_in * 2, 0.0);
            &padded[..]
        } else {
            input
        };
        let inp = InterleavedSlice::new(input, 2, need_in).map_err(|e| err(path, e))?;
        let mut outp = InterleavedSlice::new_mut(out_chunk, 2, need_out).map_err(|e| err(path, e))?;
        let indexing = partial.map(|n| Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(n),
            active_channels_mask: None,
        });
        let (_, produced) = rs.process_into_buffer(&inp, &mut outp, indexing.as_ref()).map_err(|e| err(path, e))?;
        let skip = (*to_skip).min(produced);
        *to_skip -= skip;
        let samples = out_chunk[skip * 2..produced * 2].iter().map(|&x| to_i16(x));
        Ok(write_samples(out, samples, bytes)?)
    };

    loop {
        if cancelled() {
            return Err(AudioError::Cancelled);
        }
        let packet = match o.format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(err(path, e)),
        };
        if packet.track_id != o.track_id {
            continue;
        }
        let buf = match decoder.decode(&packet) {
            Ok(b) => b,
            // A damaged frame is skipped, like players do.
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => return Err(err(path, e)),
        };
        let ch = buf.spec().channels().count().max(1);
        let frames = buf.frames();
        frames_in += frames as u64;
        if passthrough {
            ints.resize(buf.samples_interleaved(), 0);
            buf.copy_to_slice_interleaved(&mut ints[..]);
            let samples = ints.chunks(ch).flat_map(stereo);
            written += write_samples(out, samples, &mut bytes)?;
        } else {
            floats.resize(buf.samples_interleaved(), 0.0);
            buf.copy_to_slice_interleaved(&mut floats[..]);
            pending.extend(floats.chunks(ch).flat_map(stereo));
            let rs = resampler.as_mut().expect("resampler exists when not passing through");
            while pending.len() >= rs.input_frames_next() * 2 {
                let n = rs.input_frames_next() * 2;
                written += run(rs, &pending[..n], None, out, &mut to_skip, &mut out_chunk, &mut bytes)?;
                pending.drain(..n);
            }
        }
        if let Some(total) = o.frames.filter(|&t| t > 0) {
            progress((frames_in as f32 / total as f32).min(1.0));
        }
    }
    if let Some(rs) = resampler.as_mut() {
        // The exact output length for the input consumed; flush until it has all been written.
        let target = (frames_in as u128 * CD_RATE as u128 / o.rate as u128) as u64 * 4;
        // The last chunks are padded with silence; collect them and keep exactly what is needed.
        let mut tail = Vec::new();
        let left = pending.len() / 2;
        run(rs, &pending, Some(left), &mut tail, &mut to_skip, &mut out_chunk, &mut bytes)?;
        while written + (tail.len() as u64) < target {
            let before = tail.len();
            run(rs, &[], Some(0), &mut tail, &mut to_skip, &mut out_chunk, &mut bytes)?;
            if tail.len() == before {
                break;
            }
        }
        let take = (target.saturating_sub(written) as usize).min(tail.len());
        out.write_all(&tail[..take])?;
        written += take as u64;
    }
    out.flush()?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(path: &Path, rate: u32, channels: u16, samples: &[i16]) {
        let data_len = (samples.len() * 2) as u32;
        let mut b = Vec::new();
        b.extend(b"RIFF");
        b.extend((36 + data_len).to_le_bytes());
        b.extend(b"WAVEfmt ");
        b.extend(16u32.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(channels.to_le_bytes());
        b.extend(rate.to_le_bytes());
        b.extend((rate * channels as u32 * 2).to_le_bytes());
        b.extend((channels * 2).to_le_bytes());
        b.extend(16u16.to_le_bytes());
        b.extend(b"data");
        b.extend(data_len.to_le_bytes());
        for s in samples {
            b.extend(s.to_le_bytes());
        }
        std::fs::write(path, b).unwrap();
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bc-audio-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn cd_rate_stereo_passes_through_exactly() {
        let d = temp("pass");
        let samples: Vec<i16> = (0..44_100 * 2).map(|i| ((i * 37) % 65_536 - 32_768) as i16).collect();
        wav(&d.join("a.wav"), 44_100, 2, &samples);
        let info = probe(&d.join("a.wav")).unwrap();
        assert_eq!(info.sectors, 75);
        let mut out = Vec::new();
        decode_to_cd(&d.join("a.wav"), &mut out, &|| false, &mut |_| {}).unwrap();
        let expect: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(out, expect);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn mono_48k_is_resampled_to_stereo_44k() {
        let d = temp("rs");
        // One second of a 1 kHz tone at 48 kHz, mono.
        let samples: Vec<i16> =
            (0..48_000).map(|i| ((i as f64 * 2.0 * std::f64::consts::PI * 1000.0 / 48_000.0).sin() * 16_000.0) as i16).collect();
        wav(&d.join("m.wav"), 48_000, 1, &samples);
        assert_eq!(probe(&d.join("m.wav")).unwrap().sectors, 75);
        let mut out = Vec::new();
        decode_to_cd(&d.join("m.wav"), &mut out, &|| false, &mut |_| {}).unwrap();
        assert_eq!(out.len(), 44_100 * 4);
        let pcm: Vec<i16> = out.chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        // Left equals right, and the tone keeps its level in the middle of the clip.
        assert!(pcm.chunks(2).all(|f| f[0] == f[1]));
        let peak = pcm[20_000..60_000].iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((15_000..17_000).contains(&peak), "peak {peak}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn garbage_is_rejected_with_the_file_name() {
        let d = temp("bad");
        std::fs::write(d.join("x.mp3"), b"not audio at all").unwrap();
        let e = probe(&d.join("x.mp3")).unwrap_err();
        assert!(e.to_string().contains("x.mp3"), "{e}");
        std::fs::remove_dir_all(d).unwrap();
    }
}
