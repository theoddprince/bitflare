//! Long-running jobs (burning, image creation, disc reading) shown in the progress window.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bc_burn::{BurnError, BurnSettings, Event};
use bc_fs::iso9660::{self, IsoOptions};
use bc_fs::udf::{self, UdfOptions};
use bc_scsi::DevicePath;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

use crate::report::human_bytes;
use crate::{AppWindow, Shared, load_info, set_busy};

const LOG_LINES: usize = 14;

#[derive(Clone, Default)]
struct View {
    phase: String,
    fraction: f32,
    detail: String,
    log: Vec<String>,
}

struct JobUi {
    weak: Weak<AppWindow>,
    state: Shared,
    view: View,
    started: Instant,
    rate_from: (Instant, u64),
}

fn duration_text(secs: u64) -> String {
    if secs >= 3600 {
        format!("{} h {:02} min", secs / 3600, secs % 3600 / 60)
    } else if secs >= 60 {
        format!("{} min {:02} s", secs / 60, secs % 60)
    } else {
        format!("{secs} s")
    }
}

impl JobUi {
    fn new(weak: Weak<AppWindow>, state: Shared) -> Self {
        JobUi {
            weak,
            state,
            view: View::default(),
            started: Instant::now(),
            rate_from: (Instant::now(), 0),
        }
    }

    fn push(&self) {
        let v = self.view.clone();
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            ui.set_job_phase(v.phase.into());
            ui.set_job_fraction(v.fraction);
            ui.set_job_detail(v.detail.into());
            let start = v.log.len().saturating_sub(LOG_LINES);
            let lines: Vec<SharedString> = v.log[start..].iter().map(|l| l.into()).collect();
            ui.set_job_log(ModelRc::new(VecModel::from(lines)));
        });
    }

    fn log(&mut self, line: impl Into<String>) {
        let t = self.started.elapsed().as_secs();
        let line = format!("[{:02}:{:02}] {}", t / 60, t % 60, line.into());
        self.state.lock().unwrap().job_log.push(line.clone());
        self.view.log.push(line);
        self.push();
    }

    fn phase(&mut self, name: &str, done: u64) {
        self.view.phase = name.to_string();
        self.view.detail.clear();
        self.rate_from = (Instant::now(), done);
        self.log(name);
    }

    fn progress(&mut self, done: u64, total: u64) {
        self.view.fraction = if total == 0 { 0.0 } else { done as f32 / total as f32 };
        let secs = self.rate_from.0.elapsed().as_secs_f64();
        let moved = done.saturating_sub(self.rate_from.1);
        let mut detail = format!("{} of {}", human_bytes(done), human_bytes(total));
        if secs > 2.0 && moved > 0 {
            let rate = moved as f64 / secs;
            let left = ((total - done) as f64 / rate) as u64;
            detail.push_str(&format!(
                "   ·   {:.1} MB/s   ·   {} left",
                rate / (1024.0 * 1024.0),
                duration_text(left)
            ));
        }
        self.view.detail = detail;
        self.push();
    }

    /// Progress in units that are not bytes (Blu-ray authoring counts weighted milliseconds of
    /// programme): percent, time elapsed and time left, estimated from the whole job so far.
    fn timed(&mut self, done: u64, total: u64) {
        self.view.fraction = if total == 0 { 0.0 } else { done as f32 / total as f32 };
        let elapsed = self.started.elapsed().as_secs_f64();
        let mut detail = format!("{:.0}%   ·   {} elapsed", self.view.fraction * 100.0, duration_text(elapsed as u64));
        if elapsed > 10.0 && done > 0 && done < total {
            let left = (total - done) as f64 * elapsed / done as f64;
            detail.push_str(&format!("   ·   about {} left", duration_text(left as u64)));
        }
        self.view.detail = detail;
        self.push();
    }

    /// Progress for jobs that only know a fraction, such as erasing.
    fn fraction(&mut self, done: u64, total: u64) {
        self.view.fraction = if total == 0 { 0.0 } else { done as f32 / total as f32 };
        self.view.detail = format!("{:.0}% · {} elapsed", self.view.fraction * 100.0, duration_text(self.started.elapsed().as_secs()));
        self.push();
    }

    /// Offers "Burn Again" when the job ends.
    fn allow_retry(&self) {
        let _ = self.weak.upgrade_in_event_loop(|ui| ui.set_job_can_retry(true));
    }

    fn finish(self, ok: bool, message: String, can_eject: bool) {
        let state = self.state.clone();
        let elapsed = duration_text(self.started.elapsed().as_secs());
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            ui.set_job_running(false);
            ui.set_job_ok(ok);
            ui.set_job_can_eject(can_eject);
            if ok {
                ui.set_job_fraction(1.0);
                ui.set_job_phase("Done".into());
            } else {
                ui.set_job_phase("Stopped".into());
            }
            ui.set_job_result(format!("{message}  (total time {elapsed})").into());
            set_busy(&ui, &state, false, if ok { "Ready" } else { "Last job failed" });
            load_info(ui.as_weak(), state);
        });
    }
}

