//! Optional FFmpeg helper. Blu-ray allows only H.264 (8-bit, up to level 4.1) for 1080p video,
//! so HEVC, AV1, VP9 or 10-bit H.264 sources must be re-encoded; FFmpeg does that one job, on
//! the GPU when there is one. It also converts audio and subtitle formats the native code does
//! not handle (DTS, E-AC3, FLAC, ASS…). Everything else (the transport stream, navigation files,
//! menu, subtitles, burning) stays in Bitflare.
//!
//! FFmpeg is found in `BITFLARE_FFMPEG`, Bitflare's own tools folder, or `PATH`; on Windows
//! Bitflare can download a checksum-verified build into its tools folder.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The FFmpeg build Bitflare downloads on Windows (a release branch, GPL, with all encoders).
const BUILD: &str = "ffmpeg-n8.1-latest-win64-gpl-8.1";
const RELEASE: &str = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest";

/// Video bitrate never goes above this (kbit/s); higher would only make files bigger.
pub const MAX_KBPS: u32 = 25_000;
/// Below this (kbit/s) 1080p video looks poor; such a disc should be split.
pub const MIN_KBPS: u32 = 2_500;
/// Peak video bitrate and buffer (kbit/s); Blu-ray allows 40 Mbit/s of video.
const PEAK_KBPS: u32 = 30_000;

/// An H.264 encoder FFmpeg can use, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    Qsv,
    Amf,
    X264,
}

impl Encoder {
    pub const ALL: [Encoder; 4] = [Encoder::Nvenc, Encoder::Qsv, Encoder::Amf, Encoder::X264];

    pub fn label(self) -> &'static str {
        match self {
            Encoder::Nvenc => "NVIDIA NVENC",
            Encoder::Qsv => "Intel Quick Sync",
            Encoder::Amf => "AMD AMF",
            Encoder::X264 => "x264 (CPU)",
        }
    }
}

/// A usable FFmpeg and the encoder it will use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ffmpeg {
    pub path: PathBuf,
    pub encoder: Encoder,
}

/// What happens to one track when a file is prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Copied as it is.
    Copy,
    /// Video: re-encoded to H.264; `scale` pads or scales it to 1920×1080.
    Reencode { scale: bool },
    /// Audio: converted to Dolby Digital (AC3) at 640 kbit/s.
    ToAc3,
    /// Subtitles: converted to plain text (styling is lost).
    ToText,
    /// Left out.
    Drop,
}

/// How FFmpeg turns a source file into one the native muxer can take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub video: Action,
    /// One action per audio track, in file order.
    pub audio: Vec<Action>,
    /// One action per subtitle track, in file order.
    pub subtitles: Vec<Action>,
}

impl Plan {
    /// True when the file can go to the muxer without FFmpeg.
    pub fn is_native(&self) -> bool {
        self.video == Action::Copy
            && self.audio.iter().all(|a| *a == Action::Copy)
            && self.subtitles.iter().all(|s| matches!(s, Action::Copy | Action::Drop))
    }

    pub fn reencodes_video(&self) -> bool {
        matches!(self.video, Action::Reencode { .. })
    }
}

#[cfg(windows)]
fn command(program: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new(program);
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flashing up from the app
    c
}

#[cfg(not(windows))]
fn command(program: &Path) -> Command {
    Command::new(program)
}

fn runs(path: &Path) -> bool {
    command(path).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Bitflare's own tools folder for FFmpeg.
pub fn install_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Bitflare").join("ffmpeg"))
    } else {
        None
    }
}

