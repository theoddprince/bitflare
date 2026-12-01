//! SHA-256 checksums of images and discs.

use std::io::{self, Read, Write};

use sha2::{Digest, Sha256};

/// A [`Write`] sink that hashes everything written to it.
#[derive(Default, Clone)]
pub struct Sha256Writer(Sha256);

impl Sha256Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn finish_hex(self) -> String {
        self.0.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Hashes a stream, calling `progress(bytes_done)` about every 64 MiB.
/// Returns `None` when `keep_going` turns false.
pub fn sha256_stream(
    mut r: impl Read,
    mut progress: impl FnMut(u64),
    mut keep_going: impl FnMut() -> bool,
) -> io::Result<Option<String>> {
    let mut h = Sha256Writer::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    loop {
        if !keep_going() {
            return Ok(None);
        }
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.write_all(&buf[..n])?;
        let before = done;
        done += n as u64;
        if before >> 26 != done >> 26 {
            progress(done);
        }
    }
    progress(done);
    Ok(Some(h.finish_hex()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digest() {
        let hex = sha256_stream(&b"abc"[..], |_| {}, || true).unwrap().unwrap();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