/// Opens the progress window and returns the cancel flag for the new job.
pub fn begin(ui: &AppWindow, state: &Shared, title: &str, is_burn: bool) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut s = state.lock().unwrap();
        s.job_cancel = cancel.clone();
        s.job_log.clear();
    }
    ui.set_job_is_burn(is_burn);
    ui.set_job_is_erase(false);
    ui.set_job_can_retry(false);
    ui.set_job_copy_feedback("".into());
    set_busy(ui, state, true, title);
    ui.set_job_title(title.into());
    ui.set_job_phase("Starting".into());
    ui.set_job_fraction(0.0);
    ui.set_job_detail("".into());
    ui.set_job_log(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    ui.set_job_result("".into());
    ui.set_job_running(true);
    ui.set_job_ok(false);
    ui.set_job_visible(true);
    cancel
}

/// The file system a compilation is laid out with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSystem {
    Udf,
    Iso,
}

impl FileSystem {
    pub fn name(self) -> &'static str {
        match self {
            FileSystem::Udf => "UDF 2.50",
            FileSystem::Iso => "ISO 9660 + Joliet",
        }
    }
}

fn build_image(
    job: &mut JobUi,
    sources: &[PathBuf],
    label: &str,
    fs: FileSystem,
    append: Option<bc_burn::AppendInfo>,
) -> Result<bc_fs::Image, String> {
    job.phase("Building file system", 0);
    let img = match fs {
        FileSystem::Udf => udf::build(sources, &UdfOptions::new(label)),
        FileSystem::Iso => {
            let mut opts = IsoOptions::new(label);
            if let Some(a) = append {
                job.log(format!(
                    "The disc is open: the new session starts at sector {} and keeps the {} items of \"{}\"",
                    a.start_lba,
                    a.previous.len(),
                    a.previous_label
                ));
                opts.start_lba = a.start_lba;
                opts.previous = a.previous;
            }
            iso9660::build(sources, &opts)
        }
    }
    .map_err(|e| e.to_string())?;
    job.log(format!(
        "{} volume \"{}\": {} new files, {} folders, {}",
        fs.name(),
        label,
        img.files,
        img.directories.saturating_sub(1),
        human_bytes(img.bytes())
    ));
    Ok(img)
}

/// What a burn job writes to disc.
pub enum BurnSource {
    /// Files and folders, laid out as a new volume.
    Compilation { sources: Vec<PathBuf>, label: String, fs: FileSystem },
    /// An existing image file, already opened.
    ImageFile(bc_fs::image_file::ImageFile),
    /// Audio files, decoded and burned disc-at-once.
    Audio { sources: Vec<bc_burn::dao::AudioSource> },
}

pub fn run_burn(
    weak: Weak<AppWindow>,
    state: Shared,
    cancel: Arc<AtomicBool>,
    dev: DevicePath,
    source: BurnSource,
    settings: BurnSettings,
    simulate: bool,
) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state);
        let mut drive = match bc_drive::Drive::open(&dev.path) {
            Ok(d) => d,
            Err(e) => return job.finish(false, format!("Cannot open drive {}: {e}", dev.label), false),
        };
        let dao = bc_burn::dao::DaoSettings { write_kbs: settings.write_kbs, test_write: simulate };
        let source = match source {
            BurnSource::Audio { sources } => return run_dao(job, drive, DaoSource::Files(sources), dao, cancel),
            BurnSource::ImageFile(f) if f.audio.is_some() => {
                job.log(format!("{}: {} ({})", f.format.name(), f.path.display(), f.note));
                return run_dao(job, drive, DaoSource::Layout(f.audio.expect("checked")), dao, cancel);
            }
            other => other,
        };
        let tracks: Vec<bc_fs::Image> = match source {
            BurnSource::Compilation { sources, label, fs } => {
                let append = match fs {
                    FileSystem::Iso => match bc_burn::prepare_append(&mut drive) {
                        Ok(a) => a,
                        Err(e) => return job.finish(false, e.to_string(), false),
                    },
                    FileSystem::Udf => None,
                };
                match build_image(&mut job, &sources, &label, fs, append) {
                    Ok(i) => vec![i],
                    Err(e) => return job.finish(false, format!("Could not prepare the disc: {e}"), false),
                }
            }
            BurnSource::ImageFile(f) => {
                job.log(format!("{}: {} ({})", f.format.name(), f.path.display(), f.note));
                std::iter::once(f.image).chain(f.extra_tracks).collect()
            }
            BurnSource::Audio { .. } => unreachable!("handled above"),
        };
        let refs: Vec<&bc_fs::Image> = tracks.iter().collect();
        let mut writing_started = false;
        let result = bc_burn::burn_tracks(&mut drive, &refs, &settings, &cancel, &mut |e| match e {
            Event::Phase(p) => {
                writing_started |= p == bc_burn::Phase::Writing;
                job.phase(p.label(), 0);
            }
            Event::Progress { done, total } => job.progress(done * bc_fs::SECTOR, total * bc_fs::SECTOR),
            Event::Log(l) => job.log(l),
        });
        drop(drive);
        match result {
            Ok(()) => {
                let msg = if settings.verify {
                    "Burn completed and verified successfully."
                } else {
                    "Burn completed successfully."
                };
                job.log(msg);
                job.finish(true, msg.into(), true);
            }
            Err(BurnError::Cancelled) => {
                let msg = if writing_started {
                    "Burning was cancelled. The disc is incomplete."
                } else {
                    "Burning was cancelled before anything was written."
                };
                job.finish(false, msg.into(), false);
            }
            Err(e) => {
                job.log(format!("Error: {e}"));
                job.finish(false, e.to_string(), false);
            }
        }
    });
}

