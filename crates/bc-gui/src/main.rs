#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod install;
mod jobs;
mod report;
mod settings;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bc_burn::{BD_1X_KBS, BurnSettings, CD_1X_KBS, DVD_1X_KBS};
use bc_drive::{MediaFamily, Profile};
use bc_fs::image_file::{self, ImageFile};
use bc_scsi::DevicePath;
use jobs::{BurnSource, FileSystem};
use report::{Report, human_bytes};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

slint::include_modules!();

/// Media presets of the Data Disc capacity selector, in user-data bytes. Index 0 is "inserted disc".
const MEDIA_BYTES: [u64; 6] = [
    0,
    360_000 * 2048,
    2_295_104 * 2048,
    4_173_824 * 2048,
    12_219_392 * 2048,
    24_438_784 * 2048,
];

struct AudioEntry {
    path: PathBuf,
    title: String,
    artist: String,
    sectors: u64,
}

/// What the burn dialog was opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BurnKind {
    #[default]
    Data,
    Image,
    Audio,
    Bluray,
}

/// Sectors on an 80- and a 74-minute CD.
const CD_SECTORS: [u64; 2] = [360_000, 333_000];

fn mmss(sectors: u64) -> String {
    let secs = sectors / 75;
    format!("{}:{:02}", secs / 60, secs % 60)
}

struct DataEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    bytes: u64,
    files: u64,
}

#[derive(Default)]
struct AppState {
    drives: Vec<DevicePath>,
    selected: usize,
    busy: bool,
    disc_free: Option<u64>,
    has_disc: Option<bool>,
    disc_profile: Option<Profile>,
    write_speeds: Vec<u32>,
    data: Vec<DataEntry>,
    speeds: Vec<Option<u16>>,
    job_cancel: Arc<AtomicBool>,
    /// Full log of the current or last job, for "Copy Log".
    job_log: Vec<String>,
    /// The image file chosen on the Disc Images page, or why it could not be opened.
    image: Option<Result<ImageFile, String>>,
    burn_kind: BurnKind,
    audio: Vec<AudioEntry>,
    /// The inserted audio CD and the names chosen for it.
    rip_disc: Option<bc_burn::rip::AudioDisc>,
    rip_info: bc_burn::album::AlbumInfo,
    rip_folder: PathBuf,
    /// Per-track results of the last rip, shown in the track list.
    rip_results: Vec<(u8, String)>,
    drive_name: String,
    /// Drive to select once drives are found (from the saved settings).
    preferred_drive: Option<String>,
    /// MKV episodes for the Blu-ray Video page.
    bd_files: Vec<bc_video::author::EpisodeInfo>,
    /// Subtitle languages found in them: (ISO 639-2 code, name, included).
    bd_langs: Vec<(String, String, bool)>,
    /// A disc read for copying, waiting for a blank disc.
    pending_copy: Option<Arc<bc_burn::copy::DiscCopy>>,
    /// Whether the inserted disc can be saved as an image: its size, or the reason it cannot.
    read_source: Option<Result<u64, String>>,
    /// The erase plan shown in the confirmation dialog.
    erase_plan: Option<bc_burn::erase::ErasePlan>,
    /// The inserted write-once disc holds a session and can take another.
    open_session: bool,
    /// The Blu-ray converted for a burn that failed, kept for the next attempt.
    bd_authored: Option<jobs::AuthoredBluray>,
}

type Shared = Arc<Mutex<AppState>>;

/// Write speed choices for the inserted disc, with the recommended default index.
/// Uses the speeds the drive reports for this disc; falls back to common values otherwise.
fn speed_choices(profile: Option<Profile>, reported: &[u32]) -> (Vec<(String, Option<u16>)>, usize) {
    let profile = profile.unwrap_or(Profile::BD_R_SRM);
    let speeds: Vec<u32> = if reported.is_empty() {
        let (unit, steps): (f64, &[f64]) = match profile.family() {
            MediaFamily::Bd => (BD_1X_KBS as f64, &[6.0, 4.0, 2.0]),
            MediaFamily::Cd => (CD_1X_KBS as f64, &[48.0, 24.0, 16.0, 8.0]),
            _ => (DVD_1X_KBS as f64, &[16.0, 8.0, 4.0, 2.4]),
        };
        steps.iter().map(|x| (x * unit).round() as u32).collect()
    } else {
        reported.to_vec()
    };
    let max_label = if reported.is_empty() {
        "Maximum".to_string()
    } else {
        format!("Maximum  ({})", report::speed_label(speeds[0], profile).split("  ").next().unwrap_or(""))
    };
    let mut v = vec![(max_label, None)];
    for &k in &speeds {
        v.push((report::speed_label(k, profile), Some(k.min(u16::MAX as u32) as u16)));
    }
    // Recommend 4x on Blu-ray, 8x on DVD and 16x on CD: reliable without being slow.
    let target = report::one_x_kbs(profile)
        * match profile.family() {
            MediaFamily::Bd => 4.0,
            MediaFamily::Cd => 16.0,
            _ => 8.0,
        };
    let default = speeds
        .iter()
        .enumerate()
        .min_by_key(|(_, k)| ((**k as f64 - target).abs()) as u64)
        .map(|(i, _)| i + 1)
        .unwrap_or(0);
    (v, default)
}

fn file_system(ui: &AppWindow) -> FileSystem {
    if ui.get_fs_index() == 1 { FileSystem::Iso } else { FileSystem::Udf }
}

fn volume_label(ui: &AppWindow) -> String {
    let l = ui.get_volume_label().trim().to_string();
    if l.is_empty() { "NEW_DISC".into() } else { l }
}

fn table(rows: impl IntoIterator<Item = Vec<String>>) -> ModelRc<ModelRc<SharedString>> {
    let rows: Vec<ModelRc<SharedString>> = rows
        .into_iter()
        .map(|r| ModelRc::new(VecModel::from(r.into_iter().map(SharedString::from).collect::<Vec<_>>())))
        .collect();
    ModelRc::new(VecModel::from(rows))
}

