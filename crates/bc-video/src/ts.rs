//! Blu-ray MPEG transport stream (M2TS) writer.
//!
//! Every 188-byte TS packet is preceded by a 4-byte TP_extra_header holding its 30-bit
//! arrival time stamp (27 MHz), making 192-byte "source packets". PIDs and PMT descriptors
//! follow the Blu-ray conventions (as in FFmpeg's m2ts mode): PMT 0x0100, PCR 0x1001, video
//! 0x1011, audio 0x1100+, PG 0x1200+, IG 0x1400+, and an HDMV registration descriptor.

use std::collections::HashMap;
use std::io::{self, Write};

use crate::bits::crc32_mpeg;

pub const TS: usize = 188;
pub const SOURCE_PACKET: usize = 192;
pub const PAT_PID: u16 = 0x0000;
pub const PMT_PID: u16 = 0x0100;
pub const PCR_PID: u16 = 0x1001;
pub const VIDEO_PID: u16 = 0x1011;
pub const AUDIO_PID: u16 = 0x1100;
pub const PG_PID: u16 = 0x1200;
pub const IG_PID: u16 = 0x1400;
const NULL_PID: u16 = 0x1FFF;

/// 27 MHz ticks per 90 kHz tick.
pub const SYSTEM_PER_PTS: u64 = 300;
/// Aligned unit: 32 source packets (6144 bytes); an m2ts is a whole number of them.
const ALIGNED_UNIT: u64 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EsInfo {
    pub pid: u16,
    pub stream_type: u8,
    /// ISO 639-2 language, written as a PMT language descriptor so that players reading
    /// the .m2ts on its own (without the playlist) can still name the track.
    pub lang: Option<[u8; 3]>,
}

pub mod stream_type {
    pub const H264: u8 = 0x1B;
    pub const LPCM: u8 = 0x80;
    pub const AC3: u8 = 0x81;
    pub const PG: u8 = 0x90;
    pub const IG: u8 = 0x91;
}

/// A random access point in the stream, for the clip's EP map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryPoint {
    pub pts: u64,
    pub spn: u32,
    /// Source packets the picture spans (for I_end_position_offset).
    pub packets: u32,
}

pub struct M2tsWriter<W: Write> {
    out: W,
    streams: Vec<EsInfo>,
    /// Source packets written (the next packet's SPN).
    pub packets: u64,
    /// Arrival clock of the next packet, 27 MHz.
    ats: u64,
    /// 27 MHz ticks between packets at the maximum mux rate.
    step: u64,
    cc: HashMap<u16, u8>,
    last_pcr: Option<u64>,
    last_psi: Option<u64>,
    pub entry_points: Vec<EntryPoint>,
    /// PES packets that arrived after their decode time (diagnostics).
    pub late: u64,
}

impl<W: Write> M2tsWriter<W> {
    /// `mux_rate` in bits per second (at most 48 Mbit/s for Blu-ray).
    pub fn new(out: W, streams: Vec<EsInfo>, start_ats: u64, mux_rate: u64) -> Self {
        M2tsWriter {
            out,
            streams,
            packets: 0,
            ats: start_ats,
            step: (TS as u64 * 8 * 27_000_000).div_ceil(mux_rate),
            cc: HashMap::new(),
            last_pcr: None,
            last_psi: None,
            entry_points: Vec::new(),
            late: 0,
        }
    }

    pub fn ats(&self) -> u64 {
        self.ats
    }

    fn next_cc(&mut self, pid: u16) -> u8 {
        let c = self.cc.entry(pid).or_insert(15);
        *c = (*c + 1) & 0x0F;
        *c
    }

    fn emit(&mut self, packet: &[u8; TS]) -> io::Result<()> {
        let header = ((self.ats & 0x3FFF_FFFF) as u32).to_be_bytes();
        self.out.write_all(&header)?;
        self.out.write_all(packet)?;
        self.packets += 1;
        self.ats += self.step;
        Ok(())
    }

