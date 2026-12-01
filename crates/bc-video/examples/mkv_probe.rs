//! Prints an MKV file's tracks and its first frames: `cargo run -p bc-video --example mkv_probe -- file.mkv [frames]`.

use bc_video::mkv::MkvReader;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: mkv_probe <file.mkv> [frames]");
    let n: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);
    let mut m = MkvReader::open(std::path::Path::new(&path)).expect("open");
    println!("{:?}", m.info);
    for t in &m.tracks {
        println!(
            "track {} {:?} {} lang={} name={:?} {}x{} fps={:?} rate={} ch={} private={}B compression={:?}",
            t.number, t.kind, t.codec_id, t.language, t.name, t.width, t.height, t.fps(), t.sample_rate, t.channels,
            t.codec_private.len(), t.compression
        );
    }
    let only: Option<u64> = std::env::var("TRACK").ok().and_then(|t| t.parse().ok());
    let mut counts = std::collections::BTreeMap::new();
    let mut shown = 0;
    while let Some(f) = m.next_frame().expect("frame") {
        *counts.entry(f.track).or_insert(0u64) += 1;
        if shown < n && only.is_none_or(|t| t == f.track) {
            let preview: String = if m.track(f.track).is_some_and(|t| t.codec_id.starts_with("S_TEXT")) {
                format!("{:?}", String::from_utf8_lossy(&f.data))
            } else {
                f.data.iter().take(8).map(|b| format!("{b:02x}")).collect()
            };
            println!("  t{} {:>10.3}s dur={:?} key={} {}B {}", f.track, f.time_ns as f64 / 1e9, f.duration_ns.map(|d| d as f64 / 1e9), f.keyframe, f.data.len(), preview);
            shown += 1;
        }
    }
    println!("frames per track: {counts:?}");
}
