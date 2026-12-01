//! Authors a BDMV folder: `cargo run --release -p bc-video --example make_bluray -- <out dir> <episode.mkv>...`

fn main() {
    let mut args = std::env::args().skip(1);
    let out = std::path::PathBuf::from(args.next().expect("usage: make_bluray <out> <mkv>..."));
    let eps: Vec<std::path::PathBuf> = args.map(Into::into).collect();
    let started = std::time::Instant::now();
    let r = bc_video::author::author(&eps, &out, &std::sync::atomic::AtomicBool::new(false), &mut |p| match p {
        bc_video::author::Progress::Fraction { .. } => {}
        other => println!("{other:?}"),
    });
    println!("{:?} in {:.0} s", r.map(|v| v.len()), started.elapsed().as_secs_f64());
}
