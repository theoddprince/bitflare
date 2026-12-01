//! ISO 9660 + Joliet image builder: the most widely readable data disc file system, and
//! the one CDs need.
//!
//! Every file gets two names: a primary ISO 9660 name (uppercase, up to 30 characters,
//! readable by any system ever made) and a Joliet name (Unicode, up to 64 characters,
//! what Windows, macOS and Linux actually show). Both directory trees point at the same
//! file data. Files of 4 GiB and more are stored as several extents (ISO 9660 level 3).
//!
//! Layout, in sectors from `start_lba`:
//!
//! ```text
//! 0-15    system area (zero)
//! 16      primary volume descriptor
//! 17      Joliet supplementary volume descriptor
//! 18      volume descriptor set terminator
//! 19...   path tables (primary L, primary M, Joliet L, Joliet M)
//!         primary directories, Joliet directories
//!         file data
//! ```

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

use crate::image::{Chunk, Image, SECTOR};
use crate::iso_read::IsoEntry;

const BS: usize = SECTOR as usize;
/// Largest single extent: 4 GiB minus one sector, so it stays sector aligned.
const MAX_EXTENT: u64 = 0xFFFF_F800;
const PRIMARY_MAX: usize = 30;
const JOLIET_MAX: usize = 64;

#[derive(Debug, Clone)]
pub struct IsoOptions {
    pub volume_label: String,
    pub recorded: SystemTime,
    /// Sector the volume starts at: 0 for a new disc, the next writable address when a
    /// session is appended to a multi-session disc.
    pub start_lba: u32,
    /// Files and folders of the disc's previous session, carried into the new one so they
    /// stay visible. Their data is not rewritten. A new item with the same name replaces an
    /// old file; folders with the same name are merged.
    pub previous: Vec<IsoEntry>,
}

impl IsoOptions {
    pub fn new(label: &str) -> Self {
        IsoOptions {
            volume_label: label.to_string(),
            recorded: SystemTime::now(),
            start_lba: 0,
            previous: Vec::new(),
        }
    }
}

struct Node {
    name: String,
    path: Option<PathBuf>,
    is_dir: bool,
    len: u64,
    mtime: SystemTime,
    children: Vec<usize>,
    /// Encoded identifiers (without the record padding), per tree.
    id: [Vec<u8>; 2],
    /// Children sorted for each tree.
    sorted: [Vec<usize>; 2],
    dir_lba: [u32; 2],
    dir_size: [u32; 2],
    data_lba: u32,
    /// Extents already on the disc, for files imported from the previous session.
    existing: Option<Vec<(u32, u64)>>,
}

const PRIMARY: usize = 0;
const JOLIET: usize = 1;

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    fn new(recorded: SystemTime) -> Tree {
        Tree {
            nodes: vec![Node {
                name: String::new(),
                path: None,
                is_dir: true,
                len: 0,
                mtime: recorded,
                children: Vec::new(),
                id: [vec![0], vec![0]],
                sorted: [Vec::new(), Vec::new()],
                dir_lba: [0; 2],
                dir_size: [0; 2],
                data_lba: 0,
                existing: None,
            }],
        }
    }

    fn push(&mut self, parent: usize, name: String, is_dir: bool, len: u64, mtime: SystemTime) -> usize {
        self.nodes.push(Node {
            name,
            path: None,
            is_dir,
            len,
            mtime,
            children: Vec::new(),
            id: [Vec::new(), Vec::new()],
            sorted: [Vec::new(), Vec::new()],
            dir_lba: [0; 2],
            dir_size: [0; 2],
            data_lba: 0,
            existing: None,
        });
        let idx = self.nodes.len() - 1;
        self.nodes[parent].children.push(idx);
        idx
    }

    /// Recreates the previous session's tree. Entries are sorted, so parents come first.
    fn import(&mut self, entries: &[IsoEntry], mtime: SystemTime) {
        let mut dirs: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for e in entries {
            let (parent_path, name) = match e.path.rfind('/') {
                Some(i) => (&e.path[..i], &e.path[i + 1..]),
                None => ("", e.path.as_str()),
            };
            let parent = if parent_path.is_empty() { 0 } else { dirs.get(parent_path).copied().unwrap_or(0) };
            let idx = self.push(parent, name.to_string(), e.is_dir, e.size, mtime);
            if e.is_dir {
                dirs.insert(e.path.as_str(), idx);
            } else {
                self.nodes[idx].existing = Some(e.extents.clone());
            }
        }
    }

    fn add(&mut self, parent: usize, path: &Path, name: String) -> io::Result<()> {
        let meta = fs::metadata(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
        if let Some(pos) = self.nodes[parent].children.iter().position(|&c| self.nodes[c].name == name) {
            let old = self.nodes[parent].children[pos];
            let imported_dir = self.nodes[old].path.is_none() && self.nodes[old].is_dir;
            let imported_file = self.nodes[old].existing.is_some();
            if imported_dir && meta.is_dir() {
                return self.add_children(old, path);
            } else if imported_file || imported_dir {
                self.nodes[parent].children.remove(pos);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("two items would be named \"{name}\" in the same folder on the disc"),
                ));
            }
        }
        let idx = self.nodes.len();
        self.nodes.push(Node {
            name,
            path: Some(path.to_path_buf()),
            is_dir: meta.is_dir(),
            len: if meta.is_dir() { 0 } else { meta.len() },
            mtime: meta.modified().unwrap_or(UNIX_EPOCH),
            children: Vec::new(),
            id: [Vec::new(), Vec::new()],
            sorted: [Vec::new(), Vec::new()],
            dir_lba: [0; 2],
            dir_size: [0; 2],
            data_lba: 0,
            existing: None,
        });
        self.nodes[parent].children.push(idx);
        if meta.is_dir() {
            self.add_children(idx, path)?;
        }
        Ok(())
    }

    fn add_children(&mut self, dir: usize, path: &Path) -> io::Result<()> {
        let mut entries: Vec<_> = fs::read_dir(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?
            .collect::<io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            self.add(dir, &p, e.file_name().to_string_lossy().into_owned())?;
        }
        Ok(())
    }
}

