//! Big-endian bit writer and reader for the BDMV, MPEG-TS and H.264 structures.

/// Writes fields of any bit width, most significant bit first.
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    bytes: Vec<u8>,
    /// Bits already used in the last byte (0 = byte aligned).
    used: u8,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, bits: u32, value: u64) {
        debug_assert!(bits <= 64);
        debug_assert!(bits == 64 || value < (1u64 << bits), "value {value} does not fit {bits} bits");
        for i in (0..bits).rev() {
            let bit = ((value >> i) & 1) as u8;
            if self.used == 0 {
                self.bytes.push(0);
            }
            let last = self.bytes.last_mut().expect("pushed above");
            *last |= bit << (7 - self.used);
            self.used = (self.used + 1) % 8;
        }
    }

    pub fn u8(&mut self, v: u8) {
        self.put(8, v as u64);
    }

    pub fn u16(&mut self, v: u16) {
        self.put(16, v as u64);
    }

    pub fn u32(&mut self, v: u32) {
        self.put(32, v as u64);
    }

    pub fn zeros(&mut self, bits: u32) {
        for _ in 0..bits {
            self.put(1, 0);
        }
    }

    pub fn bytes(&mut self, b: &[u8]) {
        assert!(self.is_aligned(), "byte strings must start on a byte boundary");
        self.bytes.extend_from_slice(b);
    }

    pub fn is_aligned(&self) -> bool {
        self.used == 0
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Overwrites a big-endian u32 at a byte offset (for length fields filled in later).
    pub fn patch_u32(&mut self, at: usize, v: u32) {
        self.bytes[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }

    pub fn patch_u8(&mut self, at: usize, v: u8) {
        self.bytes[at] = v;
    }

    pub fn patch_u16(&mut self, at: usize, v: u16) {
        self.bytes[at..at + 2].copy_from_slice(&v.to_be_bytes());
    }

    /// Unsigned Exp-Golomb code (H.264 ue(v)).
    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let bits = 64 - x.leading_zeros();
        self.zeros(bits - 1);
        self.put(bits, x);
    }

    /// Signed Exp-Golomb code (H.264 se(v)).
    pub fn se(&mut self, v: i32) {
        self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 });
    }

    /// rbsp_trailing_bits: a stop bit, then zeros to the byte boundary.
    pub fn trailing(&mut self) {
        self.put(1, 1);
        while !self.is_aligned() {
            self.put(1, 0);
        }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        assert!(self.is_aligned(), "structure ended in the middle of a byte");
        self.bytes
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }
}

/// Reads fields of any bit width, most significant bit first. Used by the tests to parse the
/// structures back, and by the H.264 slice-header parser.
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    pub fn bit_pos(&self) -> usize {
        self.pos
    }

    pub fn seek_byte(&mut self, at: usize) {
        self.pos = at * 8;
    }

    pub fn remaining(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    pub fn get(&mut self, bits: u32) -> Option<u64> {
        if self.remaining() < bits as usize {
            return None;
        }
        let mut v = 0u64;
        for _ in 0..bits {
            let byte = self.data[self.pos / 8];
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u64;
            self.pos += 1;
        }
        Some(v)
    }

    pub fn skip(&mut self, bits: u32) -> Option<()> {
        self.get(bits).map(|_| ())
    }

    /// Unsigned Exp-Golomb code (H.264 ue(v)).
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.get(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.get(zeros)?;
        Some(((1u64 << zeros) - 1 + rest) as u32)
    }

    /// Signed Exp-Golomb code (H.264 se(v)).
    pub fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { -(k / 2) as i32 })
    }
}

/// Adds H.264 emulation-prevention bytes (00 00 0x -> 00 00 03 0x for x <= 3).
pub fn escape_nal(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// MPEG-2 CRC-32 (polynomial 0x04C11DB7, no reflection), used by PAT/PMT sections.
pub fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04C1_1DB7 } else { crc << 1 };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_odd_widths() {
        let mut w = BitWriter::new();
        w.put(3, 0b101);
        w.put(18, 0x2ABCD);
        w.put(11, 0x5A5);
        w.u16(0xBEEF);
        let b = w.into_bytes();
        let mut r = BitReader::new(&b);
        assert_eq!(r.get(3), Some(0b101));
        assert_eq!(r.get(18), Some(0x2ABCD));
        assert_eq!(r.get(11), Some(0x5A5));
        assert_eq!(r.get(16), Some(0xBEEF));
    }

    #[test]
    fn exp_golomb() {
        // 1 -> 0, 010 -> 1, 011 -> 2, 00100 -> 3
        let mut r = BitReader::new(&[0b1010_0110, 0b0100_0000]);
        assert_eq!((r.ue(), r.ue(), r.ue(), r.ue()), (Some(0), Some(1), Some(2), Some(3)));
        let mut r = BitReader::new(&[0b0100_1100]);
        assert_eq!((r.se(), r.se()), (Some(1), Some(-1)));
    }

    #[test]
    fn exp_golomb_round_trip() {
        let mut w = BitWriter::new();
        for v in [0u32, 1, 2, 3, 7, 8, 8159, 119] {
            w.ue(v);
        }
        for v in [0i32, 1, -1, 5, -26] {
            w.se(v);
        }
        w.trailing();
        let b = w.into_bytes();
        let mut r = BitReader::new(&b);
        for v in [0u32, 1, 2, 3, 7, 8, 8159, 119] {
            assert_eq!(r.ue(), Some(v));
        }
        for v in [0i32, 1, -1, 5, -26] {
            assert_eq!(r.se(), Some(v));
        }
        assert_eq!(escape_nal(&[0, 0, 1, 0, 0, 0, 5]), vec![0, 0, 3, 1, 0, 0, 3, 0, 5]);
    }

    #[test]
    fn mpeg_crc_check_value() {
        assert_eq!(crc32_mpeg(b"123456789"), 0x0376_E6E7);
    }
}