    /// Writes PAT/PMT and PCR when they are due (every 100 ms and 40 ms).
    fn service(&mut self) -> io::Result<()> {
        if self.last_psi.is_none_or(|t| self.ats >= t + 2_700_000) {
            self.last_psi = Some(self.ats);
            let pat = self.pat();
            self.section(PAT_PID, &pat)?;
            let pmt = self.pmt();
            self.section(PMT_PID, &pmt)?;
        }
        if self.last_pcr.is_none_or(|t| self.ats >= t + 1_080_000) {
            self.write_pcr()?;
        }
        Ok(())
    }

    fn write_pcr(&mut self) -> io::Result<()> {
        let pcr = self.ats;
        self.last_pcr = Some(pcr);
        let mut p = [0xFFu8; TS];
        p[0] = 0x47;
        p[1] = (PCR_PID >> 8) as u8;
        p[2] = PCR_PID as u8;
        // Adaptation field only; the continuity counter does not advance.
        p[3] = 0x20 | self.cc.get(&PCR_PID).copied().unwrap_or(0);
        p[4] = 183;
        p[5] = 0x10;
        let base = pcr / SYSTEM_PER_PTS;
        let ext = pcr % SYSTEM_PER_PTS;
        p[6] = (base >> 25) as u8;
        p[7] = (base >> 17) as u8;
        p[8] = (base >> 9) as u8;
        p[9] = (base >> 1) as u8;
        p[10] = (((base & 1) << 7) as u8) | 0x7E | ((ext >> 8) as u8 & 1);
        p[11] = ext as u8;
        self.emit(&p)
    }

    fn pat(&self) -> Vec<u8> {
        let mut s = vec![0x00, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00];
        s.extend([0x00, 0x01, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8]);
        finish_section(s)
    }

    fn pmt(&self) -> Vec<u8> {
        let mut s = vec![0x02, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00];
        s.extend([0xE0 | (PCR_PID >> 8) as u8, PCR_PID as u8]);
        let program_info = [0x05, 0x04, b'H', b'D', b'M', b'V', 0x88, 0x04, 0x0F, 0xFF, 0xFC, 0xFC];
        s.extend([0xF0 | (program_info.len() >> 8) as u8, program_info.len() as u8]);
        s.extend(program_info);
        for e in &self.streams {
            s.extend([e.stream_type, 0xE0 | (e.pid >> 8) as u8, e.pid as u8]);
            match e.lang {
                Some(l) => s.extend([0xF0, 6, 0x0A, 4, l[0], l[1], l[2], 0]),
                None => s.extend([0xF0, 0x00]),
            }
        }
        finish_section(s)
    }

    /// Writes a PSI section, continued over as many packets as it needs.
    fn section(&mut self, pid: u16, section: &[u8]) -> io::Result<()> {
        let mut rest = section;
        let mut first = true;
        while first || !rest.is_empty() {
            let mut p = [0xFFu8; TS];
            p[0] = 0x47;
            p[1] = (if first { 0x40 } else { 0 }) | (pid >> 8) as u8;
            p[2] = pid as u8;
            p[3] = 0x10 | self.next_cc(pid);
            let at = if first { 5 } else { 4 };
            p[4] = 0; // pointer_field (overwritten by data in continuation packets)
            let n = rest.len().min(TS - at);
            p[at..at + n].copy_from_slice(&rest[..n]);
            rest = &rest[n..];
            first = false;
            self.emit(&p)?;
        }
        Ok(())
    }