/// Splits "name.ext" into stem and extension (a leading dot is part of the stem).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

fn d_chars(s: &str) -> String {
    s.chars()
        .map(|c| c.to_ascii_uppercase())
        .map(|c| if c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' { c } else { '_' })
        .collect()
}

/// Primary ISO 9660 identifier: `STEM.EXT;1` for files, `STEM` for directories.
fn primary_name(name: &str, is_dir: bool, n: usize) -> String {
    let suffix = if n == 0 { String::new() } else { format!("~{n}") };
    if is_dir {
        let stem = d_chars(name);
        let keep = PRIMARY_MAX.min(31) - suffix.len();
        return format!("{}{suffix}", &stem[..stem.len().min(keep)]);
    }
    let (stem, ext) = split_ext(name);
    let ext = d_chars(ext);
    let ext = &ext[..ext.len().min(8)];
    let stem = d_chars(stem);
    let keep = PRIMARY_MAX - suffix.len() - ext.len() - 1;
    format!("{}{suffix}.{ext}", &stem[..stem.len().min(keep)])
}

fn joliet_chars(s: &str) -> Vec<u16> {
    s.encode_utf16()
        .map(|u| match u {
            0..=0x1F | 0x2A | 0x2F | 0x3A | 0x3B | 0x3F | 0x5C => 0x5F,
            0xD800..=0xDFFF => 0x5F,
            u => u,
        })
        .collect()
}

/// Joliet identifier (UCS-2), shortened to 64 characters keeping the extension.
fn joliet_name(name: &str, is_dir: bool, n: usize) -> Vec<u16> {
    let suffix: Vec<u16> = if n == 0 { vec![] } else { format!("~{n}").encode_utf16().collect() };
    let (stem, ext) = if is_dir { (name, "") } else { split_ext(name) };
    let stem = joliet_chars(stem);
    let ext = joliet_chars(ext);
    let ext_len = if ext.is_empty() { 0 } else { ext.len().min(16) + 1 };
    let keep = JOLIET_MAX - suffix.len() - ext_len;
    let mut out: Vec<u16> = stem[..stem.len().min(keep)].to_vec();
    out.extend(&suffix);
    if !ext.is_empty() {
        out.push(b'.' as u16);
        out.extend(&ext[..ext.len().min(16)]);
    }
    out
}

fn ucs2(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_be_bytes()).collect()
}