pub fn run_save_image(
    weak: Weak<AppWindow>,
    state: Shared,
    cancel: Arc<AtomicBool>,
    sources: Vec<PathBuf>,
    label: String,
    fs: FileSystem,
    out: PathBuf,
) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state);
        let img = match build_image(&mut job, &sources, &label, fs, None) {
            Ok(i) => i,
            Err(e) => return job.finish(false, format!("Could not prepare the image: {e}"), false),
        };
        job.phase("Writing image file", 0);
        job.log(out.display().to_string());
        let result = (|| -> std::io::Result<bool> {
            let mut file = std::io::BufWriter::with_capacity(4 << 20, std::fs::File::create(&out)?);
            let mut reader = img.reader();
            let mut buf = vec![0u8; 4 << 20];
            let total = img.bytes();
            let mut done = 0u64;
            let mut last = Instant::now();
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                let n = reader.fill(&mut buf)?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n])?;
                done += n as u64;
                if last.elapsed().as_millis() >= 250 {
                    job.progress(done, total);
                    last = Instant::now();
                }
            }
            file.flush()?;
            job.progress(total, total);
            Ok(true)
        })();
        match result {
            Ok(true) => job.finish(true, format!("Image saved to {}", out.display()), false),
            Ok(false) => {
                let _ = std::fs::remove_file(&out);
                job.finish(false, "Image creation was cancelled.".into(), false);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out);
                job.finish(false, format!("Could not write the image: {e}"), false);
            }
        }
    });
}

/// Reads the disc in `dev` into `out`, or only computes its checksum when `out` is `None`.
pub fn run_read_disc(weak: Weak<AppWindow>, state: Shared, cancel: Arc<AtomicBool>, dev: DevicePath, out: Option<PathBuf>) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state);
        let mut drive = match bc_drive::Drive::open(&dev.path) {
            Ok(d) => d,
            Err(e) => return job.finish(false, format!("Cannot open drive {}: {e}", dev.label), false),
        };
        let mut sink: Box<dyn Write> = match &out {
            Some(path) => {
                job.log(format!("Saving to {}", path.display()));
                match std::fs::File::create(path) {
                    Ok(f) => Box::new(std::io::BufWriter::with_capacity(4 << 20, f)),
                    Err(e) => return job.finish(false, format!("Cannot create {}: {e}", path.display()), false),
                }
            }
            None => Box::new(std::io::sink()),
        };
        let result = bc_burn::read::read_disc(&mut drive, &mut sink, &cancel, &mut |e| match e {
            Event::Phase(p) => job.phase(p.label(), 0),
            Event::Progress { done, total } => job.progress(done * bc_fs::SECTOR, total * bc_fs::SECTOR),
            Event::Log(l) => job.log(l),
        });
        drop(sink);
        drop(drive);
        let discard = || {
            if let Some(p) = &out {
                let _ = std::fs::remove_file(p);
            }
        };
        match result {
            Ok(s) => {
                let msg = match &out {
                    Some(p) => format!("Image saved to {}. SHA-256 {}", p.display(), s.sha256),
                    None => format!("Disc SHA-256: {}", s.sha256),
                };
                job.finish(true, msg, true);
            }
            Err(BurnError::Cancelled) => {
                discard();
                job.finish(false, "Reading was cancelled.".into(), false);
            }
            Err(e) => {
                discard();
                job.log(format!("Error: {e}"));
                job.finish(false, e.to_string(), false);
            }
        }
    });
}

