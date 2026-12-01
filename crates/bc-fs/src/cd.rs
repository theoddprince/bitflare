//! Layout of a CD written disc-at-once: audio tracks (2352-byte sectors) and data tracks
//! (2048-byte Mode 1 user data), each with its pregap, streamed from files on demand.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

/// Sectors of the mandatory pregap before track 1 (2 seconds).
pub const FIRST_PREGAP: u32 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    /// Mode 1 data; the host sends 2048 bytes per sector and the drive adds the headers.
    Data,
}

impl TrackKind {
    pub fn sector_bytes(self) -> usize {
        match self {
            TrackKind::Audio => 2352,
            TrackKind::Data => 2048,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawChunk {
    /// Silence or zeroed sectors.
    Zero(u64),
    /// `sectors` sectors read from a file: sector `i` takes the track's sector size in bytes
    /// from `offset + i * stride + skip`. Bytes past the end of the file read as zero, so a
    /// PCM file need not be a whole number of sectors long.
    File { path: PathBuf, offset: u64, stride: u64, skip: u64, sectors: u64 },
}

impl RawChunk {
    pub fn sectors(&self) -> u64 {
        match self {
            RawChunk::Zero(n) => *n,
            RawChunk::File { sectors, .. } => *sectors,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdTrack {
    pub kind: TrackKind,
    /// Sectors of zeros/silence before index 1.
    pub pregap: u32,
    pub body: Vec<RawChunk>,
    pub isrc: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
}

impl CdTrack {
    pub fn body_sectors(&self) -> u64 {
        self.body.iter().map(RawChunk::sectors).sum()
    }

    pub fn sectors(&self) -> u64 {
        self.pregap as u64 + self.body_sectors()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CdLayout {
    pub tracks: Vec<CdTrack>,
    pub title: Option<String>,
    pub performer: Option<String>,
}

impl CdLayout {
    /// Enforces the Red Book minimums: a 2-second pregap before track 1, and before any
    /// track whose type differs from the previous one.
    pub fn normalize(&mut self) {
        let mut prev = None;
        for t in &mut self.tracks {
            if prev.is_none() || prev != Some(t.kind) {
                t.pregap = t.pregap.max(FIRST_PREGAP);
            }
            prev = Some(t.kind);
        }
    }

    /// Sectors from the start of track 1's pregap (LBA -150) to the lead-out.
    pub fn sectors(&self) -> u64 {
        self.tracks.iter().map(CdTrack::sectors).sum()
    }

    /// Sectors counted from LBA 0, as compared with a blank disc's free space.
    pub fn sectors_from_zero(&self) -> u64 {
        self.sectors().saturating_sub(FIRST_PREGAP as u64)
    }

    pub fn audio_seconds(&self) -> f64 {
        self.sectors_from_zero() as f64 / 75.0
    }

    pub fn bytes(&self) -> u64 {
        self.tracks.iter().map(|t| t.body_sectors() * t.kind.sector_bytes() as u64).sum()
    }

    /// Absolute LBA where each track's pregap starts, plus the lead-out LBA.
    pub fn positions(&self) -> (Vec<i64>, i64) {
        let mut at = -(FIRST_PREGAP as i64);
        let mut starts = Vec::new();
        for t in &self.tracks {
            starts.push(at);
            at += t.sectors() as i64;
        }
        (starts, at)
    }

    /// Streams one track, pregap included, as raw sectors of its kind's size.
    pub fn track_reader(&self, index: usize) -> TrackReader<'_> {
        let t = &self.tracks[index];
        TrackReader {
            track: t,
            pregap_left: t.pregap as u64,
            chunk: 0,
            sector: 0,
            file: None,
        }
    }

    /// The user data of every track body, one after another (for checksums).
    pub fn reader(&self) -> impl Read + '_ {
        BodyReader { layout: self, track: 0, inner: None }
    }
}

pub struct TrackReader<'a> {
    track: &'a CdTrack,
    pregap_left: u64,
    chunk: usize,
    sector: u64,
    file: Option<File>,
}

impl TrackReader<'_> {
    pub fn sector_bytes(&self) -> usize {
        self.track.kind.sector_bytes()
    }

    /// Fills `buf` with whole sectors; returns how many were produced (0 at the end).
    pub fn read_sectors(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.sector_bytes();
        let want = buf.len() / size;
        let mut n = 0;
        while n < want {
            let out = &mut buf[n * size..(n + 1) * size];
            if self.pregap_left > 0 {
                out.fill(0);
                self.pregap_left -= 1;
                n += 1;
                continue;
            }
            let Some(chunk) = self.track.body.get(self.chunk) else { break };
            if self.sector >= chunk.sectors() {
                self.chunk += 1;
                self.sector = 0;
                self.file = None;
                continue;
            }
            match chunk {
                RawChunk::Zero(_) => out.fill(0),
                RawChunk::File { path, offset, stride, skip, .. } => {
                    if self.file.is_none() {
                        self.file = Some(File::open(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?);
                    }
                    let f = self.file.as_mut().expect("opened above");
                    f.seek(SeekFrom::Start(offset + self.sector * stride + skip))?;
                    let mut got = 0;
                    while got < size {
                        let r = f.read(&mut out[got..])?;
                        if r == 0 {
                            break;
                        }
                        got += r;
                    }
                    out[got..].fill(0);
                }
            }
            self.sector += 1;
            n += 1;
        }
        Ok(n)
    }
}

struct BodyReader<'a> {
    layout: &'a CdLayout,
    track: usize,
    inner: Option<(TrackReader<'a>, Vec<u8>, usize)>,
}

impl Read for BodyReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.inner.is_none() {
                if self.track >= self.layout.tracks.len() {
                    return Ok(0);
                }
                let mut r = self.layout.track_reader(self.track);
                r.pregap_left = 0;
                self.inner = Some((r, Vec::new(), 0));
            }
            let (r, buf, pos) = self.inner.as_mut().expect("set above");
            if *pos >= buf.len() {
                buf.resize(r.sector_bytes() * 16, 0);
                let n = r.read_sectors(buf)?;
                if n == 0 {
                    self.inner = None;
                    self.track += 1;
                    continue;
                }
                buf.truncate(n * r.sector_bytes());
                *pos = 0;
            }
            let take = out.len().min(buf.len() - *pos);
            out[..take].copy_from_slice(&buf[*pos..*pos + take]);
            *pos += take;
            return Ok(take);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(pregap: u32, sectors: u64) -> CdTrack {
        CdTrack {
            kind: TrackKind::Audio,
            pregap,
            body: vec![RawChunk::Zero(sectors)],
            isrc: None,
            title: None,
            performer: None,
        }
    }

    #[test]
    fn normalize_adds_required_pregaps() {
        let mut data = audio(0, 10);
        data.kind = TrackKind::Data;
        let mut l = CdLayout { tracks: vec![data, audio(0, 10), audio(0, 10)], ..Default::default() };
        l.normalize();
        let gaps: Vec<_> = l.tracks.iter().map(|t| t.pregap).collect();
        assert_eq!(gaps, [150, 150, 0]);
        let (starts, lead_out) = l.positions();
        assert_eq!(starts, [-150, 10, 170]);
        assert_eq!(lead_out, 180);
        assert_eq!(l.sectors_from_zero(), 180);
    }

    #[test]
    fn short_pcm_file_is_padded_with_silence() {
        let d = std::env::temp_dir().join(format!("bc-fs-cd-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("t.pcm");
        std::fs::write(&p, vec![9u8; 3000]).unwrap();
        let t = CdTrack {
            body: vec![RawChunk::File { path: p, offset: 0, stride: 2352, skip: 0, sectors: 2 }],
            ..audio(1, 0)
        };
        let l = CdLayout { tracks: vec![t], ..Default::default() };
        let mut r = l.track_reader(0);
        let mut buf = vec![1u8; 2352 * 4];
        assert_eq!(r.read_sectors(&mut buf).unwrap(), 3);
        assert!(buf[..2352].iter().all(|&b| b == 0));
        assert!(buf[2352..2352 + 3000].iter().all(|&b| b == 9));
        assert!(buf[2352 + 3000..3 * 2352].iter().all(|&b| b == 0));
        let mut body = Vec::new();
        l.reader().read_to_end(&mut body).unwrap();
        assert_eq!(body.len(), 2 * 2352);
        std::fs::remove_dir_all(d).unwrap();
    }
}