/// Gives every child of `dir` a unique identifier in both trees and sorts them.
fn name_children(t: &mut Tree, dir: usize) {
    let kids = t.nodes[dir].children.clone();
    let mut seen: [HashSet<Vec<u8>>; 2] = [HashSet::new(), HashSet::new()];
    for &k in &kids {
        let (name, is_dir) = (t.nodes[k].name.clone(), t.nodes[k].is_dir);
        let mut n = 0;
        let primary = loop {
            let id = primary_name(&name, is_dir, n);
            let mut key = id.clone().into_bytes();
            if !is_dir {
                key.extend(b";1");
            }
            if seen[PRIMARY].insert(key.clone()) {
                break key;
            }
            n += 1;
        };
        let mut n = 0;
        let joliet = loop {
            let mut units = joliet_name(&name, is_dir, n);
            if !is_dir {
                units.extend(";1".encode_utf16());
            }
            let key = ucs2(&units);
            // Compare case-insensitively: Windows would treat "A" and "a" as the same file.
            let folded = ucs2(&joliet_name(&name.to_lowercase(), is_dir, n));
            if seen[JOLIET].insert(folded) {
                break key;
            }
            n += 1;
        };
        t.nodes[k].id = [primary, joliet];
    }
    for tree in [PRIMARY, JOLIET] {
        let mut sorted = kids.clone();
        sorted.sort_by(|&a, &b| t.nodes[a].id[tree].cmp(&t.nodes[b].id[tree]));
        t.nodes[dir].sorted[tree] = sorted;
    }
    for k in kids {
        if t.nodes[k].is_dir {
            name_children(t, k);
        }
    }
}

fn record_len(id_len: usize) -> usize {
    let n = 33 + id_len;
    n + (n & 1)
}

/// Extents a file of `len` bytes is split into.
fn extents(len: u64) -> Vec<u64> {
    if len == 0 {
        return vec![0];
    }
    let mut v = Vec::new();
    let mut left = len;
    while left > 0 {
        let n = left.min(MAX_EXTENT);
        v.push(n);
        left -= n;
    }
    v
}

/// Size of a directory's extent: records never straddle a sector boundary.
fn dir_size(t: &Tree, dir: usize, tree: usize) -> u32 {
    let mut used = 2 * record_len(1);
    let mut sectors = 1;
    for &k in &t.nodes[dir].sorted[tree] {
        let n = &t.nodes[k];
        let count = match &n.existing {
            Some(ext) => ext.len(),
            None if n.is_dir => 1,
            None => extents(n.len).len(),
        };
        for _ in 0..count {
            let r = record_len(n.id[tree].len());
            if used + r > BS * sectors {
                used = BS * sectors;
                sectors += 1;
            }
            used += r;
        }
    }
    (sectors * BS) as u32
}

fn both16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    b[at + 2..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn both32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    b[at + 4..at + 8].copy_from_slice(&v.to_be_bytes());
}

fn civil(t: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, sod / 3600, sod % 3600 / 60, sod % 60)
}

/// 7-byte directory record date, UTC.
fn record_date(b: &mut [u8], t: SystemTime) {
    let (y, mo, d, h, mi, s) = civil(t);
    b[0] = (y - 1900).clamp(0, 255) as u8;
    b[1] = mo as u8;
    b[2] = d as u8;
    b[3] = h as u8;
    b[4] = mi as u8;
    b[5] = s as u8;
    b[6] = 0;
}