/// Computes the SHA-256 of the sectors an image file would put on disc.
pub fn run_checksum_image(weak: Weak<AppWindow>, state: Shared, cancel: Arc<AtomicBool>, file: bc_fs::image_file::ImageFile) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state);
        job.phase("Computing SHA-256", 0);
        job.log(file.path.display().to_string());
        let total = file.bytes();
        let mut last = Instant::now();
        let result = bc_fs::checksum::sha256_stream(
            file.reader(),
            |done| {
                if last.elapsed().as_millis() >= 250 || done == total {
                    job.progress(done, total);
                    last = Instant::now();
                }
            },
            || !cancel.load(Ordering::Relaxed),
        );
        match result {
            Ok(Some(hex)) => {
                job.log(format!("SHA-256: {hex}"));
                job.finish(true, format!("SHA-256: {hex}"), false);
            }
            Ok(None) => job.finish(false, "Checksum was cancelled.".into(), false),
            Err(e) => job.finish(false, format!("Could not read the image: {e}"), false),
        }
    });
}

/// Erases or formats the disc in `dev` according to a plan the user confirmed.
pub fn run_erase(weak: Weak<AppWindow>, state: Shared, cancel: Arc<AtomicBool>, dev: DevicePath, plan: bc_burn::erase::ErasePlan) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state);
        let mut drive = match bc_drive::Drive::open(&dev.path) {
            Ok(d) => d,
            Err(e) => return job.finish(false, format!("Cannot open drive {}: {e}", dev.label), false),
        };
        let mut started = false;
        let result = bc_burn::erase::erase(&mut drive, &plan, &cancel, &mut |e| match e {
            Event::Phase(p) => {
                if p == bc_burn::Phase::Erasing {
                    started = true;
                    job.log("The drive is erasing; this cannot be interrupted.");
                }
                job.phase(p.label(), 0);
            }
            Event::Progress { done, total } => job.fraction(done, total),
            Event::Log(l) => job.log(l),
        });
        drop(drive);
        match result {
            Ok(()) => job.finish(true, format!("The {} is erased and ready to use.", plan.profile.name()), true),
            Err(BurnError::Cancelled) if !started => job.finish(false, "Cancelled before anything was erased.".into(), false),
            Err(e) => {
                job.log(format!("Error: {e}"));
                job.finish(false, e.to_string(), false);
            }
        }
    });
}

enum DaoSource {
    Files(Vec<bc_burn::dao::AudioSource>),
    Layout(bc_fs::cd::CdLayout),
}

/// Disc-at-once CD burn: decodes audio files first when needed.
fn run_dao(mut job: JobUi, mut drive: bc_drive::Drive, source: DaoSource, settings: bc_burn::dao::DaoSettings, cancel: Arc<AtomicBool>) {
    let mut writing_started = false;
    let mut on_event = |job: &mut JobUi, e: Event| match e {
        Event::Phase(p) => {
            writing_started |= p == bc_burn::Phase::Writing;
            job.phase(p.label(), 0);
        }
        Event::Progress { done, total } if job.view.phase == bc_burn::Phase::Decoding.label() => job.fraction(done, total),
        Event::Progress { done, total } => job.progress(done * 2352, total * 2352),
        Event::Log(l) => job.log(l),
    };
    let (layout, _decoded) = match source {
        DaoSource::Layout(l) => (l, None),
        DaoSource::Files(files) => {
            match bc_burn::dao::prepare_audio(&files, None, None, &std::env::temp_dir(), &cancel, &mut |e| on_event(&mut job, e)) {
                Ok((l, d)) => (l, Some(d)),
                Err(BurnError::Cancelled) => return job.finish(false, "Cancelled while decoding; nothing was written.".into(), false),
                Err(e) => {
                    job.log(format!("Error: {e}"));
                    return job.finish(false, e.to_string(), false);
                }
            }
        }
    };
    let result = bc_burn::dao::burn_dao(&mut drive, &layout, &settings, &cancel, &mut |e| on_event(&mut job, e));
    drop(drive);
    match result {
        Ok(()) if settings.test_write => job.finish(true, "Simulation finished without errors. The disc is still blank; burn again without simulation to write it.".into(), false),
        Ok(()) => job.finish(true, "Audio CD written successfully.".into(), true),
        Err(BurnError::Cancelled) => {
            let msg = if writing_started { "Burning was cancelled. The CD is incomplete." } else { "Cancelled before anything was written." };
            job.finish(false, msg.into(), false);
        }
        Err(e) => {
            job.log(format!("Error: {e}"));
            job.finish(false, e.to_string(), false);
        }
    }
}

