//! Writes the solid-colour menu background as a raw H.264 file: `still_h264 <out.h264>`.
fn main() {
    let out = std::env::args().nth(1).expect("usage: still_h264 <out.h264>");
    let frames = bc_video::still::still_frames(30, 140, 118, 24);
    std::fs::write(&out, frames.concat()).unwrap();
    println!("{} frames, {} bytes", frames.len(), frames.iter().map(|f| f.len()).sum::<usize>());
}