fn installed_exe() -> Option<PathBuf> {
    install_dir().map(|d| d.join("bin").join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" }))
}

/// Finds a working FFmpeg: `BITFLARE_FFMPEG`, Bitflare's tools folder, then `PATH`.
pub fn find() -> Option<PathBuf> {
    let candidates = [std::env::var_os("BITFLARE_FFMPEG").map(PathBuf::from), installed_exe(), Some(PathBuf::from("ffmpeg"))];
    candidates.into_iter().flatten().find(|p| runs(p))
}

/// True where [`download`] works.
pub fn can_download() -> bool {
    cfg!(windows) && install_dir().is_some()
}

/// Downloads and verifies the FFmpeg build into the tools folder; returns `ffmpeg.exe`.
/// `progress` gets (bytes done, bytes total).
pub fn download(cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, String> {
    use sha2::Digest;
    let dir = install_dir().filter(|_| cfg!(windows)).ok_or("FFmpeg can only be downloaded automatically on Windows; install it and put it on PATH")?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(20))).build().into();
    let user_agent = concat!("Bitflare/", env!("CARGO_PKG_VERSION"));
    let zip_name = format!("{BUILD}.zip");
    let sums = agent
        .get(format!("{RELEASE}/checksums.sha256"))
        .header("User-Agent", user_agent)
        .call()
        .and_then(|mut r| r.body_mut().read_to_string())
        .map_err(|e| format!("cannot download the FFmpeg checksums: {e}"))?;
    let expected = sums
        .lines()
        .find_map(|l| l.split_once(char::is_whitespace).filter(|(_, n)| n.trim().trim_start_matches('*') == zip_name).map(|(h, _)| h.to_ascii_lowercase()))
        .ok_or("the FFmpeg release does not list a checksum for its Windows build")?;
    let mut resp = agent.get(format!("{RELEASE}/{zip_name}")).header("User-Agent", user_agent).call().map_err(|e| format!("cannot download FFmpeg: {e}"))?;
    let total = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0u64);
    let zip_path = dir.join("ffmpeg.zip.part");
    let mut file = std::fs::File::create(&zip_path).map_err(|e| format!("cannot write {}: {e}", zip_path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    let fail = |e: String| {
        let _ = std::fs::remove_file(&zip_path);
        e
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            return Err(fail("cancelled".into()));
        }
        let n = reader.read(&mut buf).map_err(|e| fail(format!("FFmpeg download interrupted: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| fail(format!("cannot write the FFmpeg download: {e}")))?;
        done += n as u64;
        progress(done, total.max(done));
    }
    drop(file);
    let got = format!("{:x}", hasher.finalize());
    if got != expected {
        return Err(fail(format!("the FFmpeg download is damaged (SHA-256 {got}, expected {expected})")));
    }
    // Windows 10 and later ship bsdtar, which reads zip files.
    let tar = std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("System32").join("tar.exe")).unwrap_or_else(|| "tar".into());
    let status = command(&tar)
        .arg("-xf")
        .arg(&zip_path)
        .arg("-C")
        .arg(&dir)
        .args(["--strip-components", "1"])
        .arg(format!("{BUILD}/bin/ffmpeg.exe"))
        .arg(format!("{BUILD}/LICENSE.txt"))
        .status()
        .map_err(|e| fail(format!("cannot unpack FFmpeg: {e}")))?;
    let _ = std::fs::remove_file(&zip_path);
    let exe = installed_exe().ok_or("no tools folder")?;
    if !status.success() || !runs(&exe) {
        return Err("FFmpeg was downloaded but does not run".into());
    }
    Ok(exe)
}

/// Encoder arguments for Blu-ray H.264: High profile, level 4.1, GOP of at most one second,
/// at most 3 B-frames and 4 reference frames, VBR at `kbps` with a 30 Mbit/s peak.
pub fn video_args(encoder: Encoder, kbps: u32, gop: u32) -> Vec<String> {
    let rate = [format!("{kbps}k"), format!("{PEAK_KBPS}k")];
    let mut a: Vec<String> = match encoder {
        Encoder::Nvenc => vec![
            "-c:v", "h264_nvenc", "-preset", "p5", "-tune", "hq", "-profile:v", "high", "-level:v", "4.1", "-rc", "vbr", "-multipass", "qres",
            // No -refs: recent NVIDIA drivers reject it next to -level ("Invalid Level"), which
            // made the encoder test fail; level 4.1 at 1080p already limits references to 4.
            "-bf", "3", "-b_ref_mode", "disabled",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        Encoder::Qsv => vec!["-c:v", "h264_qsv", "-preset", "slow", "-profile:v", "high", "-level:v", "41", "-bf", "3", "-refs", "4"]
            .into_iter()
            .map(String::from)
            .collect(),
        Encoder::Amf => vec!["-c:v", "h264_amf", "-quality", "quality", "-profile:v", "high", "-level:v", "4.1", "-rc", "vbr_peak", "-bf", "3", "-refs", "4"]
            .into_iter()
            .map(String::from)
            .collect(),
        Encoder::X264 => vec![
            "-c:v".to_string(),
            "libx264".into(),
            "-preset".into(),
            "medium".into(),
            "-profile:v".into(),
            "high".into(),
            "-level:v".into(),
            "4.1".into(),
            "-x264-params".into(),
            format!("keyint={gop}:min-keyint=1:bframes=3:b-pyramid=strict:ref=4:open-gop=0:slices=4:bluray-compat=1:nal-hrd=vbr"),
        ],
    };
    a.extend(["-g".to_string(), gop.to_string(), "-b:v".into(), rate[0].clone(), "-maxrate:v".into(), rate[1].clone(), "-bufsize:v".into(), rate[1].clone()]);
    a
}

/// Frames per GOP: at most one second, as Blu-ray requires.
pub fn gop(fps: f64) -> u32 {
    (fps.round() as u32).max(1)
}

/// The whole FFmpeg command line (after the program name) that prepares `src` into `dst`.
///
/// With `cuda` (NVENC only), frames stay on the NVIDIA card from decoder to encoder: scaling and
/// the 10-bit to 8-bit conversion run there too, about twice as fast as on the CPU for a 4K
/// source. It fails when NVDEC cannot decode the source (10-bit H.264, for one); callers then
/// run again without it.
pub fn prepare_args(encoder: Encoder, src: &Path, dst: &Path, plan: &Plan, kbps: u32, fps: f64, cuda: bool) -> Vec<String> {
    let cuda = cuda && encoder == Encoder::Nvenc && plan.reencodes_video();
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-nostats", "-progress", "pipe:1"].into_iter().map(String::from).collect();
    if cuda {
        a.extend(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"].map(String::from));
    } else if plan.reencodes_video() && encoder != Encoder::X264 {
        a.extend(["-hwaccel".into(), "auto".into()]);
    }
    a.extend(["-i".into(), src.display().to_string(), "-map".into(), "0:v:0".into()]);
    for (k, act) in plan.audio.iter().enumerate() {
        if *act != Action::Drop {
            a.extend(["-map".into(), format!("0:a:{k}")]);
        }
    }
    for (k, act) in plan.subtitles.iter().enumerate() {
        if *act != Action::Drop {
            a.extend(["-map".into(), format!("0:s:{k}")]);
        }
    }
    a.extend(["-map_chapters".into(), "-1".into(), "-dn".into()]);
    match plan.video {
        Action::Reencode { scale } => {
            let filter = match (scale, cuda) {
                (true, false) => "scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,format=yuv420p",
                (false, false) => "format=yuv420p",
                (true, true) => "scale_cuda=1920:1080:force_original_aspect_ratio=decrease:format=yuv420p,pad_cuda=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1",
                (false, true) => "scale_cuda=format=yuv420p",
            };
            a.extend(["-vf".into(), filter.into()]);
            a.extend(video_args(encoder, kbps, gop(fps)));
        }
        _ => a.extend(["-c:v".into(), "copy".into()]),
    }
    for (j, act) in plan.audio.iter().filter(|x| **x != Action::Drop).enumerate() {
        match act {
            Action::ToAc3 => a.extend([format!("-c:a:{j}"), "ac3".into(), format!("-b:a:{j}"), "640k".into(), format!("-ar:a:{j}"), "48000".into()]),
            _ => a.extend([format!("-c:a:{j}"), "copy".into()]),
        }
    }
    for (j, act) in plan.subtitles.iter().filter(|x| **x != Action::Drop).enumerate() {
        match act {
            Action::ToText => a.extend([format!("-c:s:{j}"), "srt".into()]),
            _ => a.extend([format!("-c:s:{j}"), "copy".into()]),
        }
    }
    a.extend(["-max_muxing_queue_size".into(), "4096".into(), "-f".into(), "matroska".into(), dst.display().to_string()]);
    a
}

/// Seconds of output written, from one line of `-progress` output. `out_time` is N/A in some
/// FFmpeg builds for the whole run (FFmpeg 8 with copied subtitle streams), so `frame=` divided
/// by `fps` counts too when `fps` is known.
pub fn parse_progress(line: &str, fps: Option<f64>) -> Option<f64> {
    if let Some(v) = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms=")) {
        return v.trim().parse::<i64>().ok().filter(|&us| us >= 0).map(|us| us as f64 / 1e6);
    }
    let fps = fps.filter(|f| *f > 0.0)?;
    line.strip_prefix("frame=")?.trim().parse::<u64>().ok().map(|n| n as f64 / fps)
}

/// Runs FFmpeg with `args`; `progress` gets seconds of output done, never going backwards.
/// `fps` is the output frame rate, used when FFmpeg reports frames but no time. Killed on cancel.
pub fn run(path: &Path, args: &[String], fps: Option<f64>, cancel: &AtomicBool, progress: &mut dyn FnMut(f64)) -> Result<(), String> {
    let mut child = command(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start FFmpeg: {e}"))?;
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let (tx, rx) = std::sync::mpsc::channel::<f64>();
    let out_thread = std::thread::spawn(move || {
        let mut best = 0.0f64;
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            if let Some(s) = parse_progress(&line, fps).filter(|s| *s > best) {
                best = s;
                let _ = tx.send(s);
            }
        }
    });
    let err_thread = std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
            tail.push(line);
            if tail.len() > 8 {
                tail.remove(0);
            }
        }
        tail.join(" | ")
    });
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err("cancelled".into());
        }
        while let Ok(s) = rx.try_recv() {
            progress(s);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(format!("FFmpeg: {e}")),
        }
    };
    let _ = out_thread.join();
    while let Ok(s) = rx.try_recv() {
        progress(s);
    }
    let tail = err_thread.join().unwrap_or_default();
    if status.success() { Ok(()) } else { Err(format!("FFmpeg failed ({status}): {tail}")) }
}