/// Rips an audio CD; looks it up in AccurateRip first when asked to.
pub fn run_rip(
    weak: Weak<AppWindow>,
    state: Shared,
    cancel: Arc<AtomicBool>,
    dev: DevicePath,
    disc: bc_burn::rip::AudioDisc,
    mut job_settings: bc_burn::album::AlbumRip,
    accuraterip: bool,
) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state.clone());
        if accuraterip {
            job.log("Looking the disc up in the AccurateRip database…");
            match bc_meta::accuraterip::lookup(&disc.toc()) {
                Ok(Some(r)) => {
                    job.log(format!("AccurateRip: the disc is in the database ({} pressing entries)", r.tracks.first().map(|t| t.len()).unwrap_or(0)));
                    job_settings.accuraterip = Some(r);
                }
                Ok(None) => job.log("AccurateRip: this disc is not in the database; tracks cannot be verified"),
                Err(e) => job.log(format!("AccurateRip lookup failed ({e}); ripping without it")),
            }
        }
        let mut drive = match bc_drive::Drive::open(&dev.path) {
            Ok(d) => d,
            Err(e) => return job.finish(false, format!("Cannot open drive {}: {e}", dev.label), false),
        };
        let result = bc_burn::album::rip_album(&mut drive, &disc, &job_settings, &cancel, &mut |e| match e {
            Event::Phase(p) => job.phase(p.label(), 0),
            Event::Progress { done, total } => job.progress(done * 2352, total * 2352),
            Event::Log(l) => job.log(l),
        });
        drop(drive);
        match result {
            Ok(r) => {
                let results: Vec<(u8, String)> = r
                    .tracks
                    .iter()
                    .map(|t| {
                        let status = match (t.report.suspicious.is_empty(), t.ar_confidence, job_settings.accuraterip.is_some()) {
                            (false, _, _) => format!("{} suspicious sectors", t.report.suspicious.len()),
                            (true, Some(c), _) => format!("Accurate ({c})"),
                            (true, None, true) => "OK, not in AccurateRip".to_string(),
                            (true, None, false) => "OK".to_string(),
                        };
                        (t.number, status)
                    })
                    .collect();
                state.lock().unwrap().rip_results = results;
                let bad = r.suspicious();
                let msg = format!(
                    "Ripped {} tracks to {}. {}{}",
                    r.tracks.len(),
                    r.folder.display(),
                    if job_settings.accuraterip.is_some() { format!("{} accurately ripped. ", r.accurate()) } else { String::new() },
                    if bad == 0 { "No read errors.".to_string() } else { format!("{bad} suspicious sectors; see the log.") }
                );
                job.log(&msg);
                job.finish(bad == 0, msg, true);
            }
            Err(BurnError::Cancelled) => job.finish(false, "Ripping was cancelled.".into(), false),
            Err(e) => {
                job.log(format!("Error: {e}"));
                job.finish(false, e.to_string(), false);
            }
        }
    });
}

/// Reads the source disc for a copy. With a target drive, writes it there right away;
/// otherwise keeps it as the pending copy and opens the tray for a blank disc.
pub fn run_copy(
    weak: Weak<AppWindow>,
    state: Shared,
    cancel: Arc<AtomicBool>,
    source: DevicePath,
    target: Option<DevicePath>,
    rip: bc_burn::rip::RipSettings,
    write: bc_burn::copy::CopyWriteSettings,
) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state.clone());
        let mut drive = match bc_drive::Drive::open(&source.path) {
            Ok(d) => d,
            Err(e) => return job.finish(false, format!("Cannot open drive {}: {e}", source.label), false),
        };
        let read = bc_burn::copy::read_source(&mut drive, &rip, &std::env::temp_dir(), &cancel, &mut |e| match e {
            Event::Phase(p) => job.phase(p.label(), 0),
            Event::Progress { done, total } => job.progress(done * 2048, total * 2048),
            Event::Log(l) => job.log(l),
        });
        let copy = match read {
            Ok(c) => Arc::new(c),
            Err(BurnError::Cancelled) => return job.finish(false, "Copy cancelled while reading.".into(), false),
            Err(e) => {
                job.log(format!("Error: {e}"));
                return job.finish(false, e.to_string(), false);
            }
        };
        job.log(format!("Read the source: {}", copy.summary));
        let Some(target) = target else {
            let _ = drive.eject();
            state.lock().unwrap().pending_copy = Some(copy.clone());
            return job.finish(
                true,
                format!("Read {}. Insert a blank disc into {} and click Write Copy.", copy.summary, source.label),
                false,
            );
        };
        drop(drive);
        write_pending(&mut job, &target, &copy, &write, &cancel, &state);
    });
}

/// Writes a pending copy to the disc in `target`.
pub fn run_write_copy(
    weak: Weak<AppWindow>,
    state: Shared,
    cancel: Arc<AtomicBool>,
    target: DevicePath,
    copy: Arc<bc_burn::copy::DiscCopy>,
    write: bc_burn::copy::CopyWriteSettings,
) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state.clone());
        write_pending(&mut job, &target, &copy, &write, &cancel, &state);
    });
}