fn info_rows(rows: &[(String, String)]) -> ModelRc<InfoRow> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|(k, v)| InfoRow {
                key: k.into(),
                value: v.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

pub(crate) fn set_busy(ui: &AppWindow, state: &Shared, busy: bool, status: &str) {
    state.lock().unwrap().busy = busy;
    ui.set_busy(busy);
    ui.set_status_text(status.into());
    update_data_view(ui, state);
}

fn current_drive(state: &Shared) -> Option<DevicePath> {
    let s = state.lock().unwrap();
    s.drives.get(s.selected).cloned()
}

fn refresh_drives(weak: Weak<AppWindow>, state: Shared) {
    if let Some(ui) = weak.upgrade() {
        set_busy(&ui, &state, true, "Searching for optical drives…");
    }
    std::thread::spawn(move || {
        let found = bc_scsi::enumerate();
        let named: Vec<(DevicePath, String)> = match &found {
            Ok(list) => list
                .iter()
                .map(|dev| {
                    let model = bc_drive::Drive::open(&dev.path)
                        .and_then(|mut d| d.inquiry())
                        .map(|i| format!("{} {}", i.vendor, i.product))
                        .unwrap_or_else(|_| "Optical drive".into());
                    (dev.clone(), format!("{}   {}", dev.label, model))
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        let error = found.err().map(|e| e.to_string());
        let st = state.clone();
        let _ = weak.clone().upgrade_in_event_loop(move |ui| {
            {
                let mut s = st.lock().unwrap();
                s.drives = named.iter().map(|(d, _)| d.clone()).collect();
                if let Some(want) = s.preferred_drive.take()
                    && let Some(i) = s.drives.iter().position(|d| d.label == want)
                {
                    s.selected = i;
                }
                s.selected = s.selected.min(s.drives.len().saturating_sub(1));
            }
            let names: Vec<SharedString> = named.iter().map(|(_, n)| n.into()).collect();
            ui.set_drive_names(ModelRc::new(VecModel::from(names)));
            let sel = st.lock().unwrap().selected;
            ui.set_drive_index(sel as i32);
            ui.set_drive_ok(!named.is_empty());
            set_busy(&ui, &st, false, "Ready");
            match (error, named.is_empty()) {
                (Some(e), _) => {
                    ui.set_status_text(format!("Drive detection failed: {e}").into());
                    ui.set_disc_summary("No drive".into());
                }
                (None, true) => {
                    ui.set_status_text("No optical drives found.".into());
                    ui.set_disc_summary("No drive".into());
                    ui.set_drive_rows(info_rows(&[("Status".into(), "No optical drive detected".into())]));
                    ui.set_disc_rows(info_rows(&[]));
                }
                (None, false) => load_info(ui.as_weak(), st),
            }
        });
    });
}

pub(crate) fn load_info(weak: Weak<AppWindow>, state: Shared) {
    let Some(dev) = current_drive(&state) else { return };
    if let Some(ui) = weak.upgrade() {
        set_busy(&ui, &state, true, &format!("Reading drive {}…", dev.label));
    }
    std::thread::spawn(move || {
        let result = report::gather(&dev.label, &dev.path);
        let st = state.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            match result {
                Ok(r) => apply_report(&ui, &st, r),
                Err(e) => {
                    ui.set_drive_rows(info_rows(&[("Error".into(), e.clone())]));
                    ui.set_disc_rows(info_rows(&[]));
                    ui.set_track_rows(table(Vec::new()));
                    ui.set_disc_summary("Drive unavailable".into());
                    {
                        let mut s = st.lock().unwrap();
                        s.disc_free = None;
                        s.disc_profile = None;
                        s.write_speeds.clear();
                        s.read_source = Some(Err(e.clone()));
                    }
                    set_busy(&ui, &st, false, &e);
                    update_data_view(&ui, &st);
                    return;
                }
            }
            set_busy(&ui, &st, false, "Ready");
        });
    });
}

fn apply_report(ui: &AppWindow, state: &Shared, r: Report) {
    ui.set_drive_rows(info_rows(&r.drive_rows));
    ui.set_disc_rows(info_rows(&r.disc_rows));
    ui.set_track_rows(table(r.tracks.iter().map(|t| t.to_vec())));
    ui.set_disc_summary(r.summary.into());
    {
        let mut s = state.lock().unwrap();
        s.disc_free = r.free_bytes;
        s.has_disc = Some(r.has_disc);
        s.disc_profile = r.has_disc.then_some(r.profile);
        s.write_speeds = r.write_speeds.clone();
        s.read_source = Some(r.read_source.clone());
        s.open_session = r.open_session;
        s.drive_name = r.drive_name.clone();
        let new_disc = r.audio_cd.as_ref().map(|(d, _)| d.clone());
        if new_disc != s.rip_disc {
            s.rip_results.clear();
            s.rip_info = r.audio_cd.as_ref().and_then(|(_, n)| n.clone()).unwrap_or_default();
            ui.set_rip_album(s.rip_info.album.clone().into());
            ui.set_rip_artist(s.rip_info.artist.clone().into());
        }
        s.rip_disc = new_disc;
    }
    // CDs need ISO 9660, and so does adding a session to an open disc.
    if (r.profile.family() == MediaFamily::Cd && r.has_disc) || r.open_session {
        ui.set_fs_index(1);
    }
    update_data_view(ui, state);
}

fn eject(weak: Weak<AppWindow>, state: Shared) {
    let Some(dev) = current_drive(&state) else { return };
    if let Some(ui) = weak.upgrade() {
        set_busy(&ui, &state, true, "Ejecting…");
    }
    std::thread::spawn(move || {
        let r = bc_drive::Drive::open(&dev.path).and_then(|mut d| d.eject());
        let st = state.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| match r {
            Ok(()) => load_info(ui.as_weak(), st),
            Err(e) => set_busy(&ui, &st, false, &format!("Eject failed: {e}")),
        });
    });
}

fn dir_size(path: &Path) -> (u64, u64) {
    let mut bytes = 0;
    let mut files = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&p) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if let Ok(m) = e.metadata() {
                bytes += m.len();
                files += 1;
            }
        }
    }
    (bytes, files)
}

fn update_data_view(ui: &AppWindow, state: &Shared) {
    let s = state.lock().unwrap();
    let rows = s.data.iter().map(|e| {
        vec![
            e.name.clone(),
            if e.is_dir { format!("Folder ({} files)", e.files) } else { "File".into() },
            human_bytes(e.bytes),
            e.path.parent().map(|p| p.display().to_string()).unwrap_or_default(),
        ]
    });
    ui.set_data_rows(table(rows));
    let total: u64 = s.data.iter().map(|e| e.bytes).sum();
    ui.set_data_total_text(human_bytes(total).into());

    let media = ui.get_media_index().max(0) as usize;
    let capacity = if media == 0 { s.disc_free } else { MEDIA_BYTES.get(media).copied() };
    let over = match capacity {
        Some(cap) if cap > 0 => {
            ui.set_data_capacity_text(human_bytes(cap).into());
            ui.set_data_fill((total as f64 / cap as f64) as f32);
            total > cap
        }
        _ => {
            ui.set_data_capacity_text(if media == 0 { "no writable disc" } else { "—" }.into());
            ui.set_data_fill(0.0);
            false
        }
    };
    ui.set_data_over(over);
    let fits_disc = s.disc_free.is_some_and(|free| total <= free);
    let udf_on_open_disc = s.open_session && file_system(ui) == FileSystem::Udf;
    ui.set_can_burn(!s.busy && !s.data.is_empty() && fits_disc && !udf_on_open_disc);
    let hint = if s.busy {
        "Please wait — a task is running."
    } else if udf_on_open_disc {
        "This disc already holds a session. Choose ISO 9660 + Joliet to add a new session that keeps its files."
    } else if s.open_session && fits_disc && !s.data.is_empty() {
        "Ready to burn. A new session will be added; the files already on the disc stay visible."
    } else if over {
        "The compilation is larger than the target disc. Remove some items."
    } else if s.data.is_empty() {
        "Add files or folders to start."
    } else if fits_disc {
        "Ready to burn."
    } else if s.disc_free.is_some() {
        "The compilation does not fit on the inserted disc."
    } else if s.disc_profile.is_some_and(|p| p.is_rewritable()) {
        "This rewritable disc is not ready to burn. Erase or format it on the Erase Disc page first."
    } else if s.has_disc == Some(true) {
        "The inserted disc is finalized or not writable. Insert a blank or rewritable disc to burn."
    } else {
        "Insert a blank or rewritable disc to burn."
    };
    ui.set_burn_hint(hint.into());
    if ui.get_data_selected() >= s.data.len() as i32 {
        ui.set_data_selected(-1);
    }
    update_images_view(ui, &s);
    update_erase_view(ui, &s);
    update_audio_view(ui, &s);
    update_rip_view(ui, &s);
    update_copy_view(ui, &s);
    update_bd_view(ui, &s);
}

/// Whether FFmpeg is already available (looked up once; it starts a process).
fn ffmpeg_present() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| bc_video::ffmpeg::find().is_some())
}

/// Subtitle tracks of an episode that the ticked languages keep.
fn bd_subs(s: &AppState, f: &bc_video::author::EpisodeInfo) -> usize {
    f.subtitles.iter().filter(|(c, _)| s.bd_langs.iter().any(|(l, _, on)| l == c && *on)).count()
}

