//! Reads the directory tree of an ISO 9660 volume, preferring its Joliet names.
//!
//! Used to browse image files, and to find the files of the last session when a new
//! session is appended to a multi-session disc.

use std::io::{self, Read, Seek, SeekFrom};

use crate::image::SECTOR;

const BS: usize = SECTOR as usize;
/// Guards against looping directory structures on damaged media.
const MAX_ENTRIES: usize = 1_000_000;

/// Anything that can hand out 2048-byte sectors by absolute address.
pub trait SectorSource {
    fn read_sectors(&mut self, lba: u32, buf: &mut [u8]) -> io::Result<()>;
}

/// A [`SectorSource`] over a seekable stream such as an `.iso` file.
pub struct StreamSource<R>(pub R);

impl<R: Read + Seek> SectorSource for StreamSource<R> {
    fn read_sectors(&mut self, lba: u32, buf: &mut [u8]) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(lba as u64 * SECTOR))?;
        self.0.read_exact(buf)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoEntry {
    /// Path inside the volume, with `/` separators and no leading slash.
    pub path: String,
    pub is_dir: bool,
    /// Bytes; the sum of all extents for multi-extent files.
    pub size: u64,
    /// Every `(start sector, bytes)` extent, in order.
    pub extents: Vec<(u32, u64)>,
}