fn write_pending(
    job: &mut JobUi,
    target: &DevicePath,
    copy: &Arc<bc_burn::copy::DiscCopy>,
    write: &bc_burn::copy::CopyWriteSettings,
    cancel: &AtomicBool,
    state: &Shared,
) {
    let mut drive = match bc_drive::Drive::open(&target.path) {
        Ok(d) => d,
        Err(e) => return finish_ref(job, false, format!("Cannot open drive {}: {e}", target.label), false),
    };
    let unit = if copy.is_cd_layout() { 2352 } else { 2048 };
    let mut writing_started = false;
    let result = bc_burn::copy::write_copy(&mut drive, copy, write, cancel, &mut |e| match e {
        Event::Phase(p) => {
            writing_started |= p == bc_burn::Phase::Writing;
            job.phase(p.label(), 0);
        }
        Event::Progress { done, total } => job.progress(done * unit, total * unit),
        Event::Log(l) => job.log(l),
    });
    drop(drive);
    match result {
        Ok(()) if write.simulate && copy.is_cd_layout() => {
            finish_ref(job, true, "Simulation finished without errors. Turn simulation off and click Write Copy to write the disc.".into(), false)
        }
        Ok(()) => {
            state.lock().unwrap().pending_copy = None;
            let verified = if write.verify && !copy.is_cd_layout() { " and verified" } else { "" };
            finish_ref(job, true, format!("Copy written{verified}: {}.", copy.summary), true);
        }
        Err(BurnError::Cancelled) => {
            let msg = if writing_started { "Writing was cancelled; the disc is incomplete. The copy is kept so you can try another disc." } else { "Cancelled before anything was written." };
            finish_ref(job, false, msg.into(), false);
        }
        Err(e) => {
            job.log(format!("Error: {e}"));
            finish_ref(job, false, format!("{e} The copy is kept so you can try again."), false);
        }
    }
}

/// `finish` for a job that is borrowed (the copy helpers share one `JobUi`).
fn finish_ref(job: &mut JobUi, ok: bool, message: String, can_eject: bool) {
    let taken = std::mem::replace(job, JobUi::new(job.weak.clone(), job.state.clone()));
    taken.finish(ok, message, can_eject);
}

/// Where an authored Blu-ray goes.
pub enum BlurayTarget {
    /// Keep the BDMV folder here.
    Folder(PathBuf),
    /// Author into a working folder on the same drive, then keep only the playable `.m2ts`
    /// files here, named after the title: what a Blu-ray player opens from a USB stick.
    Usb(PathBuf),
    /// Author into a temporary folder, then burn it to the disc in `dev`.
    Burn { dev: DevicePath, settings: BurnSettings },
}

/// A Blu-ray authored for burning, kept after a failed burn so the next attempt does not
/// convert the video again.
pub struct AuthoredBluray {
    pub dir: PathBuf,
    /// What it was made from: see [`bluray_key`].
    key: String,
}

const BURN_STAGING_PREFIX: &str = "bitflare-bluray-";

/// Identifies the episodes and options a Blu-ray was authored from: the files (path, size and
/// modification time) and every option, so a changed file or setting means converting again.
fn bluray_key(files: &[PathBuf], opts: &bc_video::author::AuthorOptions) -> String {
    let mut key = format!("{opts:?}");
    for f in files {
        let meta = std::fs::metadata(f).ok();
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        key.push_str(&format!("|{}:{:?}:{:?}", f.display(), meta.map(|m| m.len()), modified));
    }
    key
}

/// Deletes the kept Blu-ray, if any (episodes cleared, app closing).
pub fn discard_authored(state: &Shared) {
    if let Some(a) = state.lock().unwrap().bd_authored.take() {
        let _ = std::fs::remove_dir_all(a.dir);
    }
}

/// Deletes Blu-ray folders a previous run left in the temporary folder (it was closed or
/// crashed while one was kept).
pub fn remove_stale_bluray_staging() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(BURN_STAGING_PREFIX) && e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// A file or folder name made from a disc title: letters, digits, spaces and hyphens.
pub fn name_from_title(title: &str, fallback: &str) -> String {
    let name: String = title.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).collect();
    if name.trim().is_empty() { fallback.to_string() } else { name.trim().to_string() }
}

/// True when `dir` is on a FAT or FAT32 volume, which cannot hold files of 4 GB or more.
#[cfg(windows)]
pub fn is_fat(dir: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetVolumePathNameW(file: *const u16, root: *mut u16, len: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_len: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            fs_name: *mut u16,
            fs_name_len: u32,
        ) -> i32;
    }
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 261];
    let mut fs = [0u16; 32];
    // SAFETY: both buffers are writable for the lengths passed; `path` is NUL-terminated.
    let ok = unsafe {
        GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), fs.as_mut_ptr(), fs.len() as u32) != 0
    };
    let end = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
    // "FAT" and "FAT32"; exFAT has no such limit.
    ok && String::from_utf16_lossy(&fs[..end]).to_ascii_uppercase().starts_with("FAT")
}

#[cfg(not(windows))]
pub fn is_fat(_dir: &std::path::Path) -> bool {
    false
}