fn bd_capacity(ui: &AppWindow) -> u64 {
    if ui.get_bd_media_index() == 1 { 50_050_629_632 } else { 25_025_314_816 }
}

/// Bytes the Blu-ray will take with the chosen languages, and the video bitrate (kbit/s) when
/// some episodes are re-encoded (sized to fill the disc).
fn bd_bytes(s: &AppState, capacity: u64) -> (u64, Option<u32>) {
    let subs = |f: &bc_video::author::EpisodeInfo| bd_subs(s, f);
    let kbps = bc_video::author::plan_kbps(&s.bd_files, &subs, capacity, 0);
    let total = s.bd_files.iter().map(|f| f.estimated_bytes(bd_subs(s, f), kbps.unwrap_or(0))).sum();
    (total, kbps)
}

fn update_bd_view(ui: &AppWindow, s: &AppState) {
    let rows = s.bd_files.iter().enumerate().map(|(i, f)| {
        let mins = f.seconds / 60.0;
        vec![
            (i + 1).to_string(),
            f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            format!("{}:{:02}", mins as u64 / 60, mins as u64 % 60),
            format!("{}p{}", f.height, f.fps.map(|r| format!(" {r:.3}").trim_end_matches('0').trim_end_matches('.').to_string()).unwrap_or_default()),
            match (&f.problem, &f.reencode_reason) {
                (Some(p), _) => format!("Cannot use: {p}"),
                (None, Some(r)) => format!("Re-encode {r} to H.264"),
                (None, None) if !f.plan.is_native() => "OK, audio/subtitles converted".to_string(),
                (None, None) => format!("OK, {} subtitle tracks", f.subtitles.len()),
            },
        ]
    });
    ui.set_bd_rows(table(rows));
    let langs: Vec<BdLang> = s.bd_langs.iter().map(|(_, name, on)| BdLang { name: name.into(), on: *on }).collect();
    ui.set_bd_langs(ModelRc::new(VecModel::from(langs)));
    let cap = bd_capacity(ui);
    let (total, kbps) = bd_bytes(s, cap);
    let over = match kbps {
        Some(k) => k < bc_video::ffmpeg::MIN_KBPS,
        None => total > cap,
    };
    let rate = kbps.filter(|_| !over).map(|k| format!("  ·  video re-encoded at {:.1} Mbit/s", k as f64 / 1000.0)).unwrap_or_default();
    ui.set_bd_size_text(format!("about {}  of  {}{rate}", human_bytes(total.min(cap)), human_bytes(cap)).into());
    ui.set_bd_fill((total as f64 / cap as f64) as f32);
    ui.set_bd_over(over);
    let usable = !s.bd_files.is_empty() && s.bd_files.iter().all(|f| f.problem.is_none());
    let bd_in_drive = matches!(s.disc_profile, Some(p) if p.family() == MediaFamily::Bd && p.is_recordable());
    let fits_disc = s.disc_free.is_some_and(|free| total <= free);
    ui.set_can_save_bd(!s.busy && usable);
    ui.set_can_burn_bd(!s.busy && usable && !over && bd_in_drive && fits_disc);
    let hint = if s.busy {
        "Please wait — a task is running.".to_string()
    } else if s.bd_files.is_empty() {
        "Add the episodes, in order. File names like S01E01 sort themselves.".to_string()
    } else if !usable {
        "Some files cannot go on a Blu-ray as they are (see the list).".to_string()
    } else if over && kbps.is_some() {
        "Too many episodes for one disc: the video would look poor. Remove some episodes (put them on a second disc) or choose BD-50.".to_string()
    } else if over {
        "Too big for this disc. Untick some subtitle languages, remove episodes, or choose BD-50.".to_string()
    } else if !bd_in_drive {
        "Insert a blank BD-R or a formatted BD-RE to burn, or save the Blu-ray folder.".to_string()
    } else if !fits_disc {
        "The inserted disc does not have enough free space.".to_string()
    } else if kbps.is_some_and(|k| k < 6_000) {
        format!(
            "Ready, but {} episodes on one disc means the video is re-encoded at only {:.1} Mbit/s (soft picture). For better quality put fewer episodes on each disc, or choose BD-50.",
            s.bd_files.len(),
            kbps.unwrap_or(0) as f64 / 1000.0
        )
    } else if s.bd_files.iter().any(|f| !f.plan.is_native()) {
        format!(
            "Ready to burn {} episodes. Some are converted with FFmpeg first{}.",
            s.bd_files.len(),
            if !ffmpeg_present() { " (Bitflare downloads it, about 200 MB, the first time)" } else { "" }
        )
    } else {
        format!("Ready to burn {} episodes.", s.bd_files.len())
    };
    ui.set_bd_hint(hint.into());
    if ui.get_bd_selected() >= s.bd_files.len() as i32 {
        ui.set_bd_selected(-1);
    }
}

/// Rebuilds the subtitle language list from the files, keeping earlier choices.
fn refresh_bd_langs(s: &mut AppState) {
    let mut langs: Vec<(String, String, bool)> = Vec::new();
    for f in &s.bd_files {
        for (code, name) in &f.subtitles {
            if !langs.iter().any(|(c, _, _)| c == code) {
                let on = s.bd_langs.iter().find(|(c, _, _)| c == code).map(|(_, _, on)| *on).unwrap_or(true);
                langs.push((code.clone(), name.clone(), on));
            }
        }
    }
    s.bd_langs = langs;
}