#[derive(Debug, Clone)]
pub struct IsoVolume {
    pub label: String,
    pub joliet: bool,
    /// Volume space size: the last sector of the volume plus one, counted from sector 0.
    pub volume_sectors: u32,
    pub entries: Vec<IsoEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsKind {
    Iso9660,
    /// UDF without an ISO 9660 bridge (for example images Bitflare builds as UDF 2.50).
    Udf,
    Unknown,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Looks at the volume recognition area starting at `start + 16`.
pub fn detect(src: &mut dyn SectorSource, start: u32) -> io::Result<FsKind> {
    let mut b = vec![0u8; BS];
    let mut udf = false;
    for i in 0..16 {
        if src.read_sectors(start + 16 + i, &mut b).is_err() {
            break;
        }
        match &b[1..6] {
            b"CD001" if b[0] == 1 => return Ok(FsKind::Iso9660),
            b"NSR02" | b"NSR03" => udf = true,
            b"BEA01" | b"TEA01" | b"CD001" => {}
            _ => break,
        }
    }
    Ok(if udf { FsKind::Udf } else { FsKind::Unknown })
}

fn text(b: &[u8], joliet: bool) -> String {
    let s = if joliet {
        let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(b).into_owned()
    };
    s.trim_end_matches([' ', '\0']).to_string()
}

fn display_name(id: &[u8], joliet: bool, is_dir: bool) -> String {
    let mut s = text(id, joliet);
    if !is_dir {
        if let Some(i) = s.rfind(';') {
            s.truncate(i);
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

/// Reads the volume whose descriptors start at sector `start + 16`.
pub fn read_volume(src: &mut dyn SectorSource, start: u32) -> io::Result<IsoVolume> {
    let mut b = vec![0u8; BS];
    let mut primary = None;
    let mut joliet = None;
    for i in 0..32 {
        src.read_sectors(start + 16 + i, &mut b)?;
        if &b[1..6] != b"CD001" {
            return Err(bad("not an ISO 9660 volume"));
        }
        match b[0] {
            1 if primary.is_none() => primary = Some(b.clone()),
            2 if matches!(&b[88..91], b"%/@" | b"%/C" | b"%/E") => joliet = Some(b.clone()),
            255 => break,
            _ => {}
        }
    }
    let primary = primary.ok_or_else(|| bad("no primary volume descriptor"))?;
    let is_joliet = joliet.is_some();
    let vd = joliet.unwrap_or_else(|| primary.clone());
    let root = &vd[156..190];
    let mut vol = IsoVolume {
        label: text(&vd[40..72], is_joliet),
        joliet: is_joliet,
        volume_sectors: le32(&primary[80..84]),
        entries: Vec::new(),
    };
    let mut stack = vec![(String::new(), le32(&root[2..6]), le32(&root[10..14]))];
    let mut visited = std::collections::HashSet::new();
    while let Some((prefix, lba, len)) = stack.pop() {
        if !visited.insert(lba) {
            continue;
        }
        let mut data = vec![0u8; (len as usize).div_ceil(BS) * BS];
        src.read_sectors(lba, &mut data)?;
        let mut at = 0;
        let mut pending: Option<IsoEntry> = None;
        while at < len as usize {
            let n = data[at] as usize;
            if n == 0 {
                at = (at / BS + 1) * BS;
                continue;
            }
            if at + n > data.len() || n < 34 {
                return Err(bad("damaged directory record"));
            }
            let r = &data[at..at + n];
            at += n;
            let id_len = r[32] as usize;
            let id = &r[33..(33 + id_len).min(n)];
            if id == [0] || id == [1] {
                continue;
            }
            let flags = r[25];
            let is_dir = flags & 0x02 != 0;
            let (extent, size) = (le32(&r[2..6]), le32(&r[10..14]) as u64);
            let entry = match pending.take() {
                Some(mut e) => {
                    e.size += size;
                    e.extents.push((extent, size));
                    e
                }
                None => {
                    let name = display_name(id, is_joliet, is_dir);
                    IsoEntry {
                        path: if prefix.is_empty() { name } else { format!("{prefix}/{name}") },
                        is_dir,
                        size,
                        extents: vec![(extent, size)],
                    }
                }
            };
            if flags & 0x80 != 0 {
                pending = Some(entry);
                continue;
            }
            if is_dir {
                stack.push((entry.path.clone(), extent, size as u32));
            }
            vol.entries.push(entry);
            if vol.entries.len() > MAX_ENTRIES {
                return Err(bad("too many directory entries"));
            }
        }
    }
    vol.entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(vol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iso9660::{IsoOptions, build};
    use std::time::{Duration, UNIX_EPOCH};

    struct Mem(Vec<u8>);
    impl SectorSource for Mem {
        fn read_sectors(&mut self, lba: u32, buf: &mut [u8]) -> io::Result<()> {
            let at = lba as usize * BS;
            let src = self.0.get(at..at + buf.len()).ok_or_else(|| bad("past the end"))?;
            buf.copy_from_slice(src);
            Ok(())
        }
    }

    fn sample_tree(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bc-fs-iso-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Photos/Summer Trip")).unwrap();
        std::fs::write(d.join("Photos/Summer Trip/Strand am Meer – Tag 1.jpg"), vec![7u8; 5000]).unwrap();
        std::fs::write(d.join("Photos/readme.txt"), b"hello").unwrap();
        std::fs::write(d.join("Photos/README.TXT.bak"), b"").unwrap();
        d
    }

    #[test]
    fn round_trip_through_reader() {
        let d = sample_tree("rt");
        let mut opts = IsoOptions::new("My Backup");
        opts.recorded = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let img = build(&[d.join("Photos")], &opts).unwrap();
        let mut bytes = Vec::new();
        img.reader().read_to_end(&mut bytes).unwrap();
        let mut mem = Mem(bytes);
        assert_eq!(detect(&mut mem, 0).unwrap(), FsKind::Iso9660);

        let vol = read_volume(&mut mem, 0).unwrap();
        assert!(vol.joliet);
        assert_eq!(vol.label, "My Backup");
        assert_eq!(vol.volume_sectors as u64, img.sectors());
        let paths: Vec<_> = vol.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "Photos",
                "Photos/README.TXT.bak",
                "Photos/Summer Trip",
                "Photos/Summer Trip/Strand am Meer – Tag 1.jpg",
                "Photos/readme.txt",
            ]
        );
        let jpg = vol.entries.iter().find(|e| e.path.ends_with(".jpg")).unwrap();
        assert_eq!(jpg.size, 5000);
        let mut data = vec![0u8; BS * 3];
        mem.read_sectors(jpg.extents[0].0, &mut data).unwrap();
        assert!(data[..5000].iter().all(|&b| b == 7));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn primary_tree_is_valid_without_joliet() {
        let d = sample_tree("primary");
        let img = build(&[d.join("Photos")], &IsoOptions::new("x")).unwrap();
        let mut bytes = Vec::new();
        img.reader().read_to_end(&mut bytes).unwrap();
        // Hide the Joliet descriptor so the reader falls back to the primary names.
        bytes[17 * BS] = 0xFF;
        bytes[17 * BS..17 * BS + 7].copy_from_slice(b"\xFFCD001\x01");
        let vol = read_volume(&mut Mem(bytes), 0).unwrap();
        assert!(!vol.joliet);
        let paths: Vec<_> = vol.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"PHOTOS/SUMMER_TRIP/STRAND_AM_MEER___TAG_1.JPG"), "{paths:?}");
        assert!(paths.contains(&"PHOTOS/README.TXT"));
        assert!(paths.contains(&"PHOTOS/README_TXT.BAK"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn appended_session_keeps_previous_files() {
        let d = sample_tree("multi");
        let first = build(&[d.join("Photos")], &IsoOptions::new("S1")).unwrap();
        let mut disc = Vec::new();
        first.reader().read_to_end(&mut disc).unwrap();
        let old = read_volume(&mut Mem(disc.clone()), 0).unwrap();

        // Session 2 adds a file to an existing folder and replaces readme.txt.
        let add = d.join("add");
        std::fs::create_dir_all(add.join("Photos")).unwrap();
        std::fs::write(add.join("Photos/new.txt"), b"second session").unwrap();
        std::fs::write(add.join("Photos/readme.txt"), b"replaced").unwrap();
        let start = (disc.len() / BS) as u32 + 300;
        let mut opts = IsoOptions::new("S2");
        opts.start_lba = start;
        opts.previous = old.entries.clone();
        let second = build(&[add.join("Photos")], &opts).unwrap();
        assert_eq!(second.start_lba, start);
        disc.resize(start as usize * BS, 0);
        second.reader().read_to_end(&mut disc).unwrap();

        let mut mem = Mem(disc);
        let vol = read_volume(&mut mem, start).unwrap();
        let read = |mem: &mut Mem, path: &str| {
            let e = vol.entries.iter().find(|e| e.path == path).unwrap_or_else(|| panic!("{path} missing"));
            let mut b = vec![0u8; (e.size as usize).div_ceil(BS) * BS];
            mem.read_sectors(e.extents[0].0, &mut b).unwrap();
            b[..e.size as usize].to_vec()
        };
        assert_eq!(read(&mut mem, "Photos/new.txt"), b"second session");
        assert_eq!(read(&mut mem, "Photos/readme.txt"), b"replaced");
        assert_eq!(read(&mut mem, "Photos/Summer Trip/Strand am Meer – Tag 1.jpg"), vec![7u8; 5000]);
        assert_eq!(vol.entries.iter().filter(|e| e.path.ends_with("readme.txt")).count(), 1);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn appended_session_starts_at_offset() {
        let d = sample_tree("offset");
        let mut opts = IsoOptions::new("S2");
        opts.start_lba = 1000;
        let img = build(&[d.join("Photos")], &opts).unwrap();
        let mut bytes = vec![0u8; 1000 * BS];
        img.reader().read_to_end(&mut bytes).unwrap();
        let mut mem = Mem(bytes);
        let vol = read_volume(&mut mem, 1000).unwrap();
        assert_eq!(vol.volume_sectors as u64, 1000 + img.sectors());
        let txt = vol.entries.iter().find(|e| e.path == "Photos/readme.txt").unwrap();
        let mut data = vec![0u8; BS];
        mem.read_sectors(txt.extents[0].0, &mut data).unwrap();
        assert_eq!(&data[..5], b"hello");
        std::fs::remove_dir_all(d).unwrap();
    }
}