    /// Writes one PES packet. `arrival` is the earliest 27 MHz time it should start to
    /// arrive; `dts`/`pts` are 90 kHz. Returns the SPN of its first packet.
    #[allow(clippy::too_many_arguments)]
    pub fn write_pes(&mut self, pid: u16, stream_id: u8, pts: u64, dts: Option<u64>, payload: &[u8], arrival: u64, intra: bool) -> io::Result<u32> {
        if self.ats < arrival {
            self.ats = arrival;
        }
        self.service()?;
        let decode = dts.unwrap_or(pts) * SYSTEM_PER_PTS;
        if self.ats > decode {
            self.late += 1;
        }
        let mut pes = Vec::with_capacity(payload.len() + 19);
        pes.extend([0, 0, 1, stream_id]);
        let header_len = if dts.is_some() { 10 } else { 5 };
        let len = 3 + header_len + payload.len();
        // Video PES may leave the length open; everything else must state it.
        let len_field = if len > 0xFFFF { 0 } else { len as u16 };
        pes.extend(len_field.to_be_bytes());
        pes.push(0x80 | if stream_id == 0xE0 { 0x04 } else { 0x00 }); // marker, data_alignment for video
        pes.push(if dts.is_some() { 0xC0 } else { 0x80 });
        pes.push(header_len as u8);
        put_timestamp(&mut pes, if dts.is_some() { 0x3 } else { 0x2 }, pts);
        if let Some(d) = dts {
            put_timestamp(&mut pes, 0x1, d);
        }
        pes.extend_from_slice(payload);

        let first_spn = self.packets as u32;
        let mut at = 0;
        while at < pes.len() {
            if at > 0 {
                self.service()?;
            }
            let mut p = [0xFFu8; TS];
            p[0] = 0x47;
            p[1] = (if at == 0 { 0x40 } else { 0 }) | (pid >> 8) as u8;
            p[2] = pid as u8;
            let cc = self.next_cc(pid);
            let left = pes.len() - at;
            if left >= TS - 4 {
                p[3] = 0x10 | cc;
                p[4..].copy_from_slice(&pes[at..at + TS - 4]);
                at += TS - 4;
            } else {
                // Adaptation field with stuffing fills the packet.
                p[3] = 0x30 | cc;
                let af_len = TS - 4 - 1 - left;
                p[4] = af_len as u8;
                if af_len > 0 {
                    p[5] = 0x00;
                }
                p[TS - left..].copy_from_slice(&pes[at..]);
                at = pes.len();
            }
            self.emit(&p)?;
        }
        if intra {
            self.entry_points.push(EntryPoint { pts, spn: first_spn, packets: self.packets as u32 - first_spn });
        }
        Ok(first_spn)
    }

