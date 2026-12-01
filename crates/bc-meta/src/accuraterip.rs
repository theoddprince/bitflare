//! AccurateRip: a database of checksums from other people's rips of the same CD. A track
//! whose checksum matches entries submitted by others was almost certainly ripped exactly.

use crate::{DiscToc, MetaError, http_get};

/// Samples (stereo frames) per CD sector.
const FRAMES: u32 = 588;
/// Samples skipped at the start of the first track and the end of the last one, where
/// drives' read offsets make the audio unreliable.
const SKIP: u64 = 5 * FRAMES as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscIds {
    pub id1: u32,
    pub id2: u32,
    pub cddb: u32,
    pub tracks: u8,
}

fn digit_sum(mut n: u32) -> u32 {
    let mut s = 0;
    while n > 0 {
        s += n % 10;
        n /= 10;
    }
    s
}

/// Computes the AccurateRip and FreeDB IDs of a disc.
pub fn disc_ids(toc: &DiscToc) -> DiscIds {
    let toc = toc.audio_session();
    let (mut id1, mut id2, mut n) = (0u32, 0u32, 0u32);
    for (i, t) in toc.tracks.iter().enumerate() {
        id1 = id1.wrapping_add(t.lba);
        id2 = id2.wrapping_add(t.lba.max(1).wrapping_mul(i as u32 + 1));
        n += digit_sum((t.lba + 150) / 75);
    }
    let count = toc.tracks.len() as u32;
    id1 = id1.wrapping_add(toc.leadout);
    id2 = id2.wrapping_add(toc.leadout.max(1).wrapping_mul(count + 1));
    let first = toc.tracks.first().map(|t| t.lba).unwrap_or(0);
    let seconds = (toc.leadout + 150) / 75 - (first + 150) / 75;
    DiscIds {
        id1,
        id2,
        cddb: ((n % 0xFF) << 24) | (seconds << 8) | count,
        tracks: count as u8,
    }
}

pub fn url(ids: &DiscIds) -> String {
    format!(
        "http://www.accuraterip.com/accuraterip/{:x}/{:x}/{:x}/dBAR-{:03}-{:08x}-{:08x}-{:08x}.bin",
        ids.id1 & 0xF,
        (ids.id1 >> 4) & 0xF,
        (ids.id1 >> 8) & 0xF,
        ids.tracks,
        ids.id1,
        ids.id2,
        ids.cddb
    )
}

/// Streams a track's samples and computes its AccurateRip v1 and v2 checksums.
#[derive(Debug, Clone)]
pub struct TrackCrc {
    /// 1-based position of the next sample.
    pos: u64,
    first_counted: u64,
    last_counted: u64,
    v1: u32,
    v2: u32,
    partial: Vec<u8>,
}

impl TrackCrc {
    /// `samples` is the track length in stereo frames; `first`/`last` say whether it is the
    /// first or last track of the disc.
    pub fn new(samples: u64, first: bool, last: bool) -> TrackCrc {
        TrackCrc {
            pos: 1,
            first_counted: if first { SKIP } else { 1 },
            last_counted: if last { samples.saturating_sub(SKIP) } else { samples },
            v1: 0,
            v2: 0,
            partial: Vec::new(),
        }
    }

    /// Feeds 16-bit little-endian stereo PCM.
    pub fn update(&mut self, mut pcm: &[u8]) {
        if !self.partial.is_empty() {
            let need = 4 - self.partial.len();
            let take = need.min(pcm.len());
            self.partial.extend_from_slice(&pcm[..take]);
            pcm = &pcm[take..];
            if self.partial.len() < 4 {
                return;
            }
            let s = u32::from_le_bytes([self.partial[0], self.partial[1], self.partial[2], self.partial[3]]);
            self.partial.clear();
            self.add(s);
        }
        let (frames, rest) = pcm.as_chunks::<4>();
        for f in frames {
            self.add(u32::from_le_bytes(*f));
        }
        self.partial.extend_from_slice(rest);
    }

    fn add(&mut self, sample: u32) {
        if self.pos >= self.first_counted && self.pos <= self.last_counted {
            let m = self.pos as u32;
            self.v1 = self.v1.wrapping_add(sample.wrapping_mul(m));
            let p = sample as u64 * m as u64;
            self.v2 = self.v2.wrapping_add((p as u32).wrapping_add((p >> 32) as u32));
        }
        self.pos += 1;
    }

    /// `(v1, v2)` checksums.
    pub fn finish(&self) -> (u32, u32) {
        (self.v1, self.v2)
    }
}

/// One submitted pressing's checksum for a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArEntry {
    pub confidence: u8,
    pub crc: u32,
}

