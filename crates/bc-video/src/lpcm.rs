//! Audio for Blu-ray: decodes the MKV's AAC (not allowed on Blu-ray) and packs it as LPCM,
//! 48 kHz / 16-bit / stereo.
//!
//! LPCM frame layout (as in FFmpeg's pcm_bluray encoder): a 4-byte header, then 240 sample
//! frames (5 ms) of big-endian, interleaved 16-bit samples. Header: payload size (u16),
//! channel layout << 4 | sample-rate code, bits-per-sample code << 6.

use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, Timestamp};

/// Sample frames per LPCM frame: 5 ms at 48 kHz.
pub const FRAME_SAMPLES: usize = 240;
pub const SAMPLE_RATE: u32 = 48_000;
/// 90 kHz ticks per LPCM frame (5 ms).
pub const FRAME_TICKS: u64 = 450;

const CHANNELS_STEREO: u8 = 3;
const RATE_48K: u8 = 1;
const BITS_16: u8 = 1;

/// The 4-byte header of every 16-bit stereo 48 kHz frame.
pub fn frame_header() -> [u8; 4] {
    let size = (FRAME_SAMPLES * 4) as u16;
    let s = size.to_be_bytes();
    [s[0], s[1], (CHANNELS_STEREO << 4) | RATE_48K, BITS_16 << 6]
}

#[derive(Debug, thiserror::Error)]
#[error("audio: {0}")]
pub struct AudioError(pub String);

/// Decodes MKV AAC frames to interleaved 16-bit stereo.
pub struct AacDecoder {
    decoder: Box<dyn AudioDecoder>,
    ints: Vec<i16>,
}

impl AacDecoder {
    /// `codec_private` is the AudioSpecificConfig from the MKV track.
    pub fn new(codec_private: &[u8], sample_rate: u32) -> Result<AacDecoder, AudioError> {
        if sample_rate != SAMPLE_RATE {
            return Err(AudioError(format!(
                "the audio is {sample_rate} Hz; only 48 kHz sources are supported for Blu-ray so far"
            )));
        }
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_AAC).with_sample_rate(sample_rate).with_extra_data(codec_private.into());
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| AudioError(format!("cannot decode AAC: {e}")))?;
        Ok(AacDecoder { decoder, ints: Vec::new() })
    }

    /// Decodes one AAC frame. A damaged frame yields silence of the usual length instead of
    /// an error, so audio stays in sync with the video.
    pub fn decode(&mut self, frame: &[u8], out: &mut Vec<i16>) -> Result<(), AudioError> {
        let packet = Packet::new(0, Timestamp::new(0), Duration::new(1024), frame.to_vec());
        match self.decoder.decode(&packet) {
            Ok(buf) => {
                let ch = buf.spec().channels().count().max(1);
                self.ints.resize(buf.samples_interleaved(), 0);
                buf.copy_to_slice_interleaved(&mut self.ints[..]);
                for f in self.ints.chunks(ch) {
                    let (l, r) = if ch == 1 { (f[0], f[0]) } else { (f[0], f[1]) };
                    out.push(l);
                    out.push(r);
                }
                Ok(())
            }
            Err(SymError::DecodeError(_)) => {
                out.extend(std::iter::repeat_n(0i16, 1024 * 2));
                Ok(())
            }
            Err(e) => Err(AudioError(format!("AAC decoding failed: {e}"))),
        }
    }
}

/// Cuts interleaved stereo samples into LPCM frames.
#[derive(Default)]
pub struct LpcmPacker {
    pending: Vec<i16>,
    /// Sample frames emitted so far (for timestamps).
    pub emitted: u64,
}

impl LpcmPacker {
    pub fn push(&mut self, samples: &[i16]) {
        self.pending.extend_from_slice(samples);
    }

    /// The next complete LPCM frame (header included), if there are enough samples.
    pub fn next_frame(&mut self) -> Option<Vec<u8>> {
        if self.pending.len() < FRAME_SAMPLES * 2 {
            return None;
        }
        Some(self.take(FRAME_SAMPLES * 2))
    }

    /// The last, silence-padded frame, if samples are left over.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        self.pending.resize(FRAME_SAMPLES * 2, 0);
        Some(self.take(FRAME_SAMPLES * 2))
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + n * 2);
        out.extend_from_slice(&frame_header());
        for s in self.pending.drain(..n) {
            out.extend_from_slice(&s.to_be_bytes());
        }
        self.emitted += FRAME_SAMPLES as u64;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_for_16_bit_stereo_48k() {
        assert_eq!(frame_header(), [0x03, 0xC0, 0x31, 0x40]);
    }

    #[test]
    fn frames_are_big_endian_and_padded() {
        let mut p = LpcmPacker::default();
        let samples: Vec<i16> = (0..FRAME_SAMPLES as i16 * 2 + 3).collect();
        p.push(&samples);
        let f = p.next_frame().unwrap();
        assert_eq!(f.len(), 4 + 960);
        assert_eq!(&f[4..8], &[0x00, 0x00, 0x00, 0x01]);
        assert!(p.next_frame().is_none());
        let last = p.flush().unwrap();
        assert_eq!(&last[4..6], &(FRAME_SAMPLES as i16 * 2).to_be_bytes());
        assert!(last[4 + 6..].iter().all(|&b| b == 0));
        assert_eq!(p.emitted, 2 * FRAME_SAMPLES as u64);
    }
}
