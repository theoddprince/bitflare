//! Shows how each MKV would go on a Blu-ray: `cargo run -p bc-video --example plan -- <file.mkv>...`
//! (DISC=50 for a BD-50). Reads headers only; runs nothing.

fn main() {
    let files: Vec<std::path::PathBuf> = std::env::args().skip(1).map(Into::into).collect();
    let infos: Vec<_> = files.iter().map(|f| bc_video::author::analyze(f).expect("analyze")).collect();
    for i in &infos {
        println!(
            "{}\n  {:.1} min, {}x{} {:?} fps, {}, audio {:?}, subs {:?}\n  plan {:?}\n  re-encode: {:?}, problem: {:?}",
            i.path.file_name().unwrap_or_default().to_string_lossy(),
            i.seconds / 60.0,
            i.width,
            i.height,
            i.fps,
            i.video_codec,
            i.audio_codecs,
            i.subtitles,
            i.plan,
            i.reencode_reason,
            i.problem
        );
    }
    let capacity = if std::env::var("DISC").as_deref() == Ok("50") { 50_050_629_632 } else { 25_025_314_816 };
    let all = |i: &bc_video::author::EpisodeInfo| i.subtitles.len();
    let kbps = bc_video::author::plan_kbps(&infos, &all, capacity, 0);
    let total: u64 = infos.iter().map(|i| i.estimated_bytes(all(i), kbps.unwrap_or(0))).sum();
    println!("{} files, {:.1} h, video {:?} kbit/s, about {:.2} GB of {:.2} GB", infos.len(), infos.iter().map(|i| i.seconds).sum::<f64>() / 3600.0, kbps, total as f64 / 1e9, capacity as f64 / 1e9);
}