/// Database entries per track (index 0 = track 1), merged over every pressing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArResult {
    pub tracks: Vec<Vec<ArEntry>>,
}

impl ArResult {
    /// Confidence of a match for track `index`, or `None` when neither checksum matches.
    pub fn confidence(&self, index: usize, v1: u32, v2: u32) -> Option<u32> {
        let entries = self.tracks.get(index)?;
        let total: u32 = entries.iter().filter(|e| e.crc == v1 || e.crc == v2).map(|e| e.confidence as u32).sum();
        (total > 0).then_some(total)
    }
}

/// Parses a `dBAR-*.bin` response: one block per pressing, each a 13-byte header and
/// 9 bytes per track (confidence, CRC, and a CRC of frame 450 that Bitflare does not use).
pub fn parse(data: &[u8], tracks: usize) -> Result<ArResult, MetaError> {
    let mut r = ArResult { tracks: vec![Vec::new(); tracks] };
    let mut at = 0;
    while at < data.len() {
        let n = data[at] as usize;
        let block = 13 + 9 * n;
        if at + block > data.len() || n != tracks {
            return Err(MetaError::Parse(format!("AccurateRip block for {n} tracks at byte {at}")));
        }
        for i in 0..n {
            let e = &data[at + 13 + 9 * i..];
            r.tracks[i].push(ArEntry {
                confidence: e[0],
                crc: u32::from_le_bytes([e[1], e[2], e[3], e[4]]),
            });
        }
        at += block;
    }
    Ok(r)
}

/// Asks the AccurateRip database about a disc. `Ok(None)` means the disc is not in it.
pub fn lookup(toc: &DiscToc) -> Result<Option<ArResult>, MetaError> {
    let ids = disc_ids(toc);
    match http_get(&url(&ids))? {
        Some(data) => parse(&data, ids.tracks as usize).map(Some),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TocTrack;

    fn toc() -> DiscToc {
        DiscToc {
            tracks: vec![TocTrack { number: 1, lba: 0, audio: true }, TocTrack { number: 2, lba: 15_000, audio: true }],
            leadout: 30_000,
        }
    }

    #[test]
    fn ids_and_url() {
        let ids = disc_ids(&toc());
        assert_eq!(ids.id1, 45_000);
        assert_eq!(ids.id2, 1 + 15_000 * 2 + 30_000 * 3);
        // digit sums of 2 s and 202 s = 2 + 4; length (402 - 2) s = 400 s; 2 tracks.
        assert_eq!(ids.cddb, (6 << 24) | (400 << 8) | 2);
        assert_eq!(url(&ids), "http://www.accuraterip.com/accuraterip/8/c/f/dBAR-002-0000afc8-0001d4c1-06019002.bin");
    }

    #[test]
    fn crc_skips_the_edges_of_the_disc() {
        let samples = 3 * SKIP;
        let pcm: Vec<u8> = (0..samples as u32).flat_map(|i| (i * 7 + 3).to_le_bytes()).collect();
        let reference = |first: bool, last: bool| {
            let (mut v1, mut v2) = (0u32, 0u32);
            for i in 0..samples {
                let m = i + 1;
                if (first && m < SKIP) || (last && m > samples - SKIP) {
                    continue;
                }
                let s = (i as u32) * 7 + 3;
                v1 = v1.wrapping_add(s.wrapping_mul(m as u32));
                let p = s as u64 * m;
                v2 = v2.wrapping_add((p as u32).wrapping_add((p >> 32) as u32));
            }
            (v1, v2)
        };
        for (first, last) in [(true, false), (false, true), (false, false), (true, true)] {
            let mut c = TrackCrc::new(samples, first, last);
            // Odd-sized pieces exercise the partial-frame path.
            for piece in pcm.chunks(1_001) {
                c.update(piece);
            }
            assert_eq!(c.finish(), reference(first, last), "first={first} last={last}");
        }
    }

    #[test]
    fn parses_two_pressings() {
        let mut d = Vec::new();
        for (conf, crc) in [(5u8, 0x1111_1111u32), (2, 0x2222_2222)] {
            d.push(1u8);
            d.extend([0u8; 12]);
            d.push(conf);
            d.extend(crc.to_le_bytes());
            d.extend([0u8; 4]);
        }
        let r = parse(&d, 1).unwrap();
        assert_eq!(r.confidence(0, 0x2222_2222, 0), Some(2));
        assert_eq!(r.confidence(0, 0, 0x1111_1111), Some(5));
        assert_eq!(r.confidence(0, 1, 2), None);
        assert!(parse(&d[..20], 1).is_err());
    }
}