/// Moves each episode's clip out of the authored folder `out` into `dir`, as "Title.m2ts"
/// (one file) or "Title - 01.m2ts"… (several); never overwrites. Returns the files written.
fn export_usb(out: &std::path::Path, dir: &std::path::Path, title: &str, count: usize) -> std::io::Result<Vec<PathBuf>> {
    let base = name_from_title(title, "Blu-ray");
    let width = count.to_string().len().max(2);
    let mut written = Vec::new();
    for i in 0..count {
        let src = out.join("BDMV").join("STREAM").join(format!("{:05}.m2ts", i + 1));
        let stem = if count == 1 { base.clone() } else { format!("{base} - {:0width$}", i + 1) };
        let mut dst = dir.join(format!("{stem}.m2ts"));
        let mut n = 2;
        while dst.exists() {
            dst = dir.join(format!("{stem} ({n}).m2ts"));
            n += 1;
        }
        // Same drive, so normally an instant rename; copy if the drive refuses it.
        if std::fs::rename(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
        written.push(dst);
    }
    Ok(written)
}

/// Authors a Blu-ray from MKV episodes, then saves or burns it.
pub fn run_bluray(
    weak: Weak<AppWindow>,
    state: Shared,
    cancel: Arc<AtomicBool>,
    files: Vec<PathBuf>,
    opts: bc_video::author::AuthorOptions,
    target: BlurayTarget,
) {
    std::thread::spawn(move || {
        let mut job = JobUi::new(weak, state.clone());
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        // A burn reuses the Blu-ray kept from a failed attempt when it was made from the same
        // episodes and options; anything else kept is out of date and goes.
        let key = matches!(target, BlurayTarget::Burn { .. }).then(|| bluray_key(&files, &opts));
        let reused = if key.is_none() {
            None
        } else {
            let mut st = state.lock().unwrap();
            match st.bd_authored.take() {
                Some(a) if key.as_ref() == Some(&a.key) && a.dir.join("BDMV").is_dir() => Some(a.dir),
                Some(a) => {
                    let _ = std::fs::remove_dir_all(a.dir);
                    None
                }
                None => None,
            }
        };
        let (out, staging) = match &target {
            BlurayTarget::Folder(p) => (p.clone(), false),
            BlurayTarget::Usb(dir) => (dir.join(format!(".bitflare-usb-{stamp}")), true),
            BlurayTarget::Burn { .. } => {
                (reused.clone().unwrap_or_else(|| std::env::temp_dir().join(format!("{BURN_STAGING_PREFIX}{stamp}"))), true)
            }
        };
        let cleanup = |out: &PathBuf| {
            if staging {
                let _ = std::fs::remove_dir_all(out);
            }
        };
        if reused.is_some() {
            job.log(format!("Using the Blu-ray converted for the last attempt: {}", out.display()));
        } else {
            let mut opts = opts.clone();
            let needs_ffmpeg = files.iter().any(|f| bc_video::author::analyze(f).is_ok_and(|i| !i.plan.is_native()));
            if needs_ffmpeg {
                let path = match bc_video::ffmpeg::find() {
                    Some(p) => p,
                    None => {
                        job.phase("Downloading FFmpeg", 0);
                        job.log("Some episodes need converting (for example HEVC video to H.264); downloading FFmpeg once.");
                        match bc_video::ffmpeg::download(&cancel, &mut |d, t| job.progress(d, t)) {
                            Ok(p) => p,
                            Err(e) => {
                                cleanup(&out);
                                return job.finish(false, format!("Could not get FFmpeg: {e}"), false);
                            }
                        }
                    }
                };
                job.phase("Checking the video encoder", 0);
                let encoder = bc_video::ffmpeg::detect_encoder(&path);
                job.log(format!("FFmpeg: {} ({})", path.display(), encoder.label()));
                opts.ffmpeg = Some(bc_video::ffmpeg::Ffmpeg { path, encoder });
            }
            job.log(format!("Authoring into {}", out.display()));
            let result = bc_video::author::author(&files, &out, &opts, &cancel, &mut |p| match p {
                bc_video::author::Progress::Phase(s) => job.phase(&s, 0),
                bc_video::author::Progress::Fraction { done, total } => job.timed(done, total),
                bc_video::author::Progress::Log(l) => job.log(l),
            });
            if let Err(e) = result {
                cleanup(&out);
                return match e {
                    bc_video::author::AuthorError::Cancelled => job.finish(false, "Cancelled; nothing was written to a disc.".into(), false),
                    e => {
                        job.log(format!("Error: {e}"));
                        job.finish(false, e.to_string(), false)
                    }
                };
            }
        }
        let (dev, settings) = match target {
            BlurayTarget::Folder(_) => {
                return job.finish(true, format!("Blu-ray folder saved to {}. Open it in VLC to check it, or burn it later.", out.display()), false);
            }
            BlurayTarget::Usb(dir) => {
                job.phase("Copying the video to the USB stick", 0);
                let result = export_usb(&out, &dir, &opts.title, files.len());
                cleanup(&out);
                return match result {
                    Ok(written) => {
                        for f in &written {
                            job.log(format!("Saved {}", f.display()));
                        }
                        let names: Vec<String> = written.iter().filter_map(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
                        let what = if names.len() == 1 { names[0].clone() } else { format!("{} videos", names.len()) };
                        job.finish(
                            true,
                            format!("Saved {what} to {}. Plug the stick into your player and open it from its USB or Video section.", dir.display()),
                            false,
                        )
                    }
                    Err(e) => {
                        job.log(format!("Error: {e}"));
                        job.finish(false, format!("Could not save the video to {}: {e}", dir.display()), false)
                    }
                };
            }
            BlurayTarget::Burn { dev, settings } => (dev, settings),
        };
        // From here on the converted Blu-ray is kept unless the disc is burned: another attempt
        // (a new disc, a lower speed) then starts at once.
        let keep = |job: &JobUi| {
            state.lock().unwrap().bd_authored = Some(AuthoredBluray { dir: out.clone(), key: key.clone().unwrap_or_default() });
            job.allow_retry();
        };
        const KEPT: &str = " The converted Blu-ray is kept: insert a new disc and press Burn Again, or Burn Blu-ray later, to burn it without converting again.";
        job.phase("Building the disc file system", 0);
        let label: String = opts.title.chars().filter(|c| !c.is_control()).take(30).collect();
        let label = if label.trim().is_empty() { "BLURAY".to_string() } else { label };
        let img = match bc_fs::udf::build(&[out.join("BDMV"), out.join("CERTIFICATE")], &UdfOptions::new(&label)) {
            Ok(i) => i,
            Err(e) => {
                cleanup(&out);
                return job.finish(false, format!("Could not build the disc image: {e}"), false);
            }
        };
        job.log(format!("UDF 2.50 Blu-ray volume: {}", human_bytes(img.bytes())));
        let mut drive = match bc_drive::Drive::open(&dev.path) {
            Ok(d) => d,
            Err(e) => {
                keep(&job);
                return job.finish(false, format!("Cannot open drive {}: {e}.{KEPT}", dev.label), false);
            }
        };
        let mut writing_started = false;
        let result = bc_burn::burn(&mut drive, &img, &settings, &cancel, &mut |e| match e {
            Event::Phase(p) => {
                writing_started |= p == bc_burn::Phase::Writing;
                job.phase(p.label(), 0);
            }
            Event::Progress { done, total } => job.progress(done * bc_fs::SECTOR, total * bc_fs::SECTOR),
            Event::Log(l) => job.log(l),
        });
        drop(drive);
        match result {
            Ok(()) => {
                cleanup(&out);
                job.finish(true, "Blu-ray burned and verified. It is ready for your player.".into(), true)
            }
            Err(BurnError::Cancelled) => {
                keep(&job);
                let msg = if writing_started { "Burning was cancelled. The disc is incomplete." } else { "Cancelled before anything was written." };
                job.finish(false, format!("{msg}{KEPT}"), false);
            }
            Err(e) => {
                job.log(format!("Error: {e}"));
                keep(&job);
                job.finish(false, format!("{e}{KEPT}"), false);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authored(clips: usize) -> PathBuf {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("bitflare-usb-test-{stamp}"));
        let stream = root.join("out").join("BDMV").join("STREAM");
        std::fs::create_dir_all(&stream).unwrap();
        std::fs::create_dir_all(root.join("stick")).unwrap();
        for i in 1..=clips + 1 {
            // The extra clip stands for the menu, which must stay behind.
            std::fs::write(stream.join(format!("{i:05}.m2ts")), format!("clip {i}")).unwrap();
        }
        root
    }

    #[test]
    fn usb_export_names_a_single_movie_after_its_title() {
        let root = authored(1);
        let written = export_usb(&root.join("out"), &root.join("stick"), "First Blood: 1982", 1).unwrap();
        assert_eq!(written, vec![root.join("stick").join("First Blood_ 1982.m2ts")]);
        assert_eq!(std::fs::read_to_string(&written[0]).unwrap(), "clip 1");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn usb_export_numbers_episodes_and_never_overwrites() {
        let root = authored(2);
        let stick = root.join("stick");
        std::fs::write(stick.join("Show - 01.m2ts"), "older").unwrap();
        let written = export_usb(&root.join("out"), &stick, "Show", 2).unwrap();
        assert_eq!(written, vec![stick.join("Show - 01 (2).m2ts"), stick.join("Show - 02.m2ts")]);
        assert_eq!(std::fs::read_to_string(stick.join("Show - 01.m2ts")).unwrap(), "older");
        assert!(!stick.join("Show - 03.m2ts").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn untitled_discs_get_a_fallback_name() {
        assert_eq!(name_from_title("  ", "Blu-ray"), "Blu-ray");
        assert_eq!(name_from_title("A/B", "Blu-ray"), "A_B");
    }

    #[cfg(windows)]
    #[test]
    fn the_system_drive_is_not_fat() {
        assert!(!is_fat(&std::env::temp_dir()));
    }
}