    /// Pads with null packets to a whole number of aligned units and returns the writer.
    pub fn finish(mut self) -> io::Result<W> {
        while !self.packets.is_multiple_of(ALIGNED_UNIT) {
            let mut p = [0xFFu8; TS];
            p[0] = 0x47;
            p[1] = (NULL_PID >> 8) as u8;
            p[2] = NULL_PID as u8;
            p[3] = 0x10;
            self.emit(&p)?;
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

fn finish_section(mut s: Vec<u8>) -> Vec<u8> {
    let len = s.len() - 3 + 4;
    s[1] = 0xB0 | (len >> 8) as u8;
    s[2] = len as u8;
    let crc = crc32_mpeg(&s);
    s.extend(crc.to_be_bytes());
    s
}

/// PTS/DTS in the 5-byte PES format with marker bits.
fn put_timestamp(v: &mut Vec<u8>, prefix: u8, t: u64) {
    let t = t & 0x1_FFFF_FFFF;
    v.push((prefix << 4) | (((t >> 30) as u8 & 0x07) << 1) | 1);
    v.push((t >> 22) as u8);
    v.push((((t >> 15) as u8) << 1) | 1);
    v.push((t >> 7) as u8);
    v.push(((t as u8) << 1) | 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streams() -> Vec<EsInfo> {
        vec![EsInfo { pid: VIDEO_PID, stream_type: stream_type::H264, lang: None }, EsInfo { pid: AUDIO_PID, stream_type: stream_type::LPCM, lang: Some(*b"kor") }]
    }

    #[test]
    fn source_packets_and_aligned_units() {
        let mut w = M2tsWriter::new(Vec::new(), streams(), 27_000_000, 48_000_000);
        let spn = w.write_pes(VIDEO_PID, 0xE0, 180_000, Some(176_250), &vec![0xAB; 1000], 0, true).unwrap();
        assert_eq!(spn, 3); // after PAT (0), PMT (1) and PCR (2)
        w.write_pes(AUDIO_PID, 0xBD, 180_000, None, &vec![0xCD; 964], 0, false).unwrap();
        let out = w.finish().unwrap();
        assert_eq!(out.len() % (SOURCE_PACKET * 32), 0);
        for p in out.chunks(SOURCE_PACKET) {
            assert_eq!(p[4], 0x47, "every source packet carries a TS packet after 4 bytes");
        }
        // Arrival times increase.
        let ats: Vec<u32> = out.chunks(SOURCE_PACKET).map(|p| u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0x3FFF_FFFF).collect();
        assert!(ats.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn pes_header_and_continuity() {
        let mut w = M2tsWriter::new(Vec::new(), streams(), 0, 48_000_000);
        w.write_pes(VIDEO_PID, 0xE0, 0x1_2345_6789, Some(0x1_2345_0000), &vec![7; 400], 0, true).unwrap();
        let out = w.finish().unwrap();
        let video: Vec<&[u8]> = out.chunks(SOURCE_PACKET).map(|p| &p[4..]).filter(|p| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == VIDEO_PID).collect();
        assert_eq!(video.len(), 3);
        let first = video[0];
        assert_eq!(first[1] & 0x40, 0x40, "payload unit start");
        assert_eq!(&first[4..8], &[0, 0, 1, 0xE0]);
        assert_eq!(first[11], 0xC0, "PTS and DTS present");
        // PTS round trip.
        let p = &first[13..18];
        let pts = ((p[0] as u64 >> 1) & 7) << 30 | (p[1] as u64) << 22 | (p[2] as u64 >> 1) << 15 | (p[3] as u64) << 7 | p[4] as u64 >> 1;
        assert_eq!(pts, 0x1_2345_6789);
        let ccs: Vec<u8> = video.iter().map(|p| p[3] & 0x0F).collect();
        assert_eq!(ccs, [0, 1, 2]);
        // The last packet is stuffed with an adaptation field and ends with payload bytes.
        assert_eq!(video[2][3] & 0x30, 0x30);
        assert_eq!(*video[2].last().unwrap(), 7);
    }

    #[test]
    fn pmt_has_hdmv_registration_and_valid_crc() {
        let w = M2tsWriter::new(Vec::new(), streams(), 0, 48_000_000);
        let pmt = w.pmt();
        assert_eq!(&pmt[12..18], &[0x05, 0x04, b'H', b'D', b'M', b'V']);
        let (body, crc) = pmt.split_at(pmt.len() - 4);
        assert_eq!(crc32_mpeg(body).to_be_bytes(), crc);
        assert_eq!(crc32_mpeg(&pmt), 0, "CRC over the whole section including the CRC is zero");
    }

    #[test]
    fn big_pmt_carries_languages_over_several_packets() {
        let mut es = streams();
        for k in 0..14u16 {
            es.push(EsInfo { pid: PG_PID + k, stream_type: stream_type::PG, lang: Some(*b"eng") });
        }
        let mut w = M2tsWriter::new(Vec::new(), es, 0, 48_000_000);
        let pmt = w.pmt();
        assert!(pmt.len() > TS - 5, "needs more than one packet");
        assert_eq!(pmt.windows(6).filter(|d| *d == [0x0A, 4, b'e', b'n', b'g', 0]).count(), 14);
        assert_eq!(pmt.windows(6).filter(|d| *d == [0x0A, 4, b'k', b'o', b'r', 0]).count(), 1);
        assert_eq!(crc32_mpeg(&pmt), 0);
        w.section(PMT_PID, &pmt).unwrap();
        let out = std::mem::take(&mut w.out);
        let packets: Vec<&[u8]> = out.chunks(192).map(|c| &c[4..]).collect();
        assert_eq!(packets.len(), 2);
        assert_eq!((packets[0][1] & 0x40, packets[1][1] & 0x40), (0x40, 0), "start indicator only on the first");
        assert_eq!((packets[0][3] + 1) & 0x0F, packets[1][3] & 0x0F, "continuity counter");
        let mut joined = packets[0][5..].to_vec();
        joined.extend_from_slice(&packets[1][4..]);
        assert_eq!(&joined[..pmt.len()], &pmt[..]);
        assert!(joined[pmt.len()..].iter().all(|&b| b == 0xFF), "stuffing");
    }
}
