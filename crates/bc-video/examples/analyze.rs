//! Converts every video frame and decodes all audio of an MKV, reporting what a Blu-ray needs to know.

use bc_video::{h264, lpcm, mkv::{MkvReader, TrackKind}};

fn main() {
    let path = std::env::args().nth(1).expect("usage: analyze <file.mkv>");
    let mut m = MkvReader::open(std::path::Path::new(&path)).expect("open");
    let v = m.tracks.iter().find(|t| t.kind == TrackKind::Video).cloned().expect("video");
    let a = m.tracks.iter().find(|t| t.kind == TrackKind::Audio).cloned().expect("audio");
    let cfg = h264::AvcConfig::parse(&v.codec_private).expect("avcC");
    println!("avcC: profile {} level {} nal_len {} sps {:?}", cfg.profile, cfg.level, cfg.nal_length_size, h264::parse_sps(&cfg.sps[0]));
    let mut dec = lpcm::AacDecoder::new(&a.codec_private, a.sample_rate as u32).expect("aac");
    let (mut frames, mut idr, mut intra, mut max_gop, mut gop, mut bytes) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut samples, mut peak) = (Vec::new(), 0i32);
    let mut total_samples = 0u64;
    let mut first_audio = None;
    let mut first_video = None;
    while let Some(f) = m.next_frame().expect("frame") {
        if f.track == v.number {
            first_video.get_or_insert(f.time_ns);
            let au = h264::convert_frame(&cfg, &f.data).expect("convert");
            frames += 1;
            bytes += au.data.len() as u64;
            if au.idr { idr += 1; }
            if au.intra { intra += 1; max_gop = max_gop.max(gop); gop = 0; }
            gop += 1;
        } else if f.track == a.number {
            first_audio.get_or_insert(f.time_ns);
            samples.clear();
            dec.decode(&f.data, &mut samples).expect("decode");
            total_samples += samples.len() as u64 / 2;
            for s in &samples { peak = peak.max((*s as i32).abs()); }
        }
    }
    max_gop = max_gop.max(gop);
    println!("video: {frames} frames, {idr} IDR, {intra} intra, longest GOP {max_gop} frames ({:.2} s), {:.1} MB Annex B", max_gop as f64 / 24.0, bytes as f64 / 1e6);
    println!("audio: {total_samples} samples = {:.1} s, peak {peak}", total_samples as f64 / 48000.0);
    println!("first video {:?} ns, first audio {:?} ns", first_video, first_audio);
}
