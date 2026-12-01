use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};
use bc_burn::{BurnSettings, Event};
use bc_drive::{Drive, MediaFamily, MediaState, Profile, TocEntry};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "bitflare-cli", version, about = "Bitflare disc burning suite — diagnostic command-line tool")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List optical drives
    Drives,
    /// Show drive capabilities and the inserted disc
    Info {
        /// Drive (e.g. E:, /dev/sr0). Defaults to the only drive present.
        drive: Option<String>,
    },
    /// Open the tray
    Eject { drive: Option<String> },
    /// Close the tray
    Load { drive: Option<String> },
    /// Check that the drive can be locked for exclusive access (writes nothing)
    LockTest { drive: Option<String> },
    /// Build a UDF 2.50 or ISO 9660 + Joliet image file from files and folders
    MakeImage {
        #[arg(long, default_value = "NEW_DISC")]
        label: String,
        /// File system: udf (UDF 2.50, for DVD and Blu-ray) or iso (ISO 9660 + Joliet, for CDs)
        #[arg(long, default_value = "udf")]
        fs: FileSystem,
        output: std::path::PathBuf,
        #[arg(required = true)]
        sources: Vec<std::path::PathBuf>,
    },
    /// Burn files and folders to the inserted disc. With --fs iso, an open disc gets a new
    /// session that keeps the files already on it
    Burn {
        #[arg(required = true)]
        sources: Vec<PathBuf>,
        #[arg(long, default_value = "NEW_DISC")]
        label: String,
        /// File system: udf (UDF 2.50) or iso (ISO 9660 + Joliet; needed for CDs and multi-session)
        #[arg(long, default_value = "udf")]
        fs: FileSystem,
        #[arg(long)]
        drive: Option<String>,
        /// Write speed as a multiple of 1x for the inserted media (e.g. 4). Default: maximum.
        #[arg(long)]
        speed: Option<f64>,
        #[arg(long)]
        no_verify: bool,
        /// Leave the disc open so another session can be added later
        #[arg(long)]
        no_finalize: bool,
    },
    /// Burn an audio CD from WAV, FLAC, MP3 or Ogg Vorbis files, in the order given
    BurnAudio {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[arg(long)]
        drive: Option<String>,
        /// Seconds of silence between tracks
        #[arg(long, default_value_t = 2.0)]
        gap: f64,
        #[arg(long)]
        speed: Option<f64>,
        /// Rehearse the burn with the laser off; the disc stays blank
        #[arg(long)]
        simulate: bool,
    },
    /// Burn an image file (.iso, or a .cue with data and/or audio tracks) to the inserted disc
    BurnImage {
        image: PathBuf,
        /// Drive (e.g. E:, /dev/sr0). Defaults to the only drive present.
        #[arg(long)]
        drive: Option<String>,
        /// Write speed as a multiple of 1x for the inserted media (e.g. 4). Default: maximum.
        #[arg(long)]
        speed: Option<f64>,
        /// Skip reading the disc back after burning
        #[arg(long)]
        no_verify: bool,
        /// Leave the disc appendable instead of finalizing it
        #[arg(long)]
        no_finalize: bool,
        /// Audio BIN/CUE only: rehearse the burn with the laser off
        #[arg(long)]
        simulate: bool,
    },
    /// Read a data disc (DVD, Blu-ray, data CD) into an .iso file
    ReadImage {
        output: PathBuf,
        #[arg(long)]
        drive: Option<String>,
    },
    /// Erase a CD-RW or DVD-RW (also formats DVD+RW, BD-RE and DVD-RAM). Shows the plan unless --yes is given
    Erase {
        #[arg(long)]
        drive: Option<String>,
        /// Erase every sector instead of a quick erase
        #[arg(long)]
        full: bool,
        /// Actually erase; without it the plan is only printed
        #[arg(long)]
        yes: bool,
    },
    /// Format a BD-RE, DVD+RW or DVD-RAM (also erases CD-RW and DVD-RW). Shows the plan unless --yes is given
    Format {
        #[arg(long)]
        drive: Option<String>,
        /// BD-RE: certify every sector (takes hours)
        #[arg(long)]
        full: bool,
        /// BD-RE: format without spare areas, for the most capacity
        #[arg(long)]
        no_spare: bool,
        #[arg(long)]
        yes: bool,
    },
    /// Show an audio CD's tracks, CD-Text and disc IDs (offline)
    CdInfo { drive: Option<String> },
    /// Rip an audio CD to FLAC or WAV, with a cue sheet and a log
    Rip {
        #[arg(long)]
        drive: Option<String>,
        /// Folder the album folder is created in
        #[arg(long, default_value = ".")]
        out: PathBuf,
        #[arg(long, default_value = "flac")]
        format: RipFormat,
        /// Drive read offset in samples (see accuraterip.com/driveoffsets.htm)
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        offset: i32,
        /// Read each block once (no comparison of two reads)
        #[arg(long)]
        fast: bool,
        /// Do not ask the drive for C2 error pointers
        #[arg(long)]
        no_c2: bool,
        /// Only these track numbers (comma separated)
        #[arg(long, value_delimiter = ',')]
        tracks: Vec<u8>,
        /// Look up names on musicbrainz.org (sends the disc's TOC)
        #[arg(long)]
        musicbrainz: bool,
        /// Check the rip against the AccurateRip database (sends the disc's IDs)
        #[arg(long)]
        accuraterip: bool,
    },
    /// Copy a disc 1:1 (data discs, audio and mixed-mode CDs), through a temporary image
    Copy {
        /// Source drive. Defaults to the only drive present.
        #[arg(long)]
        from: Option<String>,
        /// Target drive; omit to swap discs in the source drive
        #[arg(long)]
        to: Option<String>,
        /// Read offset in samples, for audio tracks
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        offset: i32,
        #[arg(long)]
        speed: Option<f64>,
        #[arg(long)]
        no_verify: bool,
        /// CDs written disc-at-once: rehearse with the laser off
        #[arg(long)]
        simulate: bool,
    },
    /// Make a Blu-ray (BDMV) from MKV episodes: converts audio and subtitles, adds a menu
    MakeBluray {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Folder the BDMV structure is written to
        #[arg(long)]
        out: PathBuf,
        /// Title on the menu (default: from the first file)
        #[arg(long, default_value = "")]
        title: String,
        /// Subtitle languages to include (ISO 639-2, comma separated), "all" or "none"
        #[arg(long, default_value = "all")]
        subs: String,
        #[arg(long)]
        no_menu: bool,
        /// Burn the result to the blank disc in this drive
        #[arg(long)]
        burn: Option<String>,
        #[arg(long)]
        speed: Option<f64>,
        /// Disc size in GB (25 or 50); re-encoded video is sized to fill it
        #[arg(long, default_value_t = 25)]
        disc: u32,
    },
    /// Redraw the episode menu of a Blu-ray folder made by make-bluray, keeping the episodes
    RebuildMenu {
        /// The folder make-bluray wrote (the one holding BDMV)
        folder: PathBuf,
        /// Title on the menu
        #[arg(long)]
        title: String,
    },
    /// Show the length and tags of audio files, decoding each once to check it
    AudioInfo {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// List the files inside an ISO 9660 / Joliet image
    LsImage { image: PathBuf },
    /// Print the SHA-256 of an image file, or of the disc in a drive
    Checksum {
        /// An image file, or a drive such as E: or /dev/sr0
        target: String,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RipFormat {
    Flac,
    Wav,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum FileSystem {
    Udf,
    Iso,
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Drives => drives(),
        Cmd::Info { drive } => info(&resolve(drive)?),
        Cmd::Eject { drive } => Ok(Drive::open(&resolve(drive)?)?.eject()?),
        Cmd::Load { drive } => Ok(Drive::open(&resolve(drive)?)?.load()?),
        Cmd::MakeImage { label, fs, output, sources } => make_image(&label, fs, &output, &sources),
        Cmd::LsImage { image } => ls_image(&image),
        Cmd::AudioInfo { files } => audio_info(&files),
        Cmd::CdInfo { drive } => cd_info(&resolve(drive)?),
        Cmd::MakeBluray {
            files,
            out,
            title,
            subs,
            no_menu,
            burn,
            speed,
            disc,
        } => make_bluray(&files, &out, &title, &subs, !no_menu, burn.as_deref(), speed, disc),
        Cmd::RebuildMenu { folder, title } => {
            let n = bc_video::author::rebuild_menu(&folder, &title)?;
            println!("Menu \"{}\" redrawn with {n} episode buttons in {}", title.trim(), folder.display());
            Ok(())
        }
        Cmd::Copy {
            from,
            to,
            offset,
            speed,
            no_verify,
            simulate,
        } => {
            let from = resolve(from)?;
            copy_disc(&from, to.as_deref(), offset, speed, !no_verify, simulate)
        }
        Cmd::Rip {
            drive,
            out,
            format,
            offset,
            fast,
            no_c2,
            tracks,
            musicbrainz,
            accuraterip,
        } => {
            let settings = bc_burn::rip::RipSettings { secure: !fast, use_c2: !no_c2, read_offset: offset, ..Default::default() };
            let format = match format {
                RipFormat::Flac => bc_audio::encode::Format::Flac,
                RipFormat::Wav => bc_audio::encode::Format::Wav,
            };
            rip(&resolve(drive)?, &out, format, settings, tracks, musicbrainz, accuraterip)
        }
        Cmd::Burn {
            sources,
            label,
            fs,
            drive,
            speed,
            no_verify,
            no_finalize,
        } => burn_files(&sources, &label, fs, &resolve(drive)?, speed, !no_verify, !no_finalize),
        Cmd::BurnImage {
            image,
            drive,
            speed,
            no_verify,
            no_finalize,
            simulate,
        } => burn_image(&image, &resolve(drive)?, speed, !no_verify, !no_finalize, simulate),
        Cmd::BurnAudio {
            files,
            drive,
            gap,
            speed,
            simulate,
        } => burn_audio(&files, &resolve(drive)?, gap, speed, simulate),
        Cmd::ReadImage { output, drive } => read_image(&output, &resolve(drive)?),
        Cmd::Checksum { target } => checksum(&target),
        Cmd::Erase { drive, full, yes } => erase(&resolve(drive)?, full, true, yes),
        Cmd::Format {
            drive,
            full,
            no_spare,
            yes,
        } => erase(&resolve(drive)?, full, !no_spare, yes),
        Cmd::LockTest { drive } => {
            let mut d = Drive::open(&resolve(drive)?)?;
            let t = d.transport();
            println!("Device:   {}", t.device_name().unwrap_or_else(|| "?".into()));
            match t.lock_exclusive() {
                Ok(()) => println!("Lock:     acquired"),
                Err(e) => println!("Lock:     failed ({e})"),
            }
            let inq = d.inquiry()?;
            println!("Owner can still send commands: {} {}", inq.vendor, inq.product);
            let path = resolve(None).unwrap_or_default();
            match Drive::open(&path).and_then(|mut other| other.inquiry()) {
                Ok(_) => println!("Second opener: ALLOWED (lock is not protecting the drive)"),
                Err(e) => println!("Second opener: blocked ({e})"),
            }
            drop(d);
            match Drive::open(&path).and_then(|mut other| other.inquiry()) {
                Ok(_) => println!("After release: second opener allowed again"),
                Err(e) => println!("After release: still blocked ({e})"),
            }
            println!("Lock:     released");
            Ok(())
        }
    }
}

fn make_image(label: &str, fs: FileSystem, output: &std::path::Path, sources: &[std::path::PathBuf]) -> Result<()> {
    let img = match fs {
        FileSystem::Udf => bc_fs::udf::build(sources, &bc_fs::udf::UdfOptions::new(label))?,
        FileSystem::Iso => bc_fs::iso9660::build(sources, &bc_fs::iso9660::IsoOptions::new(label))?,
    };
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(output)?);
    std::io::copy(&mut img.reader(), &mut out)?;
    println!(
        "{} sectors, {} files, {} folders -> {}",
        img.sectors(),
        img.files,
        img.directories,
        output.display()
    );
    Ok(())
}

/// Returns the cursor to the start of the line, so progress redraws in place.
const CR: char = '\r';

/// Prints engine events to stderr, redrawing a single progress line.
fn printer() -> impl FnMut(Event) {
    let mut phase = String::new();
    move |e| match e {
        Event::Phase(p) => {
            phase = p.label().to_string();
            eprintln!("
{phase}");
        }
        Event::Progress { done, total } => {
            let pct = if total == 0 { 100.0 } else { done as f64 * 100.0 / total as f64 };
            eprint!("{CR}  {phase}: {pct:5.1}%  ({done} / {total} sectors)   ");
            let _ = std::io::stderr().flush();
        }
        Event::Log(l) => eprintln!("
  {l}"),
    }
}

fn speed_kbs(d: &mut Drive, speed: Option<f64>) -> Result<Option<u16>> {
    let Some(x) = speed else { return Ok(None) };
    let (profile, _) = d.profiles()?;
    Ok(Some((x * bc_burn::one_x_kbs(profile) as f64).round().min(u16::MAX as f64) as u16))
}

fn burn_files(sources: &[PathBuf], label: &str, fs: FileSystem, drive: &str, speed: Option<f64>, verify: bool, finalize: bool) -> Result<()> {
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    let img = match fs {
        FileSystem::Udf => bc_fs::udf::build(sources, &bc_fs::udf::UdfOptions::new(label))?,
        FileSystem::Iso => {
            let mut opts = bc_fs::iso9660::IsoOptions::new(label);
            if let Some(a) = bc_burn::prepare_append(&mut d)? {
                println!(
                    "The disc is open: adding a session at sector {} that keeps {} items of \"{}\"",
                    a.start_lba,
                    a.previous.len(),
                    a.previous_label
                );
                opts.start_lba = a.start_lba;
                opts.previous = a.previous;
            }
            bc_fs::iso9660::build(sources, &opts)?
        }
    };
    println!("{} files, {} folders, {} sectors", img.files, img.directories, img.sectors());
    let settings = BurnSettings { write_kbs: speed_kbs(&mut d, speed)?, finalize, verify };
    bc_burn::burn(&mut d, &img, &settings, &AtomicBool::new(false), &mut printer())?;
    println!("\nDone{}.", if verify { ", verified" } else { "" });
    Ok(())
}

fn burn_audio(files: &[PathBuf], drive: &str, gap: f64, speed: Option<f64>, simulate: bool) -> Result<()> {
    use bc_burn::dao::{self, AudioSource, DaoSettings};
    let mut sources = Vec::new();
    for f in files {
        let info = bc_audio::probe(f)?;
        println!("{:>6.1} s  {}", info.seconds(), f.display());
        sources.push(AudioSource {
            path: f.clone(),
            title: info.title,
            performer: info.artist,
            pregap: (gap * 75.0).round() as u32,
        });
    }
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    let cancel = AtomicBool::new(false);
    let (layout, _decoded) = dao::prepare_audio(&sources, None, None, &std::env::temp_dir(), &cancel, &mut printer())?;
    let settings = DaoSettings { write_kbs: speed_kbs(&mut d, speed)?, test_write: simulate };
    dao::burn_dao(&mut d, &layout, &settings, &cancel, &mut printer())?;
    println!("
Done.");
    Ok(())
}

fn burn_image(path: &Path, drive: &str, speed: Option<f64>, verify: bool, finalize: bool, simulate: bool) -> Result<()> {
    let file = bc_fs::image_file::open(path)?;
    println!("{}: {} ({})", file.format.name(), path.display(), file.note);
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    if let Some(layout) = &file.audio {
        let settings = bc_burn::dao::DaoSettings { write_kbs: speed_kbs(&mut d, speed)?, test_write: simulate };
        bc_burn::dao::burn_dao(&mut d, layout, &settings, &AtomicBool::new(false), &mut printer())?;
        println!("
Done. Audio tracks cannot be verified byte for byte, so no verification was run.");
        return Ok(());
    }
    let settings = BurnSettings { write_kbs: speed_kbs(&mut d, speed)?, finalize, verify };
    bc_burn::burn_tracks(&mut d, &file.tracks(), &settings, &AtomicBool::new(false), &mut printer())?;
    println!("\nDone{}.", if verify { ", verified" } else { "" });
    Ok(())
}

fn read_image(output: &Path, drive: &str) -> Result<()> {
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    let mut out = std::io::BufWriter::with_capacity(4 << 20, std::fs::File::create(output)?);
    let r = bc_burn::read::read_disc(&mut d, &mut out, &AtomicBool::new(false), &mut printer());
    drop(out);
    match r {
        Ok(s) => {
            println!("
{} sectors -> {}
SHA-256 {}", s.sectors, output.display(), s.sha256);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(output);
            Err(e.into())
        }
    }
}

fn erase(drive: &str, full: bool, spare_areas: bool, yes: bool) -> Result<()> {
    use bc_burn::erase::{self, EraseMode};
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    let mode = if full { EraseMode::Full } else { EraseMode::Quick };
    let plan = erase::plan(&mut d, mode, spare_areas)?;
    println!("{}
Expected time: {}", plan.description, plan.estimate);
    if !yes {
        println!("Nothing was changed. Run again with --yes to erase the disc in {drive}.");
        return Ok(());
    }
    erase::erase(&mut d, &plan, &AtomicBool::new(false), &mut printer())?;
    println!("
The disc is empty.");
    Ok(())
}

fn checksum(target: &str) -> Result<()> {
    let path = Path::new(target);
    if path.is_file() {
        let file = bc_fs::image_file::open(path)?;
        let total = file.bytes();
        let hex = bc_fs::checksum::sha256_stream(
            file.reader(),
            |done| eprint!("{CR}  {:5.1}%", done as f64 * 100.0 / total.max(1) as f64),
            || true,
        )?
        .expect("not cancelled");
        eprintln!();
        println!("{hex}  {target}");
    } else {
        let mut d = Drive::open(target).with_context(|| format!("{target} is neither a file nor a drive"))?;
        let s = bc_burn::read::read_disc(&mut d, &mut std::io::sink(), &AtomicBool::new(false), &mut printer())?;
        println!("
{}  {target} ({} sectors)", s.sha256, s.sectors);
    }
    Ok(())
}

fn copy_disc(from: &str, to: Option<&str>, offset: i32, speed: Option<f64>, verify: bool, simulate: bool) -> Result<()> {
    use bc_burn::copy::{self, CopyWriteSettings};
    let cancel = AtomicBool::new(false);
    let rip = bc_burn::rip::RipSettings { read_offset: offset, ..Default::default() };
    let copy = {
        let mut src = Drive::open(from).with_context(|| format!("opening {from}"))?;
        let c = copy::read_source(&mut src, &rip, &std::env::temp_dir(), &cancel, &mut printer())?;
        println!("
Read {}", c.summary);
        if to.is_none() {
            src.eject()?;
            print!("Insert a blank disc into {from} and press Enter... ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let _ = src.load();
        }
        c
    };
    let target = to.unwrap_or(from);
    let mut dst = Drive::open(target).with_context(|| format!("opening {target}"))?;
    // Give the drive time to spin the new disc up.
    for _ in 0..60 {
        if matches!(dst.media_state()?, MediaState::Ready) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let settings = CopyWriteSettings { write_kbs: speed_kbs(&mut dst, speed)?, verify, simulate };
    copy::write_copy(&mut dst, &copy, &settings, &cancel, &mut printer())?;
    println!("
Copy finished.");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn make_bluray(files: &[PathBuf], out: &Path, title: &str, subs: &str, menu: bool, burn: Option<&str>, speed: Option<f64>, disc: u32) -> Result<()> {
    use bc_video::author::{self, AuthorOptions, Progress};
    use bc_video::ffmpeg;
    let mut files = files.to_vec();
    files.sort();
    let languages: Option<Vec<String>> = match subs {
        "all" => None,
        "none" => Some(Vec::new()),
        list => Some(list.split(',').map(|s| s.trim().to_string()).collect()),
    };
    let capacity = if disc >= 50 { 50_050_629_632 } else { 25_025_314_816 };
    let mut infos = Vec::new();
    for f in &files {
        let i = author::analyze(f)?;
        if let Some(p) = &i.problem {
            bail!("{}: {p}", f.display());
        }
        if let Some(r) = &i.reencode_reason {
            println!("{}: {r}, will be re-encoded to H.264", f.display());
        }
        infos.push(i);
    }
    let count = |i: &author::EpisodeInfo| author::selected_subtitles(i, languages.as_deref());
    let kbps = author::plan_kbps(&infos, &count, capacity, 0);
    let total: u64 = infos.iter().map(|i| i.estimated_bytes(count(i), kbps.unwrap_or(0))).sum();
    println!("{} files, about {:.1} GB on disc", files.len(), total as f64 / 1e9);
    let ff = if infos.iter().any(|i| !i.plan.is_native()) {
        let path = match ffmpeg::find() {
            Some(p) => p,
            None if ffmpeg::can_download() => {
                println!("Downloading FFmpeg (needed to convert these files)...");
                ffmpeg::download(&AtomicBool::new(false), &mut |d, t| eprint!("{CR}  {:.0} of {:.0} MB", d as f64 / 1e6, t as f64 / 1e6))
                    .map_err(|e| anyhow::anyhow!(e))?
            }
            None => bail!("these files need converting, which needs FFmpeg; install it and put it on PATH (or set BITFLARE_FFMPEG)"),
        };
        let encoder = ffmpeg::detect_encoder(&path);
        println!("FFmpeg: {} ({})", path.display(), encoder.label());
        Some(ffmpeg::Ffmpeg { path, encoder })
    } else {
        None
    };
    let opts = AuthorOptions { subtitle_languages: languages, menu, title: title.to_string(), ffmpeg: ff, capacity: Some(capacity) };
    let cancel = AtomicBool::new(false);
    author::author(&files, out, &opts, &cancel, &mut |p| match p {
        Progress::Phase(s) => eprintln!("
{s}"),
        Progress::Fraction { done, total } => eprint!("{CR}  {:5.1}%", done as f64 * 100.0 / total.max(1) as f64),
        Progress::Log(l) => eprintln!("
  {l}"),
    })?;
    println!("
Blu-ray folder: {}", out.display());
    if let Some(drive) = burn {
        let label: String = bc_video::author::series_title(title).chars().take(30).collect();
        let label = if label.trim().is_empty() { "BLURAY".to_string() } else { label };
        let img = bc_fs::udf::build(&[out.join("BDMV"), out.join("CERTIFICATE")], &bc_fs::udf::UdfOptions::new(&label))?;
        let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
        let settings = BurnSettings { write_kbs: speed_kbs(&mut d, speed)?, finalize: true, verify: true };
        bc_burn::burn(&mut d, &img, &settings, &cancel, &mut printer())?;
        println!("
Blu-ray burned and verified.");
    }
    Ok(())
}

fn cd_info(drive: &str) -> Result<()> {
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    let disc = bc_burn::rip::inspect_audio_cd(&mut d)?;
    for t in &disc.tracks {
        let secs = t.sectors / 75;
        println!(
            "{:>3}  {:<5} {:>3}:{:02}  start {:>6}{}",
            t.number,
            if t.audio { "audio" } else { "data" },
            secs / 60,
            secs % 60,
            t.start,
            if t.pre_emphasis { "  (pre-emphasis)" } else { "" }
        );
    }
    let toc = disc.toc();
    let ids = bc_meta::accuraterip::disc_ids(&toc);
    println!("AccurateRip ID: {:08x}-{:08x}-{:08x}", ids.id1, ids.id2, ids.cddb);
    println!("MusicBrainz ID: {}", bc_meta::musicbrainz::disc_id(&toc));
    match bc_burn::album::cd_text_info(&mut d, &disc) {
        Some(i) => {
            println!("CD-Text: {} / {}", i.artist, i.album);
            for (n, (t, a)) in i.tracks.iter().enumerate() {
                println!("  {:>2}. {t}{}", n + 1, if a.is_empty() { String::new() } else { format!(" ({a})") });
            }
        }
        None => println!("CD-Text: none"),
    }
    Ok(())
}

fn rip(
    drive: &str,
    out: &Path,
    format: bc_audio::encode::Format,
    settings: bc_burn::rip::RipSettings,
    only: Vec<u8>,
    musicbrainz: bool,
    accuraterip: bool,
) -> Result<()> {
    use bc_burn::album::{self, AlbumInfo, AlbumRip};
    let mut d = Drive::open(drive).with_context(|| format!("opening {drive}"))?;
    let inq = d.inquiry()?;
    let disc = bc_burn::rip::inspect_audio_cd(&mut d)?;
    let toc = disc.toc();
    let mut info = album::cd_text_info(&mut d, &disc).unwrap_or_default();
    if musicbrainz {
        match bc_meta::musicbrainz::lookup(&toc) {
            Ok(albums) if !albums.is_empty() => {
                let a = &albums[0];
                println!("MusicBrainz: {} / {}{}", a.artist, a.title, if albums.len() > 1 { format!(" (1 of {} releases)", albums.len()) } else { String::new() });
                info = AlbumInfo { album: a.title.clone(), artist: a.artist.clone(), date: a.date.clone(), tracks: a.tracks.clone() };
            }
            Ok(_) => println!("MusicBrainz: disc not found"),
            Err(e) => println!("MusicBrainz: lookup failed ({e})"),
        }
    }
    let ar = if accuraterip {
        match bc_meta::accuraterip::lookup(&toc) {
            Ok(Some(r)) => {
                println!("AccurateRip: disc found");
                Some(r)
            }
            Ok(None) => {
                println!("AccurateRip: disc not in the database");
                None
            }
            Err(e) => {
                println!("AccurateRip: lookup failed ({e})");
                None
            }
        }
    } else {
        None
    };
    let job = AlbumRip {
        rip: settings,
        format,
        output_root: out.to_path_buf(),
        only,
        info,
        accuraterip: ar,
        drive_name: format!("{} {} ({})", inq.vendor, inq.product, inq.revision),
    };
    let r = album::rip_album(&mut d, &disc, &job, &AtomicBool::new(false), &mut printer())?;
    println!(
        "
{} tracks -> {}
{} accurately ripped, {} suspicious sectors. Log: {}",
        r.tracks.len(),
        r.folder.display(),
        r.accurate(),
        r.suspicious(),
        r.log_path.display()
    );
    Ok(())
}

fn audio_info(files: &[PathBuf]) -> Result<()> {
    for f in files {
        let i = bc_audio::probe(f)?;
        let started = std::time::Instant::now();
        let bytes = bc_audio::decode_to_cd(f, &mut std::io::sink(), &|| false, &mut |_| {})?;
        let decoded = bytes.div_ceil(bc_audio::SECTOR_BYTES);
        println!("{}", f.display());
        println!(
            "  {} Hz, {} ch, {:.2} s ({} sectors; decoded {} sectors in {:.1} s)",
            i.sample_rate,
            i.channels,
            i.seconds(),
            i.sectors,
            decoded,
            started.elapsed().as_secs_f64()
        );
        for (k, v) in [("title", &i.title), ("artist", &i.artist), ("album", &i.album)] {
            if let Some(v) = v {
                println!("  {k}: {v}");
            }
        }
    }
    Ok(())
}

fn ls_image(path: &Path) -> Result<()> {
    use bc_fs::iso_read::{self, FsKind, StreamSource};
    let mut src = StreamSource(std::fs::File::open(path)?);
    match iso_read::detect(&mut src, 0)? {
        FsKind::Iso9660 => {}
        FsKind::Udf => bail!("this is a UDF-only image; listing UDF contents is not supported yet"),
        FsKind::Unknown => bail!("no ISO 9660 file system found"),
    }
    let vol = iso_read::read_volume(&mut src, 0)?;
    println!("Volume \"{}\" ({}), {} sectors", vol.label, if vol.joliet { "Joliet" } else { "ISO 9660" }, vol.volume_sectors);
    for e in &vol.entries {
        if e.is_dir {
            println!("{:>14}  {}/", "", e.path);
        } else {
            println!("{:>14}  {}", e.size, e.path);
        }
    }
    Ok(())
}

fn resolve(drive: Option<String>) -> Result<String> {
    if let Some(d) = drive {
        return Ok(d);
    }
    let all = bc_scsi::enumerate()?;
    match all.as_slice() {
        [] => bail!("no optical drives found"),
        [one] => Ok(one.path.clone()),
        _ => bail!(
            "several drives found ({}); name one explicitly",
            all.iter().map(|d| d.label.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn drives() -> Result<()> {
    let all = bc_scsi::enumerate()?;
    if all.is_empty() {
        println!("No optical drives found.");
        return Ok(());
    }
    for dev in all {
        let desc = Drive::open(&dev.path)
            .and_then(|mut d| d.inquiry())
            .map(|i| format!("{} {} ({})", i.vendor, i.product, i.revision))
            .unwrap_or_else(|e| format!("<{e}>"));
        println!("{:<6} {}", dev.label, desc);
    }
    Ok(())
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn info(path: &str) -> Result<()> {
    let mut d = Drive::open(path).with_context(|| format!("opening {path}"))?;
    let inq = d.inquiry()?;
    println!("Drive:        {} {} (firmware {})", inq.vendor, inq.product, inq.revision);
    if !inq.is_mmc() {
        println!("Warning: peripheral type {:#04x} is not an MMC optical device", inq.peripheral_type);
    }

    let (current, supported) = d.profiles().unwrap_or((Profile::NONE, Vec::new()));
    if !supported.is_empty() {
        let names: Vec<_> = supported
            .iter()
            .filter(|p| !matches!(p.family(), MediaFamily::None | MediaFamily::Other))
            .map(|p| p.name())
            .collect();
        println!("Media types:  {}", names.join(", "));
    }

    match d.cd_capabilities() {
        Ok(c) => {
            println!(
                "CD features:  audio extraction {}, accurate stream {}, C2 pointers {}, R-W subchannel {}, underrun protection {}",
                yes(c.cdda_supported),
                yes(c.cdda_accurate),
                yes(c.c2_pointers),
                yes(c.rw_subchannel),
                yes(c.buffer_underrun_protection)
            );
        }
        Err(e) => println!("CD features:  unavailable ({e})"),
    }

    println!();
    match d.media_state()? {
        MediaState::NoMedium => {
            println!("Disc:         none");
            return Ok(());
        }
        MediaState::BecomingReady => {
            println!("Disc:         spinning up - try again in a moment");
            return Ok(());
        }
        MediaState::NotReady(s) => {
            println!("Disc:         not ready ({s})");
            return Ok(());
        }
        MediaState::Ready => {}
    }

    println!(
        "Disc:         {}{}{}",
        current.name(),
        if current.is_rewritable() { ", rewritable" } else { "" },
        if current.is_recordable() && !current.is_rewritable() { ", recordable" } else { "" }
    );

    let di = d.disc_info().ok();
    if let Some(di) = &di {
        println!(
            "Status:       {:?}, last session {:?}, {} session(s), tracks {}-{}",
            di.status, di.last_session, di.sessions, di.first_track, di.last_track_last_session
        );
    }
    if let Some(cap) = d.capacity().ok().filter(|c| c.last_lba > 0) {
        println!("Used:         {} blocks ({})", cap.last_lba as u64 + 1, mib(cap.bytes()));
    }
    if let Some(di) = di.filter(|di| di.is_appendable())
        && let Ok(free) = d.free_blocks(&di)
    {
        println!("Free:         {} blocks ({})", free, mib(free as u64 * 2048));
    }
    if current.family() == MediaFamily::Dvd {
        match d.dvd_copy_protection() {
            Ok(p) if p.is_protected() => println!(
                "Protection:   {} - burncraft will not copy this disc",
                p.name()
            ),
            Ok(_) => println!("Protection:   none"),
            Err(e) => println!("Protection:   unknown ({e})"),
        }
    }

    match d.write_speeds() {
        Ok(v) if !v.is_empty() => {
            let one_x = match current.family() {
                MediaFamily::Bd => 4495.0,
                MediaFamily::Dvd => 1385.0,
                _ => 176.4,
            };
            let list: Vec<_> = v
                .iter()
                .map(|&k| format!("{:.1}x ({:.1} MB/s)", k as f64 / one_x, k as f64 / 1000.0))
                .collect();
            println!("Write speeds: {}", list.join(", "));
        }
        Ok(_) => println!("Write speeds: none reported for this disc"),
        Err(e) => println!("Write speeds: unavailable ({e})"),
    }
    println!("Write access: {}", if d.transport().can_write() { "yes" } else { "no (run as administrator)" });
    match bc_burn::inspect_target(&mut d) {
        Ok(t) => println!("Burn target:  {} with {} free sectors", t.profile.name(), t.capacity_sectors),
        Err(e) => println!("Burn target:  not usable ({e})"),
    }

    if let Ok(toc) = d.toc() {
        println!();
        println!("Track  Type   Start LBA   Length");
        let lengths = toc.track_lengths();
        for (t, (_, len)) in toc.tracks.iter().zip(lengths) {
            println!(
                "{:>5}  {:<5}  {:>9}  {:>7}",
                t.number,
                if t.is_data() { "data" } else { "audio" },
                t.lba,
                len
            );
        }
        if let Some(TocEntry { lba, .. }) = toc.leadout {
            println!("lead-out      {:>9}", lba);
        }
    }
    Ok(())
}

fn mib(bytes: u64) -> String {
    format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
}
