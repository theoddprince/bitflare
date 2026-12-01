//! Disc metadata and rip verification: AccurateRip checksums and lookups, MusicBrainz disc
//! IDs and album lookups, and the CRC32 rip logs use.
//!
//! The checksum and ID code is pure and offline. Only [`accuraterip::lookup`] and
//! [`musicbrainz::lookup`] go online, and only when the caller asks for it.

pub mod accuraterip;
pub mod musicbrainz;

use std::time::Duration;

/// One track of a CD's table of contents. LBAs start at 0 (the 2-second pregap of track 1
/// is not counted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TocTrack {
    pub number: u8,
    pub lba: u32,
    pub audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscToc {
    pub tracks: Vec<TocTrack>,
    pub leadout: u32,
}

impl DiscToc {
    /// The audio session as disc IDs see it: on an Enhanced CD (audio first, a data track
    /// in a second session last) the data track is dropped and the lead-out moved to where
    /// the audio session ends, 11400 sectors before the data track.
    pub fn audio_session(&self) -> DiscToc {
        let n = self.tracks.len();
        if n >= 2 && !self.tracks[n - 1].audio && self.tracks[..n - 1].iter().all(|t| t.audio) {
            return DiscToc {
                tracks: self.tracks[..n - 1].to_vec(),
                leadout: self.tracks[n - 1].lba.saturating_sub(11_400),
            };
        }
        self.clone()
    }

    /// Track lengths in sectors, up to the next track or the lead-out.
    pub fn lengths(&self) -> Vec<u32> {
        let ends = self.tracks.iter().skip(1).map(|t| t.lba).chain([self.leadout]);
        self.tracks.iter().zip(ends).map(|(t, e)| e.saturating_sub(t.lba)).collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MetaError {
    #[error("network: {0}")]
    Network(String),
    #[error("unexpected response: {0}")]
    Parse(String),
}

pub(crate) fn http_get(url: &str) -> Result<Option<Vec<u8>>, MetaError> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).build().into();
    let user_agent = concat!("Bitflare/", env!("CARGO_PKG_VERSION"), " ( ", env!("CARGO_PKG_REPOSITORY"), " )");
    match agent.get(url).header("User-Agent", user_agent).call() {
        Ok(mut r) => r.body_mut().read_to_vec().map(Some).map_err(|e| MetaError::Network(e.to_string())),
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(e) => Err(MetaError::Network(e.to_string())),
    }
}

/// CRC-32 (IEEE), as EAC-style logs print for each track ("copy CRC").
#[derive(Debug, Clone)]
pub struct Crc32 {
    value: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Crc32 { value: 0xFFFF_FFFF }
    }
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC_TABLE: [u32; 256] = crc_table();

impl Crc32 {
    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.value = CRC_TABLE[((self.value ^ b as u32) & 0xFF) as usize] ^ (self.value >> 8);
        }
    }

    pub fn finish(&self) -> u32 {
        !self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_check_value() {
        let mut c = Crc32::default();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xCBF4_3926);
    }

    #[test]
    fn enhanced_cd_drops_the_data_track() {
        let toc = DiscToc {
            tracks: vec![
                TocTrack { number: 1, lba: 0, audio: true },
                TocTrack { number: 2, lba: 20_000, audio: true },
                TocTrack { number: 3, lba: 60_000, audio: false },
            ],
            leadout: 90_000,
        };
        let a = toc.audio_session();
        assert_eq!(a.tracks.len(), 2);
        assert_eq!(a.leadout, 48_600);
        assert_eq!(a.lengths(), vec![20_000, 28_600]);
    }
}