fn bd_options(ui: &AppWindow, s: &AppState) -> bc_video::author::AuthorOptions {
    let title = ui.get_bd_title().trim().to_string();
    let title = if title.is_empty() {
        s.bd_files
            .first()
            .map(|f| {
                bc_video::author::series_title(
                    &f.title.clone().unwrap_or_else(|| f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
                )
            })
            .unwrap_or_default()
    } else {
        title
    };
    bc_video::author::AuthorOptions {
        subtitle_languages: Some(s.bd_langs.iter().filter(|(_, _, on)| *on).map(|(c, _, _)| c.clone()).collect()),
        menu: ui.get_bd_menu(),
        title,
        ffmpeg: None,
        capacity: Some(bd_capacity(ui)),
    }
}

fn update_copy_view(ui: &AppWindow, s: &AppState) {
    let drive = s.drives.get(s.selected).map(|d| d.label.clone()).unwrap_or_else(|| "—".into());
    let media = s.disc_profile.map(|p| p.name()).unwrap_or(if s.has_disc == Some(true) { "unknown" } else { "no disc" });
    let mut rows = vec![("Drive".to_string(), drive), ("Disc".to_string(), media.to_string())];
    match (&s.rip_disc, &s.read_source) {
        (Some(cd), _) => rows.push(("Contents".to_string(), format!("{} tracks", cd.tracks.len()))),
        (None, Some(Ok(bytes))) => rows.push(("To copy".to_string(), human_bytes(*bytes))),
        (None, Some(Err(e))) if s.has_disc == Some(true) => rows.push(("Note".to_string(), e.clone())),
        _ => {}
    }
    ui.set_copy_source_rows(info_rows(&rows));
    let mut targets: Vec<SharedString> = vec!["Same drive (swap discs)".into()];
    for (i, d) in s.drives.iter().enumerate() {
        if i != s.selected {
            targets.push(format!("Drive {}", d.label).into());
        }
    }
    ui.set_copy_targets(ModelRc::new(VecModel::from(targets)));
    let readable = s.rip_disc.is_some() || matches!(s.read_source, Some(Ok(_)));
    ui.set_copy_pending(s.pending_copy.is_some());
    ui.set_can_copy(!s.busy && readable);
    let blank_target = s.disc_profile.is_some_and(|p| p.is_recordable());
    ui.set_can_write_copy(!s.busy && s.pending_copy.is_some() && blank_target);
    let hint = if let Some(c) = &s.pending_copy {
        if blank_target {
            format!("Copy of {} is ready. Click Write Copy to burn it to the inserted disc.", c.summary)
        } else {
            format!("Copy of {} is ready. Insert a blank disc to write it.", c.summary)
        }
    } else if s.busy {
        "Please wait — a task is running.".to_string()
    } else if readable {
        "Ready to copy.".to_string()
    } else if s.has_disc == Some(true) {
        "This disc cannot be copied (see the note on the left).".to_string()
    } else {
        "Insert the disc you want to copy.".to_string()
    };
    ui.set_copy_hint(hint.into());
}

/// The target drive chosen on the Copy page; `None` means "swap discs in the same drive".
fn copy_target(ui: &AppWindow, s: &AppState) -> Option<DevicePath> {
    let i = ui.get_copy_target_index();
    if i <= 0 {
        return None;
    }
    s.drives.iter().enumerate().filter(|(k, _)| *k != s.selected).map(|(_, d)| d.clone()).nth(i as usize - 1)
}

fn copy_write_settings(ui: &AppWindow) -> bc_burn::copy::CopyWriteSettings {
    bc_burn::copy::CopyWriteSettings { write_kbs: None, verify: ui.get_copy_verify(), simulate: ui.get_copy_simulate() }
}

fn update_rip_view(ui: &AppWindow, s: &AppState) {
    ui.set_rip_folder(s.rip_folder.display().to_string().into());
    let Some(disc) = &s.rip_disc else {
        ui.set_rip_rows(table(Vec::new()));
        ui.set_rip_has_disc(false);
        ui.set_rip_empty(
            if s.has_disc == Some(true) { "The inserted disc is not an audio CD." } else { "Insert an audio CD." }.into(),
        );
        ui.set_can_rip(false);
        ui.set_rip_hint("".into());
        return;
    };
    let rows = disc.audio_tracks().enumerate().map(|(i, t)| {
        let (title, artist) = s.rip_info.tracks.get(i).cloned().unwrap_or_default();
        vec![
            t.number.to_string(),
            if title.is_empty() { format!("Track {:02}", t.number) } else { title },
            artist,
            mmss(t.sectors as u64),
            s.rip_results.iter().find(|(n, _)| *n == t.number).map(|(_, r)| r.clone()).unwrap_or_default(),
        ]
    });
    ui.set_rip_rows(table(rows));
    ui.set_rip_has_disc(true);
    let offset_ok = ui.get_rip_offset().trim().is_empty() || ui.get_rip_offset().trim().parse::<i32>().is_ok();
    let n = disc.audio_tracks().count();
    let total: u64 = disc.audio_tracks().map(|t| t.sectors as u64).sum();
    ui.set_can_rip(!s.busy && offset_ok);
    ui.set_rip_hint(
        if s.busy {
            "Please wait — a task is running.".to_string()
        } else if !offset_ok {
            "The read offset must be a whole number of samples, such as 6 or -472.".to_string()
        } else {
            format!("{n} tracks, {}. Ready to rip.", mmss(total))
        }
        .into(),
    );
}

fn default_music_folder() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let music = home.join("Music");
    if music.is_dir() { music } else { home }
}

fn audio_gap(ui: &AppWindow) -> u32 {
    if ui.get_audio_gap_index() == 1 { 0 } else { 150 }
}

/// Total CD sectors for the track list, with gaps (the first track always has 2 s).
fn audio_sectors(s: &AppState, gap: u32) -> u64 {
    s.audio.iter().enumerate().map(|(i, t)| t.sectors + if i == 0 { 0 } else { gap as u64 }).sum()
}

fn update_audio_view(ui: &AppWindow, s: &AppState) {
    let rows = s.audio.iter().enumerate().map(|(i, t)| {
        vec![
            (i + 1).to_string(),
            t.title.clone(),
            t.artist.clone(),
            mmss(t.sectors),
            t.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        ]
    });
    ui.set_audio_rows(table(rows));
    let total = audio_sectors(s, audio_gap(ui));
    let cap = CD_SECTORS[ui.get_audio_cd_index().clamp(0, 1) as usize];
    let over = total > cap;
    ui.set_audio_total_text(format!("{}  of  {}", mmss(total), mmss(cap)).into());
    ui.set_audio_fill(total as f32 / cap as f32);
    ui.set_audio_over(over);
    let cd = matches!(s.disc_profile, Some(Profile::CD_R) | Some(Profile::CD_RW));
    let free = s.disc_free.map(|b| b / 2048);
    let fits = free.is_some_and(|f| total <= f);
    let ok = !s.busy && !s.audio.is_empty() && cd && fits && !over;
    ui.set_can_burn_audio(ok);
    let hint = if s.busy {
        "Please wait — a task is running.".to_string()
    } else if s.audio.is_empty() {
        "Add audio files to start.".to_string()
    } else if over {
        "The tracks are longer than the CD. Remove some.".to_string()
    } else if !cd {
        "Insert a blank CD-R or CD-RW.".to_string()
    } else if !fits {
        match free {
            Some(f) => format!("The tracks do not fit on the inserted CD ({} free).", mmss(f)),
            None => "The inserted CD is not blank. Erase a CD-RW on the Erase Disc page first.".to_string(),
        }
    } else {
        format!("Ready to burn {} tracks.", s.audio.len())
    };
    ui.set_audio_hint(hint.into());
    if ui.get_audio_selected() >= s.audio.len() as i32 {
        ui.set_audio_selected(-1);
    }
}

fn add_audio(weak: Weak<AppWindow>, state: Shared, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    if let Some(ui) = weak.upgrade() {
        set_busy(&ui, &state, true, "Reading audio files…");
    }
    std::thread::spawn(move || {
        let mut added = Vec::new();
        let mut failed = Vec::new();
        for p in paths {
            match bc_audio::probe(&p) {
                Ok(i) => added.push(AudioEntry {
                    title: i.title.unwrap_or_else(|| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()),
                    artist: i.artist.unwrap_or_default(),
                    sectors: i.sectors,
                    path: p,
                }),
                Err(e) => failed.push(e.to_string()),
            }
        }
        let st = state.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let n = added.len();
            st.lock().unwrap().audio.extend(added);
            let msg = match failed.first() {
                Some(e) => format!("Added {n} track(s); {} could not be read: {e}", failed.len()),
                None => format!("Added {n} track(s)."),
            };
            set_busy(&ui, &st, false, &msg);
        });
    });
}

/// Refreshes the Erase Disc page from the inserted disc.
fn update_erase_view(ui: &AppWindow, s: &AppState) {
    let profile = s.disc_profile;
    ui.set_erase_is_bd_re(profile == Some(Profile::BD_RE));
    let (hint, ok) = match profile {
        _ if s.busy => ("Please wait — a task is running.".to_string(), false),
        None if s.has_disc == Some(true) => ("The disc type could not be determined.".to_string(), false),
        None => ("Insert a rewritable disc (CD-RW, DVD±RW, DVD-RAM or BD-RE).".to_string(), false),
        Some(p) if p.is_rewritable() => (format!("{} inserted. You will be asked to confirm before anything is erased.", p.name()), true),
        Some(p) if p.is_recordable() => (format!("A {} is write-once and cannot be erased.", p.name()), false),
        Some(p) => (format!("A {} cannot be erased.", p.name()), false),
    };
    ui.set_erase_hint(hint.into());
    ui.set_can_erase(ok);
}