/// 17-byte volume descriptor date, UTC.
fn volume_date(b: &mut [u8], t: Option<SystemTime>) {
    match t {
        Some(t) => {
            let (y, mo, d, h, mi, s) = civil(t);
            b[..16].copy_from_slice(format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{s:02}00").as_bytes());
        }
        None => b[..16].fill(b'0'),
    }
    b[16] = 0;
}

#[allow(clippy::too_many_arguments)]
fn write_record(out: &mut [u8], id: &[u8], lba: u32, len: u32, mtime: SystemTime, dir: bool, more: bool) -> usize {
    let n = record_len(id.len());
    out[..n].fill(0);
    out[0] = n as u8;
    both32(out, 2, lba);
    both32(out, 10, len);
    record_date(&mut out[18..25], mtime);
    out[25] = (if dir { 0x02 } else { 0 }) | (if more { 0x80 } else { 0 });
    both16(out, 28, 1);
    out[32] = id.len() as u8;
    out[33..33 + id.len()].copy_from_slice(id);
    n
}

fn write_dir(t: &Tree, dir: usize, tree: usize, out: &mut [u8]) {
    let me = &t.nodes[dir];
    let parent = if dir == 0 { 0 } else { parent_of(t, dir) };
    let p = &t.nodes[parent];
    let mut at = write_record(out, &[0], me.dir_lba[tree], me.dir_size[tree], me.mtime, true, false);
    at += write_record(&mut out[at..], &[1], p.dir_lba[tree], p.dir_size[tree], p.mtime, true, false);
    for &k in &me.sorted[tree] {
        let n = &t.nodes[k];
        let parts: Vec<(u32, u64)> = match &n.existing {
            Some(ext) => ext.clone(),
            None if n.is_dir => vec![(n.dir_lba[tree], n.dir_size[tree] as u64)],
            None => {
                let mut lba = n.data_lba;
                extents(n.len)
                    .into_iter()
                    .map(|len| {
                        let at = lba;
                        lba += (len / SECTOR) as u32;
                        (at, len)
                    })
                    .collect()
            }
        };
        for (i, &(lba, len)) in parts.iter().enumerate() {
            let r = record_len(n.id[tree].len());
            if at % BS + r > BS {
                at = at.div_ceil(BS) * BS;
            }
            let more = i + 1 < parts.len();
            at += write_record(&mut out[at..], &n.id[tree], if len == 0 { 0 } else { lba }, len as u32, n.mtime, n.is_dir, more);
        }
    }
}

fn parent_of(t: &Tree, child: usize) -> usize {
    t.nodes.iter().position(|n| n.children.contains(&child)).unwrap_or(0)
}

/// Directories in path table order: by level, then parent number, then name.
fn path_order(t: &Tree, tree: usize) -> Vec<(usize, u16)> {
    let mut order = vec![(0usize, 1u16)];
    let mut i = 0;
    while i < order.len() {
        let (dir, _) = order[i];
        let number = (i + 1) as u16;
        for &k in &t.nodes[dir].sorted[tree] {
            if t.nodes[k].is_dir {
                order.push((k, number));
            }
        }
        i += 1;
    }
    order
}

fn path_table(t: &Tree, tree: usize, big_endian: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (dir, parent) in path_order(t, tree) {
        let id = &t.nodes[dir].id[tree];
        out.push(id.len() as u8);
        out.push(0);
        let lba = t.nodes[dir].dir_lba[tree];
        out.extend(if big_endian { lba.to_be_bytes() } else { lba.to_le_bytes() });
        out.extend(if big_endian { parent.to_be_bytes() } else { parent.to_le_bytes() });
        out.extend(id);
        if id.len() % 2 == 1 {
            out.push(0);
        }
    }
    out
}

fn a_string(b: &mut [u8], s: &str) {
    b.fill(b' ');
    let s = d_chars(s);
    let n = s.len().min(b.len());
    b[..n].copy_from_slice(&s.as_bytes()[..n]);
}

fn ucs2_string(b: &mut [u8], s: &str) {
    // Some fields have an odd length; their last byte stays zero.
    b.fill(0);
    for c in b.as_chunks_mut::<2>().0 {
        c.copy_from_slice(&[0, b' ']);
    }
    let units = ucs2(&joliet_chars(s));
    let n = units.len().min(b.len() & !1);
    b[..n].copy_from_slice(&units[..n]);
}

struct VdInfo {
    total: u32,
    pt_size: u32,
    pt_l: u32,
    pt_m: u32,
}

fn write_vd(b: &mut [u8], t: &Tree, tree: usize, opts: &IsoOptions, info: &VdInfo) {
    let joliet = tree == JOLIET;
    b[0] = if joliet { 2 } else { 1 };
    b[1..6].copy_from_slice(b"CD001");
    b[6] = 1;
    let text = |b: &mut [u8], s: &str| if joliet { ucs2_string(b, s) } else { a_string(b, s) };
    text(&mut b[8..40], "");
    text(&mut b[40..72], &opts.volume_label);
    both32(b, 80, info.total);
    if joliet {
        b[88..91].copy_from_slice(b"%/E");
    }
    both16(b, 120, 1);
    both16(b, 124, 1);
    both16(b, 128, SECTOR as u16);
    both32(b, 132, info.pt_size);
    b[140..144].copy_from_slice(&info.pt_l.to_le_bytes());
    b[148..152].copy_from_slice(&info.pt_m.to_be_bytes());
    let root = &t.nodes[0];
    write_record(&mut b[156..190], &[0], root.dir_lba[tree], root.dir_size[tree], root.mtime, true, false);
    for (at, len) in [(190, 128), (318, 128), (446, 128)] {
        text(&mut b[at..at + len], "");
    }
    text(&mut b[574..702], "BITFLARE");
    for (at, len) in [(702, 37), (739, 37), (776, 37)] {
        text(&mut b[at..at + len], "");
    }
    volume_date(&mut b[813..830], Some(opts.recorded));
    volume_date(&mut b[830..847], Some(opts.recorded));
    volume_date(&mut b[847..864], None);
    volume_date(&mut b[864..881], None);
    b[881] = 1;
}

/// Lays out `sources` (files and folders, kept with their structure) as an ISO 9660 +
/// Joliet volume.
pub fn build(sources: &[PathBuf], opts: &IsoOptions) -> io::Result<Image> {
    let mut t = Tree::new(opts.recorded);
    t.import(&opts.previous, opts.recorded);
    for src in sources {
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| invalid(format!("{} has no file name", src.display())))?;
        t.add(0, src, name)?;
    }
    name_children(&mut t, 0);

    let base = opts.start_lba;
    let pt: Vec<Vec<u8>> = vec![
        path_table(&t, PRIMARY, false),
        path_table(&t, PRIMARY, true),
        path_table(&t, JOLIET, false),
        path_table(&t, JOLIET, true),
    ];
    let mut next = 19u32;
    let mut pt_lba = [0u32; 4];
    for (i, table) in pt.iter().enumerate() {
        pt_lba[i] = base + next;
        next += (table.len() as u64).div_ceil(SECTOR).max(1) as u32;
    }
    for tree in [PRIMARY, JOLIET] {
        for (dir, _) in path_order(&t, tree) {
            let size = dir_size(&t, dir, tree);
            t.nodes[dir].dir_size[tree] = size;
            t.nodes[dir].dir_lba[tree] = base + next;
            next += size / SECTOR as u32;
        }
    }
    let head_sectors = next;
    // File data in primary tree order.
    let mut files = Vec::new();
    let mut stack = vec![0usize];
    while let Some(d) = stack.pop() {
        for &k in t.nodes[d].sorted[PRIMARY].iter().rev() {
            if t.nodes[k].is_dir {
                stack.push(k);
            }
        }
        for &k in &t.nodes[d].sorted[PRIMARY] {
            if !t.nodes[k].is_dir && t.nodes[k].len > 0 && t.nodes[k].existing.is_none() {
                files.push(k);
            }
        }
    }
    for &f in &files {
        t.nodes[f].data_lba = base + next;
        next += t.nodes[f].len.div_ceil(SECTOR) as u32;
    }
    let total = next;

    // Path tables are rebuilt now that directory locations are known.
    let pt: Vec<Vec<u8>> = vec![
        path_table(&t, PRIMARY, false),
        path_table(&t, PRIMARY, true),
        path_table(&t, JOLIET, false),
        path_table(&t, JOLIET, true),
    ];
    let mut head = vec![0u8; head_sectors as usize * BS];
    let sector_of = |lba: u32| (lba - base) as usize * BS;
    for (i, table) in pt.iter().enumerate() {
        let at = sector_of(pt_lba[i]);
        head[at..at + table.len()].copy_from_slice(table);
    }
    for tree in [PRIMARY, JOLIET] {
        let info = VdInfo {
            total: base + total,
            pt_size: pt[tree * 2].len() as u32,
            pt_l: pt_lba[tree * 2],
            pt_m: pt_lba[tree * 2 + 1],
        };
        write_vd(&mut head[(16 + tree) * BS..(17 + tree) * BS], &t, tree, opts, &info);
        for (dir, _) in path_order(&t, tree) {
            let at = sector_of(t.nodes[dir].dir_lba[tree]);
            let size = t.nodes[dir].dir_size[tree] as usize;
            write_dir(&t, dir, tree, &mut head[at..at + size]);
        }
    }
    let term = &mut head[18 * BS..19 * BS];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;

    let mut img = Image::default();
    img.push(Chunk::Data(head));
    img.start_lba = base;
    for &f in &files {
        let n = &t.nodes[f];
        img.push(Chunk::File {
            path: n.path.clone().expect("files have a source path"),
            len: n.len,
        });
    }
    img.files = files.len() as u64;
    img.directories = t.nodes.iter().filter(|n| n.is_dir).count() as u64;
    debug_assert_eq!(img.sectors(), total as u64);
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_names_are_d_characters() {
        assert_eq!(primary_name("My Photo.jpeg", false, 0), "MY_PHOTO.JPEG");
        assert_eq!(primary_name("archive.tar.gz", false, 2), "ARCHIVE_TAR~2.GZ");
        assert_eq!(primary_name("Ordner ä", true, 0), "ORDNER__");
        assert!(primary_name(&"x".repeat(80), false, 0).len() <= PRIMARY_MAX);
    }

    #[test]
    fn joliet_keeps_extension_when_shortening() {
        let long = format!("{}.flac", "a".repeat(100));
        let j = joliet_name(&long, false, 0);
        assert_eq!(j.len(), JOLIET_MAX);
        assert_eq!(String::from_utf16(&j[j.len() - 5..]).unwrap(), ".flac");
        assert_eq!(String::from_utf16(&joliet_name("a:b?.txt", false, 0)).unwrap(), "a_b_.txt");
    }

    #[test]
    fn huge_files_use_several_extents() {
        assert_eq!(extents(0), vec![0]);
        assert_eq!(extents(5 << 30).len(), 2);
        assert_eq!(extents(5 << 30).iter().sum::<u64>(), 5 << 30);
    }
}