/// The first encoder that really works on this computer (a short test encode each).
pub fn detect_encoder(path: &Path) -> Encoder {
    for enc in Encoder::ALL {
        let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=1920x1080:r=24000/1001", "-frames:v", "30", "-vf", "format=yuv420p"]
            .into_iter()
            .map(String::from)
            .collect();
        a.extend(video_args(enc, 8_000, 24));
        a.extend(["-f".into(), "null".into(), "-".into()]);
        if command(path).args(&a).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
            return enc;
        }
    }
    Encoder::X264
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress("out_time_us=1500000", None), Some(1.5));
        assert_eq!(parse_progress("out_time_ms=2000000", Some(24.0)), Some(2.0));
        assert_eq!(parse_progress("out_time_us=N/A", Some(24.0)), None);
        assert_eq!(parse_progress("frame=10", None), None);
        assert_eq!(parse_progress("frame=48", Some(24.0)), Some(2.0));
        assert_eq!(parse_progress("frame=N/A", Some(24.0)), None);
    }

    #[test]
    fn blu_ray_constraints_in_every_encoder() {
        for enc in Encoder::ALL {
            let a = video_args(enc, 6_000, 24).join(" ");
            assert!(a.contains("-g 24"), "{a}");
            assert!(a.contains("-b:v 6000k") && a.contains("-maxrate:v 30000k"), "{a}");
            assert!(a.contains("high"), "{a}");
            assert!(a.contains("4.1") || a.contains(" 41"), "{a}");
        }
        assert_eq!(gop(23.976), 24);
        assert_eq!(gop(59.94), 60);
    }

    #[test]
    fn plan_to_arguments() {
        let plan = Plan {
            video: Action::Reencode { scale: false },
            audio: vec![Action::Copy, Action::ToAc3, Action::Drop],
            subtitles: vec![Action::Copy, Action::Drop, Action::ToText],
        };
        let a = prepare_args(Encoder::Nvenc, Path::new("in.mkv"), Path::new("out.mkv"), &plan, 7_000, 23.976, false).join(" ");
        assert!(a.contains("-map 0:v:0 -map 0:a:0 -map 0:a:1 -map 0:s:0 -map 0:s:2 "), "{a}");
        assert!(!a.contains("0:a:2") && !a.contains("0:s:1"), "{a}");
        assert!(a.contains("-c:a:0 copy -c:a:1 ac3 -b:a:1 640k"), "{a}");
        assert!(a.contains("-c:s:0 copy -c:s:1 srt"), "{a}");
        assert!(a.contains("h264_nvenc") && a.contains("-vf format=yuv420p"), "{a}");
        assert!(a.ends_with("-f matroska out.mkv"), "{a}");

        let gpu = prepare_args(Encoder::Nvenc, Path::new("in.mkv"), Path::new("out.mkv"), &Plan { video: Action::Reencode { scale: true }, ..plan.clone() }, 7_000, 24.0, true).join(" ");
        assert!(gpu.contains("-hwaccel cuda -hwaccel_output_format cuda -i"), "{gpu}");
        assert!(gpu.contains("-vf scale_cuda=1920:1080:force_original_aspect_ratio=decrease:format=yuv420p,pad_cuda="), "{gpu}");
        let qsv = prepare_args(Encoder::Qsv, Path::new("in.mkv"), Path::new("out.mkv"), &plan, 7_000, 24.0, true).join(" ");
        assert!(qsv.contains("-hwaccel auto") && !qsv.contains("cuda"), "{qsv}");

        let copy = Plan { video: Action::Copy, audio: vec![Action::ToAc3], subtitles: vec![] };
        let a = prepare_args(Encoder::Nvenc, Path::new("in.mkv"), Path::new("out.mkv"), &copy, 7_000, 24.0, true).join(" ");
        assert!(a.contains("-c:v copy") && !a.contains("hwaccel") && !a.contains("nvenc"), "{a}");
        assert!(!copy.is_native() && copy.audio[0] == Action::ToAc3);
    }
}