/// Refreshes the Disc Images page from the chosen image and the inserted disc.
fn update_images_view(ui: &AppWindow, s: &AppState) {
    let (rows, hint, loaded, error, can_burn) = match &s.image {
        None => (vec![], "Choose an image file to burn.".to_string(), false, false, false),
        Some(Err(e)) => (vec![], e.clone(), false, true, false),
        Some(Ok(f)) => {
            // Disc space is counted in 2048-byte sectors; audio layouts are measured in sectors.
            let bytes = f.audio.as_ref().map(|l| l.sectors_from_zero() * 2048).unwrap_or_else(|| f.bytes());
            let rows = vec![
                ("Format".to_string(), f.format.name().to_string()),
                ("Size".to_string(), human_bytes(bytes)),
                ("Contents".to_string(), f.note.clone()),
            ];
            let fits = s.disc_free.is_some_and(|free| bytes <= free);
            let hint = if s.busy {
                "Please wait — a task is running.".to_string()
            } else if fits {
                "Ready to burn.".to_string()
            } else if let Some(free) = s.disc_free {
                format!("The image is larger than the free space on the inserted disc ({}).", human_bytes(free))
            } else {
                "Insert a blank or rewritable disc to burn.".to_string()
            };
            (rows, hint, true, false, fits && !s.busy)
        }
    };
    ui.set_image_rows(info_rows(&rows));
    ui.set_image_hint(hint.into());
    ui.set_image_loaded(loaded);
    ui.set_image_error(error);
    ui.set_can_burn_image(can_burn);

    let media = s.disc_profile.map(|p| p.name()).unwrap_or("—");
    let drive = s.drives.get(s.selected).map(|d| d.label.clone()).unwrap_or_else(|| "—".into());
    let mut source = vec![("Drive".to_string(), drive), ("Disc".to_string(), media.to_string())];
    let (hint, can_read) = match &s.read_source {
        Some(Ok(bytes)) => {
            source.push(("To read".to_string(), human_bytes(*bytes)));
            (if s.busy { "Please wait — a task is running." } else { "Ready to read." }.to_string(), !s.busy)
        }
        Some(Err(e)) => (e.clone(), false),
        None => ("Insert a data disc to save it as an image.".to_string(), false),
    };
    ui.set_source_rows(info_rows(&source));
    ui.set_read_hint(hint.into());
    ui.set_can_read_disc(can_read);
}

/// Lists the files inside an image, for the Disc Images page. Returns the rows and a note
/// for when there is nothing to list.
fn image_contents(f: &ImageFile) -> (Vec<Vec<String>>, String) {
    use bc_fs::iso_read::{self, FsKind, StreamSource};
    if f.format != image_file::ImageFormat::Iso {
        return (Vec::new(), "Contents are listed for ISO images.".into());
    }
    let listing = std::fs::File::open(&f.path).and_then(|file| {
        let mut src = StreamSource(file);
        match iso_read::detect(&mut src, 0)? {
            FsKind::Iso9660 => iso_read::read_volume(&mut src, 0).map(Some),
            _ => Ok(None),
        }
    });
    match listing {
        Ok(Some(vol)) => {
            let rows = vol
                .entries
                .iter()
                .take(5000)
                .map(|e| vec![e.path.clone(), if e.is_dir { "Folder".into() } else { human_bytes(e.size) }])
                .collect();
            (rows, "The image is empty.".into())
        }
        Ok(None) => (Vec::new(), "This image uses UDF only; listing its contents is not supported yet.".into()),
        Err(e) => (Vec::new(), format!("Could not read the image's file system: {e}")),
    }
}

