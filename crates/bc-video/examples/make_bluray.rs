//! Authors a BDMV folder: `cargo run --release -p bc-video --example make_bluray -- <out dir> <episode.mkv>...`

fn main() {
    let mut args = std::env::args().skip(1);
    let out = std::path::PathBuf::from(args.next().expect("usage: make_bluray <out> <mkv>..."));
    let eps: Vec<std::path::PathBuf> = args.map(Into::into).collect();
    let started = std::time::Instant::now();
    // SUBS=eng,ger limits the subtitle languages; SUBS=none drops them; default: all.
    let opts = bc_video::author::AuthorOptions {
        subtitle_languages: match std::env::var("SUBS").ok().as_deref() {
            None | Some("all") => None,
            Some("none") => Some(vec![]),
            Some(list) => Some(list.split(',').map(String::from).collect()),
        },
        // MENU=0 leaves the menu out.
        menu: std::env::var("MENU").map(|v| v != "0").unwrap_or(true),
        title: std::env::var("TITLE").unwrap_or_default(),
        // FFmpeg for files that need converting (found in BITFLARE_FFMPEG, the tools folder or PATH).
        ffmpeg: bc_video::ffmpeg::find().map(|path| {
            let encoder = bc_video::ffmpeg::detect_encoder(&path);
            println!("FFmpeg {} with {}", path.display(), encoder.label());
            bc_video::ffmpeg::Ffmpeg { path, encoder }
        }),
        // DISC=50 sizes re-encoded video for a BD-50.
        capacity: Some(if std::env::var("DISC").as_deref() == Ok("50") { 50_050_629_632 } else { 25_025_314_816 }),
    };
    let r = bc_video::author::author(&eps, &out, &opts, &std::sync::atomic::AtomicBool::new(false), &mut |p| match p {
        bc_video::author::Progress::Fraction { .. } => {}
        other => println!("{other:?}"),
    });
    println!("{:?} in {:.0} s", r.map(|v| v.len()), started.elapsed().as_secs_f64());
}