/// Fills in and shows the burn dialog, for the compilation or for the chosen image file.
fn open_burn_dialog(ui: &AppWindow, state: &Shared, kind: BurnKind) {
    let mut st = state.lock().unwrap();
    let dev = st.drives.get(st.selected).map(|d| d.label.clone()).unwrap_or_default();
    let media = st.disc_profile.map(|p| p.name()).unwrap_or("disc");
    let free = st.disc_free.map(human_bytes).unwrap_or_default();
    let target = ("Target".to_string(), format!("{media} in drive {dev}  ({free} free)"));
    let mut dao = false;
    let rows = if kind == BurnKind::Bluray {
        let langs = st.bd_langs.iter().filter(|(_, _, on)| *on).count();
        vec![
            ("Episodes".to_string(), st.bd_files.len().to_string()),
            ("Size".to_string(), format!("about {}", human_bytes(bd_bytes(&st, bd_capacity(ui)).0.min(bd_capacity(ui))))),
            ("Subtitles".to_string(), format!("{langs} languages")),
            ("Menu".to_string(), if ui.get_bd_menu() { "episode menu".to_string() } else { "none".to_string() }),
            target,
        ]
    } else if kind == BurnKind::Audio {
        dao = true;
        let gap = audio_gap(ui);
        vec![
            ("Tracks".to_string(), st.audio.len().to_string()),
            ("Length".to_string(), mmss(audio_sectors(&st, gap))),
            ("Gaps".to_string(), if gap == 0 { "none (gapless)".to_string() } else { "2 seconds".to_string() }),
            target,
        ]
    } else if kind == BurnKind::Image {
        let Some(Ok(f)) = &st.image else { return };
        dao = f.audio.is_some();
        vec![
            ("Image".to_string(), f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            ("Format".to_string(), f.format.name().to_string()),
            ("Size".to_string(), human_bytes(f.bytes())),
            target,
        ]
    } else {
        let total: u64 = st.data.iter().map(|e| e.bytes).sum();
        vec![
            ("Volume".to_string(), volume_label(ui)),
            ("Contents".to_string(), format!("{} item(s), {}", st.data.len(), human_bytes(total))),
            ("File system".to_string(), file_system(ui).name().to_string()),
            target,
        ]
    };
    let (choices, default) = speed_choices(st.disc_profile, &st.write_speeds);
    st.speeds = choices.iter().map(|(_, k)| *k).collect();
    st.burn_kind = kind;
    drop(st);
    let names: Vec<SharedString> = choices.into_iter().map(|(n, _)| n.into()).collect();
    ui.set_burn_title(
        match kind {
            BurnKind::Data => "Burn Data Disc",
            BurnKind::Image => "Burn Image",
            BurnKind::Audio => "Burn Audio CD",
            BurnKind::Bluray => "Burn Blu-ray",
        }
        .into(),
    );
    ui.set_burn_dao(dao);
    ui.set_burn_simulate(false);
    ui.set_burn_rows(info_rows(&rows));
    ui.set_burn_speeds(ModelRc::new(VecModel::from(names)));
    ui.set_burn_speed_index(default as i32);
    ui.set_burn_dialog(true);
}

fn add_paths(weak: Weak<AppWindow>, state: Shared, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    if let Some(ui) = weak.upgrade() {
        ui.set_status_text("Calculating sizes…".into());
    }
    std::thread::spawn(move || {
        let entries: Vec<DataEntry> = paths
            .into_iter()
            .filter_map(|p| {
                let meta = std::fs::metadata(&p).ok()?;
                let (bytes, files) = if meta.is_dir() { dir_size(&p) } else { (meta.len(), 1) };
                Some(DataEntry {
                    name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()),
                    is_dir: meta.is_dir(),
                    path: p,
                    bytes,
                    files,
                })
            })
            .collect();
        let st = state.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let added = {
                let mut s = st.lock().unwrap();
                let before = s.data.len();
                for e in entries {
                    if !s.data.iter().any(|x| x.path == e.path) {
                        s.data.push(e);
                    }
                }
                s.data.len() - before
            };
            update_data_view(&ui, &st);
            ui.set_status_text(format!("Added {added} item(s) to the compilation.").into());
        });
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    let product_code = install::product_code();
    ui.set_can_uninstall(product_code.is_some());
    let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.display().to_string())).unwrap_or_default();
    ui.set_install_info(
        if product_code.is_some() { format!("with the Windows installer, in {exe}") } else { format!("portable copy, in {exe}") }.into(),
    );
    ui.on_open_project_page(|| install::open_url(env!("CARGO_PKG_REPOSITORY")));
    {
        let w = ui.as_weak();
        ui.on_uninstall_app(move || {
            let Some(code) = product_code.as_deref() else { return };
            match install::start_uninstall(code) {
                // Close so the uninstaller can remove the program files.
                Ok(()) => {
                    let _ = slint::quit_event_loop();
                }
                Err(e) => {
                    if let Some(ui) = w.upgrade() {
                        ui.set_about_visible(false);
                        ui.set_status_text(format!("Could not start the uninstaller: {e}").into());
                    }
                }
            }
        });
    }
    let saved = settings::Settings::load();
    let state: Shared = Arc::new(Mutex::new(AppState {
        rip_folder: saved.rip_folder.clone().filter(|p| p.is_dir()).unwrap_or_else(default_music_folder),
        preferred_drive: saved.drive.clone(),
        ..Default::default()
    }));
    ui.set_fs_index(saved.fs_index);
    ui.set_burn_verify(saved.verify);
    ui.set_burn_finalize(saved.finalize);
    ui.set_audio_gap_index(saved.audio_gap_index);
    ui.set_audio_cd_index(saved.audio_cd_index);
    ui.set_rip_format_index(saved.rip_format_index);
    ui.set_rip_mode_index(saved.rip_mode_index);
    ui.set_rip_offset(saved.rip_offset.clone().into());
    ui.set_rip_accuraterip(saved.rip_accuraterip);
    ui.set_copy_verify(saved.copy_verify);
    ui.set_copy_offset(saved.copy_offset.clone().into());

    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_refresh_drives(move || refresh_drives(w.clone(), s.clone()));
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_drive_changed(move |i| {
            {
                let mut st = s.lock().unwrap();
                st.selected = i.max(0) as usize;
                st.has_disc = None;
            }
            load_info(w.clone(), s.clone());
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_eject(move || eject(w.clone(), s.clone()));
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_add_files(move || {
            let files = rfd::FileDialog::new().set_title("Add files to compilation").pick_files().unwrap_or_default();
            add_paths(w.clone(), s.clone(), files);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_add_folder(move || {
            let dirs = rfd::FileDialog::new().set_title("Add folders to compilation").pick_folders().unwrap_or_default();
            add_paths(w.clone(), s.clone(), dirs);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_remove_selected(move || {
            let Some(ui) = w.upgrade() else { return };
            let i = ui.get_data_selected();
            if i >= 0 {
                let mut st = s.lock().unwrap();
                if (i as usize) < st.data.len() {
                    st.data.remove(i as usize);
                }
            }
            ui.set_data_selected(-1);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_clear_data(move || {
            let Some(ui) = w.upgrade() else { return };
            s.lock().unwrap().data.clear();
            ui.set_data_selected(-1);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_media_changed(move |_| {
            if let Some(ui) = w.upgrade() {
                update_data_view(&ui, &s);
            }
        });
    }

    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_open_burn_dialog(move || {
            if let Some(ui) = w.upgrade() {
                open_burn_dialog(&ui, &s, BurnKind::Data);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_open_image_burn_dialog(move || {
            if let Some(ui) = w.upgrade() {
                open_burn_dialog(&ui, &s, BurnKind::Image);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_start_burn(move || {
            let Some(ui) = w.upgrade() else { return };
            ui.set_burn_dialog(false);
            let Some(dev) = current_drive(&s) else { return };
            if s.lock().unwrap().burn_kind == BurnKind::Bluray {
                let (files, opts, write_kbs) = {
                    let st = s.lock().unwrap();
                    let idx = ui.get_burn_speed_index().max(0) as usize;
                    (st.bd_files.iter().map(|f| f.path.clone()).collect(), bd_options(&ui, &st), st.speeds.get(idx).copied().flatten())
                };
                let settings = BurnSettings { write_kbs, finalize: ui.get_burn_finalize(), verify: ui.get_burn_verify() };
                let cancel = jobs::begin(&ui, &s, "Burning Blu-ray", true);
                jobs::run_bluray(ui.as_weak(), s.clone(), cancel, files, opts, jobs::BlurayTarget::Burn { dev, settings });
                return;
            }
            let (source, title, write_kbs) = {
                let st = s.lock().unwrap();
                let idx = ui.get_burn_speed_index().max(0) as usize;
                let write_kbs = st.speeds.get(idx).copied().flatten();
                if st.burn_kind == BurnKind::Audio {
                    let gap = audio_gap(&ui);
                    let sources = st
                        .audio
                        .iter()
                        .enumerate()
                        .map(|(i, t)| bc_burn::dao::AudioSource {
                            path: t.path.clone(),
                            title: Some(t.title.clone()),
                            performer: Some(t.artist.clone()).filter(|a| !a.is_empty()),
                            pregap: if i == 0 { 150 } else { gap },
                        })
                        .collect();
                    (BurnSource::Audio { sources }, "Burning audio CD".to_string(), write_kbs)
                } else if st.burn_kind == BurnKind::Image {
                    let Some(Ok(f)) = &st.image else { return };
                    let name = f.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    (BurnSource::ImageFile(f.clone()), format!("Burning image \"{name}\""), write_kbs)
                } else {
                    let label = volume_label(&ui);
                    let sources = st.data.iter().map(|e| e.path.clone()).collect();
                    let fs = file_system(&ui);
                    (BurnSource::Compilation { sources, label: label.clone(), fs }, format!("Burning \"{label}\""), write_kbs)
                }
            };
            let settings = BurnSettings {
                write_kbs,
                finalize: ui.get_burn_finalize(),
                verify: ui.get_burn_verify(),
            };
            let cancel = jobs::begin(&ui, &s, &title, true);
            jobs::run_burn(ui.as_weak(), s.clone(), cancel, dev, source, settings, ui.get_burn_simulate());
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_save_image(move || {
            let Some(ui) = w.upgrade() else { return };
            let label = volume_label(&ui);
            let Some(out) = rfd::FileDialog::new()
                .set_title("Save disc image")
                .set_file_name(format!("{label}.iso"))
                .add_filter("Disc image", &["iso"])
                .save_file()
            else {
                return;
            };
            let sources = s.lock().unwrap().data.iter().map(|e| e.path.clone()).collect();
            let cancel = jobs::begin(&ui, &s, &format!("Creating image \"{label}\""), false);
            jobs::run_save_image(ui.as_weak(), s.clone(), cancel, sources, label, file_system(&ui), out);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_add(move || {
            let Some(ui) = w.upgrade() else { return };
            let mut files = rfd::FileDialog::new().set_title("Add MKV episodes").add_filter("Matroska video", &["mkv"]).pick_files().unwrap_or_default();
            if files.is_empty() {
                return;
            }
            files.sort();
            set_busy(&ui, &s, true, "Reading the episodes…");
            let (w, s) = (w.clone(), s.clone());
            std::thread::spawn(move || {
                let mut infos = Vec::new();
                let mut failed = Vec::new();
                for f in files {
                    match bc_video::author::analyze(&f) {
                        Ok(i) => infos.push(i),
                        Err(e) => failed.push(format!("{}: {e}", f.display())),
                    }
                }
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let n = infos.len();
                    {
                        let mut st = s.lock().unwrap();
                        for i in infos {
                            if !st.bd_files.iter().any(|x| x.path == i.path) {
                                st.bd_files.push(i);
                            }
                        }
                        st.bd_files.sort_by(|a, b| a.path.cmp(&b.path));
                        refresh_bd_langs(&mut st);
                    }
                    let msg = match failed.first() {
                        Some(e) => format!("Added {n} episode(s); {} could not be read: {e}", failed.len()),
                        None => format!("Added {n} episode(s)."),
                    };
                    set_busy(&ui, &s, false, &msg);
                });
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_remove(move || {
            let Some(ui) = w.upgrade() else { return };
            let i = ui.get_bd_selected();
            {
                let mut st = s.lock().unwrap();
                if i >= 0 && (i as usize) < st.bd_files.len() {
                    st.bd_files.remove(i as usize);
                    refresh_bd_langs(&mut st);
                }
            }
            ui.set_bd_selected(-1);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_clear(move || {
            let Some(ui) = w.upgrade() else { return };
            {
                let mut st = s.lock().unwrap();
                st.bd_files.clear();
                st.bd_langs.clear();
            }
            let s2 = s.clone();
            std::thread::spawn(move || jobs::discard_authored(&s2));
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_lang_toggled(move |i| {
            let Some(ui) = w.upgrade() else { return };
            if let Some(l) = s.lock().unwrap().bd_langs.get_mut(i as usize) {
                l.2 = !l.2;
            }
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_changed(move || {
            if let Some(ui) = w.upgrade() {
                update_data_view(&ui, &s);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_save_folder(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(dir) = rfd::FileDialog::new().set_title("Save the Blu-ray folder in").pick_folder() else { return };
            let (files, opts) = {
                let st = s.lock().unwrap();
                (st.bd_files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(), bd_options(&ui, &st))
            };
            let out = dir.join(jobs::name_from_title(&opts.title, "Blu-ray"));
            let cancel = jobs::begin(&ui, &s, "Making Blu-ray folder", false);
            jobs::run_bluray(ui.as_weak(), s.clone(), cancel, files, opts, jobs::BlurayTarget::Folder(out));
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_bd_save_usb(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(dir) = rfd::FileDialog::new().set_title("Choose the USB stick (or a folder on it)").pick_folder() else { return };
            if jobs::is_fat(&dir) {
                ui.set_status_text(
                    "That drive is FAT32, which cannot hold a file over 4 GB. Format the stick as exFAT (most Blu-ray players read it) and try again."
                        .into(),
                );
                return;
            }
            let (files, opts) = {
                let st = s.lock().unwrap();
                (st.bd_files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(), bd_options(&ui, &st))
            };
            let cancel = jobs::begin(&ui, &s, "Making the video for USB", false);
            jobs::run_bluray(ui.as_weak(), s.clone(), cancel, files, opts, jobs::BlurayTarget::Usb(dir));
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_open_bd_burn_dialog(move || {
            if let Some(ui) = w.upgrade() {
                open_burn_dialog(&ui, &s, BurnKind::Bluray);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_copy_changed(move || {
            if let Some(ui) = w.upgrade() {
                update_data_view(&ui, &s);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_start_copy(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(source) = current_drive(&s) else { return };
            let offset_text = ui.get_copy_offset().trim().to_string();
            let Ok(read_offset) = (if offset_text.is_empty() { Ok(0) } else { offset_text.parse::<i32>() }) else {
                ui.set_status_text(format!("\"{offset_text}\" is not a read offset. Enter a whole number of samples.").into());
                return;
            };
            let target = copy_target(&ui, &s.lock().unwrap());
            let rip = bc_burn::rip::RipSettings { read_offset, ..Default::default() };
            let title = match &target {
                Some(t) => format!("Copying {} to {}", source.label, t.label),
                None => format!("Reading {} for copying", source.label),
            };
            let cancel = jobs::begin(&ui, &s, &title, true);
            jobs::run_copy(ui.as_weak(), s.clone(), cancel, source, target, rip, copy_write_settings(&ui));
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_write_copy(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(target) = current_drive(&s) else { return };
            let Some(copy) = s.lock().unwrap().pending_copy.clone() else { return };
            let cancel = jobs::begin(&ui, &s, "Writing copy", true);
            jobs::run_write_copy(ui.as_weak(), s.clone(), cancel, target, copy, copy_write_settings(&ui));
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_discard_copy(move || {
            let Some(ui) = w.upgrade() else { return };
            s.lock().unwrap().pending_copy = None;
            update_data_view(&ui, &s);
            ui.set_status_text("The read copy was discarded and its temporary files deleted.".into());
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_rip_choose_folder(move || {
            let Some(ui) = w.upgrade() else { return };
            if let Some(dir) = rfd::FileDialog::new().set_title("Save ripped albums in").pick_folder() {
                s.lock().unwrap().rip_folder = dir;
                update_data_view(&ui, &s);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_rip_lookup(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(disc) = s.lock().unwrap().rip_disc.clone() else { return };
            set_busy(&ui, &s, true, "Asking MusicBrainz for the album names…");
            let (w, s) = (w.clone(), s.clone());
            std::thread::spawn(move || {
                let found = bc_meta::musicbrainz::lookup(&disc.toc());
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let msg = match found {
                        Ok(albums) if !albums.is_empty() => {
                            let a = &albums[0];
                            {
                                let mut st = s.lock().unwrap();
                                st.rip_info = bc_burn::album::AlbumInfo {
                                    album: a.title.clone(),
                                    artist: a.artist.clone(),
                                    date: a.date.clone(),
                                    tracks: a.tracks.clone(),
                                };
                            }
                            ui.set_rip_album(a.title.clone().into());
                            ui.set_rip_artist(a.artist.clone().into());
                            if albums.len() > 1 {
                                format!("MusicBrainz: {} / {} (best of {} releases)", a.artist, a.title, albums.len())
                            } else {
                                format!("MusicBrainz: {} / {}", a.artist, a.title)
                            }
                        }
                        Ok(_) => "MusicBrainz does not know this disc. Type the names in.".to_string(),
                        Err(e) => format!("MusicBrainz lookup failed: {e}"),
                    };
                    set_busy(&ui, &s, false, &msg);
                });
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_start_rip(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(dev) = current_drive(&s) else { return };
            let offset_text = ui.get_rip_offset().trim().to_string();
            let Ok(read_offset) = (if offset_text.is_empty() { Ok(0) } else { offset_text.parse::<i32>() }) else {
                ui.set_status_text(format!("\"{offset_text}\" is not a read offset. Enter a whole number of samples, such as 6 or -472.").into());
                return;
            };
            let (disc, job) = {
                let mut st = s.lock().unwrap();
                let Some(disc) = st.rip_disc.clone() else { return };
                st.rip_results.clear();
                let mut info = st.rip_info.clone();
                info.album = ui.get_rip_album().trim().to_string();
                info.artist = ui.get_rip_artist().trim().to_string();
                let job = bc_burn::album::AlbumRip {
                    rip: bc_burn::rip::RipSettings {
                        secure: ui.get_rip_mode_index() == 0,
                        use_c2: true,
                        read_offset,
                        ..Default::default()
                    },
                    format: if ui.get_rip_format_index() == 1 { bc_audio::encode::Format::Wav } else { bc_audio::encode::Format::Flac },
                    output_root: st.rip_folder.clone(),
                    only: Vec::new(),
                    info,
                    accuraterip: None,
                    drive_name: st.drive_name.clone(),
                };
                (disc, job)
            };
            let cancel = jobs::begin(&ui, &s, "Ripping audio CD", false);
            jobs::run_rip(ui.as_weak(), s.clone(), cancel, dev, disc, job, ui.get_rip_accuraterip());
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_add_audio(move || {
            let files = rfd::FileDialog::new()
                .set_title("Add audio tracks")
                .add_filter("Audio files", bc_audio::EXTENSIONS)
                .pick_files()
                .unwrap_or_default();
            add_audio(w.clone(), s.clone(), files);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_move_audio(move |delta| {
            let Some(ui) = w.upgrade() else { return };
            let i = ui.get_audio_selected();
            let j = i + delta;
            {
                let mut st = s.lock().unwrap();
                if i < 0 || j < 0 || j as usize >= st.audio.len() {
                    return;
                }
                st.audio.swap(i as usize, j as usize);
            }
            ui.set_audio_selected(j);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_remove_audio(move || {
            let Some(ui) = w.upgrade() else { return };
            let i = ui.get_audio_selected();
            {
                let mut st = s.lock().unwrap();
                if i >= 0 && (i as usize) < st.audio.len() {
                    st.audio.remove(i as usize);
                }
            }
            ui.set_audio_selected(-1);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_clear_audio(move || {
            let Some(ui) = w.upgrade() else { return };
            s.lock().unwrap().audio.clear();
            ui.set_audio_selected(-1);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_audio_changed(move || {
            if let Some(ui) = w.upgrade() {
                update_data_view(&ui, &s);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_open_audio_burn_dialog(move || {
            if let Some(ui) = w.upgrade() {
                open_burn_dialog(&ui, &s, BurnKind::Audio);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_request_erase(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(dev) = current_drive(&s) else { return };
            let mode = if ui.get_erase_mode_index() == 1 {
                bc_burn::erase::EraseMode::Full
            } else {
                bc_burn::erase::EraseMode::Quick
            };
            let spare = ui.get_erase_spare();
            set_busy(&ui, &s, true, "Checking the disc…");
            let (w, s) = (w.clone(), s.clone());
            std::thread::spawn(move || {
                let plan = bc_drive::Drive::open(&dev.path)
                    .map_err(|e| e.to_string())
                    .and_then(|mut d| bc_burn::erase::plan(&mut d, mode, spare).map_err(|e| e.to_string()));
                let _ = w.upgrade_in_event_loop(move |ui| match plan {
                    Ok(p) => {
                        set_busy(&ui, &s, false, "Ready");
                        ui.set_erase_plan(p.description.clone().into());
                        ui.set_erase_estimate(p.estimate.into());
                        s.lock().unwrap().erase_plan = Some(p);
                        ui.set_erase_confirm(true);
                    }
                    Err(e) => set_busy(&ui, &s, false, &format!("Cannot erase: {e}")),
                });
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_start_erase(move || {
            let Some(ui) = w.upgrade() else { return };
            ui.set_erase_confirm(false);
            let Some(dev) = current_drive(&s) else { return };
            let Some(plan) = s.lock().unwrap().erase_plan.take() else { return };
            let cancel = jobs::begin(&ui, &s, &format!("Erasing {}", plan.profile.name()), false);
            ui.set_job_is_erase(true);
            jobs::run_erase(ui.as_weak(), s.clone(), cancel, dev, plan);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_choose_image(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(path) = rfd::FileDialog::new()
                .set_title("Choose a disc image to burn")
                .add_filter("Disc images", image_file::EXTENSIONS)
                .add_filter("All files", &["*"])
                .pick_file()
            else {
                return;
            };
            ui.set_image_path(path.display().to_string().into());
            let opened = image_file::open(&path).map_err(|e| e.to_string());
            let (rows, note) = match &opened {
                Ok(f) => image_contents(f),
                Err(_) => (Vec::new(), String::new()),
            };
            ui.set_image_files(table(rows));
            ui.set_image_files_note(note.into());
            s.lock().unwrap().image = Some(opened);
            update_data_view(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_checksum_image(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(Ok(file)) = s.lock().unwrap().image.clone() else { return };
            let cancel = jobs::begin(&ui, &s, "Image checksum", false);
            jobs::run_checksum_image(ui.as_weak(), s.clone(), cancel, file);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_read_disc(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(dev) = current_drive(&s) else { return };
            let Some(out) = rfd::FileDialog::new()
                .set_title("Save disc as image")
                .set_file_name("disc.iso")
                .add_filter("ISO image", &["iso"])
                .save_file()
            else {
                return;
            };
            let cancel = jobs::begin(&ui, &s, &format!("Creating image from drive {}", dev.label), false);
            jobs::run_read_disc(ui.as_weak(), s.clone(), cancel, dev, Some(out));
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_checksum_disc(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some(dev) = current_drive(&s) else { return };
            let cancel = jobs::begin(&ui, &s, &format!("Disc checksum, drive {}", dev.label), false);
            jobs::run_read_disc(ui.as_weak(), s.clone(), cancel, dev, None);
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_cancel_job(move || {
            s.lock().unwrap().job_cancel.store(true, Ordering::Relaxed);
            if let Some(ui) = w.upgrade() {
                ui.set_job_phase("Cancelling…".into());
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_copy_log(move || {
            let text = s.lock().unwrap().job_log.join("\n");
            let feedback = match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                Ok(()) => "Log copied to clipboard",
                Err(_) => "Could not access the clipboard",
            };
            if let Some(ui) = w.upgrade() {
                ui.set_job_copy_feedback(feedback.into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_close_job(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_job_visible(false);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_retry_job(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_job_visible(false);
                open_burn_dialog(&ui, &s, BurnKind::Bluray);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), state.clone());
        ui.on_eject_after_job(move || {
            if let Some(ui) = w.upgrade() {
                ui.set_job_visible(false);
            }
            eject(w.clone(), s.clone());
        });
    }

    // Poll for disc insertion/removal so the UI stays current without a manual refresh.
    // Not on macOS: every drive access there takes exclusive access, which unmounts the disc.
    let poll = slint::Timer::default();
    if !cfg!(target_os = "macos") {
        let (w, s) = (ui.as_weak(), state.clone());
        poll.start(slint::TimerMode::Repeated, Duration::from_secs(3), move || {
            let (dev, known, busy) = {
                let st = s.lock().unwrap();
                (st.drives.get(st.selected).cloned(), st.has_disc, st.busy)
            };
            let Some(dev) = dev.filter(|_| !busy) else { return };
            let (w, s) = (w.clone(), s.clone());
            std::thread::spawn(move || {
                let now = report::has_disc(&dev.path);
                if now.is_some() && now != known {
                    let _ = w.upgrade_in_event_loop(move |ui| {
                        if !s.lock().unwrap().busy {
                            load_info(ui.as_weak(), s);
                        }
                    });
                }
            });
        });
    }

    update_data_view(&ui, &state);
    refresh_drives(ui.as_weak(), state.clone());
    std::thread::spawn(jobs::remove_stale_bluray_staging);

    // Files and folders passed on the command line ("Open with", dropping onto the exe)
    // start the compilation.
    let startup: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).filter(|p| p.exists()).collect();
    add_paths(ui.as_weak(), state.clone(), startup);
    let result = ui.run();
    jobs::discard_authored(&state);

    let st = state.lock().unwrap();
    let saved = settings::Settings {
        drive: st.drives.get(st.selected).map(|d| d.label.clone()),
        fs_index: ui.get_fs_index(),
        verify: ui.get_burn_verify(),
        finalize: ui.get_burn_finalize(),
        audio_gap_index: ui.get_audio_gap_index(),
        audio_cd_index: ui.get_audio_cd_index(),
        rip_folder: Some(st.rip_folder.clone()),
        rip_format_index: ui.get_rip_format_index(),
        rip_mode_index: ui.get_rip_mode_index(),
        rip_offset: ui.get_rip_offset().to_string(),
        rip_accuraterip: ui.get_rip_accuraterip(),
        copy_verify: ui.get_copy_verify(),
        copy_offset: ui.get_copy_offset().to_string(),
    };
    if let Err(e) = saved.save() {
        eprintln!("Could not save settings: {e}");
    }
    result
}
