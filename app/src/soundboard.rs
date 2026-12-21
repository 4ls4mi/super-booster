//! Soundboard state: the tiles (sounds added one by one or imported from
//! folders), their images and key bindings, the desktop widget's layout, and
//! which devices the mix uses. Audio runs in `audio_core::soundboard`; this
//! module decides when to start, stop or restart it and keeps
//! `booster_soundboard.json`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use audio_core::soundboard::{self as engine, Clip};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use serde::{Deserialize, Serialize};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::devices::{Device, DeviceLists};

/// Name parts that identify the virtual microphone. Ours first, then VB-CABLE.
const VIRTUAL_MIC_PLAYBACK: [&str; 2] = ["Super Booster Virtual Mic", "CABLE Input"];
const VIRTUAL_MIC_RECORDING: [&str; 2] = ["Super Booster Virtual Mic", "CABLE Output"];

pub const AUDIO_EXTENSIONS: [&str; 6] = ["wav", "mp3", "ogg", "flac", "m4a", "aac"];
pub const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "gif", "bmp"];
/// Decoded sounds kept in memory before the least recently played are let go
/// (sounds with a key always stay ready).
const CLIP_BUDGET_BYTES: usize = 256 * 1024 * 1024;
/// How often imported folders are checked for added or deleted files.
const RESCAN_EVERY: Duration = Duration::from_secs(4);
/// Tile pictures are shrunk to this many pixels on their longest side.
const THUMB_PIXELS: u32 = 256;

pub const PAGE_ALL: &str = "";
pub const PAGE_ADDED: &str = "added";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sound {
    pub id: u64,
    pub name: String,
    pub path: String,
    /// Shortcut as shown, for example "Ctrl+Alt+1" or "F13". Empty: none.
    pub key: String,
    /// 0..2, where 1 is the file's own level.
    pub volume: f32,
    /// Repeat until stopped, crossfading the end into the start.
    pub looping: bool,
    /// Picture chosen for the tile. Empty: an image next to the sound with
    /// the same name, if any.
    pub image: String,
    /// Imported folder the sound came from. Empty: added on its own.
    pub folder: String,
    /// Where a sound added on its own was copied from (the tile plays the
    /// app's own copy, so the original can be moved or deleted).
    pub source: String,
    /// Image found next to the sound file (same name, image extension).
    #[serde(skip)]
    pub auto_image: String,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            path: String::new(),
            key: String::new(),
            volume: 1.0,
            looping: false,
            image: String::new(),
            folder: String::new(),
            source: String::new(),
            auto_image: String::new(),
        }
    }
}

impl Sound {
    pub fn tile_image(&self) -> &str {
        if self.image.is_empty() {
            &self.auto_image
        } else {
            &self.image
        }
    }
}

/// The always-on-top desktop widget.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WidgetSettings {
    pub visible: bool,
    /// Top-left corner in physical pixels, once the user has placed it.
    pub placed: bool,
    pub x: i32,
    pub y: i32,
    pub columns: u32,
    /// Tile edge in logical pixels.
    pub tile: u32,
    /// Keep it above every other window.
    pub pinned: bool,
    /// Shrink to a small button while the mouse is elsewhere.
    pub auto_hide: bool,
    /// Page shown: "" all, "added", or an imported folder.
    pub page: String,
    /// Where the shrunk button sits (physical pixels) and which corner of the
    /// open widget it marks (right, bottom), so it comes back to that exact spot.
    pub button: Option<(i32, i32, bool, bool)>,
}

impl Default for WidgetSettings {
    fn default() -> Self {
        Self { visible: false, placed: false, x: 0, y: 0, columns: 4, tile: 64, pinned: true, auto_hide: true, page: String::new(), button: None }
    }
}

pub const WIDGET_COLUMNS: (u32, u32) = (1, 10);
pub const WIDGET_TILE: (u32, u32) = (48, 140);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundboardSettings {
    pub enabled: bool,
    /// Microphone mixed in. Empty: the Windows communications microphone.
    pub mic_device: String,
    /// Playback device that feeds the virtual microphone. Empty: detect it.
    pub output_device: String,
    pub mic_enabled: bool,
    pub monitor: bool,
    pub mic_gain: f32,
    pub sounds_gain: f32,
    pub sounds: Vec<Sound>,
    /// Folders whose sounds become tiles, kept in step with the files.
    pub folders: Vec<String>,
    /// Files in imported folders whose tile the user removed.
    pub skipped: Vec<String>,
    /// Page shown in the app: "" all, "added", or an imported folder.
    pub page: String,
    pub widget: WidgetSettings,
}

impl Default for SoundboardSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mic_device: String::new(),
            output_device: String::new(),
            mic_enabled: true,
            monitor: true,
            mic_gain: 1.0,
            sounds_gain: 0.8,
            sounds: Vec::new(),
            folders: Vec::new(),
            skipped: Vec::new(),
            page: String::new(),
            widget: WidgetSettings::default(),
        }
    }
}

/// What the engine was started with, to know when a restart is needed.
#[derive(Clone, PartialEq)]
struct Config {
    mic: Option<String>,
    output: String,
    monitor: Option<String>,
}

enum ClipSlot {
    Loading,
    Ready(Arc<Clip>),
    Failed(String),
}

// ----- Background work ----------------------------------------------------------

/// A few threads that take jobs from a queue; urgent jobs go first.
struct Workers<J: Send + 'static> {
    queue: Arc<(Mutex<VecDeque<J>>, Condvar)>,
}

impl<J: Send + 'static> Workers<J> {
    fn new<R: Send + 'static>(threads: usize, results: Sender<R>, work: fn(J) -> R) -> Self {
        let queue: Arc<(Mutex<VecDeque<J>>, Condvar)> = Arc::default();
        for _ in 0..threads {
            let (queue, results) = (queue.clone(), results.clone());
            std::thread::spawn(move || loop {
                let job = {
                    let (lock, ready) = &*queue;
                    let mut jobs = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(job) = jobs.pop_front() {
                            break job;
                        }
                        jobs = ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
                    }
                };
                if results.send(work(job)).is_err() {
                    return;
                }
            });
        }
        Self { queue }
    }

    fn push(&self, job: J, urgent: bool) {
        let (lock, ready) = &*self.queue;
        let mut jobs = lock.lock().unwrap_or_else(|e| e.into_inner());
        if urgent {
            jobs.push_front(job);
        } else {
            jobs.push_back(job);
        }
        ready.notify_one();
    }
}

type Decoded = (u64, String, Result<Arc<Clip>, String>);
type Thumb = (String, Option<SharedPixelBuffer<Rgba8Pixel>>);
/// One folder's audio files with the image found next to each.
type Listing = (String, Option<Vec<(String, String)>>);

fn decode_job((id, path): (u64, String)) -> Decoded {
    let result = engine::decode_file(Path::new(&path));
    (id, path, result)
}

fn thumb_job(path: String) -> Thumb {
    let pixels = image::open(&path).ok().map(|img| {
        let small = img.thumbnail(THUMB_PIXELS, THUMB_PIXELS).to_rgba8();
        let (w, h) = small.dimensions();
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(small.as_raw(), w, h)
    });
    (path, pixels)
}

fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

pub fn is_audio_file(path: &Path) -> bool {
    has_extension(path, &AUDIO_EXTENSIONS)
}

/// An image next to `audio` with the same name ("horn.mp3" → "horn.png").
pub fn sibling_image(audio: &Path) -> String {
    IMAGE_EXTENSIONS
        .iter()
        .map(|ext| audio.with_extension(ext))
        .find(|p| p.is_file())
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// Audio files in `dir` and its subfolders, sorted by name, each with its image.
pub fn scan_folder(dir: &Path) -> Option<Vec<(String, String)>> {
    if !dir.is_dir() {
        return None;
    }
    let mut found = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), 0)];
    while let Some((folder, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() && depth < 4 {
                pending.push((path, depth + 1));
            } else if kind.is_file() && is_audio_file(&path) {
                found.push(path);
            }
        }
    }
    found.sort_by_key(|p| p.display().to_string().to_lowercase());
    Some(found.into_iter().map(|p| (p.display().to_string(), sibling_image(&p))).collect())
}

fn scan_job(folders: Vec<String>) -> Vec<Listing> {
    folders.into_iter().map(|f| { let list = scan_folder(Path::new(&f)); (f, list) }).collect()
}

fn same_path(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn name_of(path: &Path) -> String {
    path.file_stem().and_then(|s| s.to_str()).unwrap_or("Sound").to_owned()
}

pub fn folder_label(folder: &str) -> String {
    Path::new(folder)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| folder.to_owned())
}

// ----- The app's own copies ------------------------------------------------------

/// Whether `path` is inside `dir` (ignoring case, as Windows does).
fn is_inside(path: &str, dir: &Path) -> bool {
    let dir = format!("{}\\", dir.display().to_string().trim_end_matches('\\')).to_lowercase();
    path.to_lowercase().starts_with(&dir)
}

fn same_content(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
    ma.len() == mb.len() && std::fs::read(a).ok() == std::fs::read(b).ok()
}

/// Copies `file` into `dir` and returns the copy. A file with the same name
/// and content is reused; a different one with the same name gets " (2)" etc.
fn copy_into(file: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("sound");
    let ext = file.extension().and_then(|s| s.to_str()).unwrap_or("");
    for n in 1..1000 {
        let name = if n == 1 { stem.to_owned() } else { format!("{stem} ({n})") };
        let target = dir.join(if ext.is_empty() { name } else { format!("{name}.{ext}") });
        if target.exists() {
            if same_content(file, &target) {
                return Ok(target);
            }
            continue;
        }
        std::fs::copy(file, &target)?;
        return Ok(target);
    }
    Err(std::io::Error::other("too many files with this name"))
}

// ----- Soundboard ---------------------------------------------------------------

pub struct Soundboard {
    pub s: SoundboardSettings,
    path: PathBuf,
    /// The app's own copies of sounds added one by one ("Sounds" next to the app).
    pub library: PathBuf,
    clips: HashMap<u64, ClipSlot>,
    last_played: HashMap<u64, Instant>,
    decoder: Workers<(u64, String)>,
    decode_rx: Receiver<Decoded>,
    /// A sound clicked before it was decoded: play it once it is ready.
    pending_play: Option<(u64, Instant)>,
    images: HashMap<String, Option<Image>>,
    thumbs: Workers<String>,
    thumb_rx: Receiver<Thumb>,
    scan_tx: Sender<Vec<Listing>>,
    scan_rx: Receiver<Vec<Listing>>,
    scanning: bool,
    next_scan: Instant,
    active: Option<Config>,
    retry_at: Option<Instant>,
    pub status: String,
    /// The sound waiting for its new key, if any.
    pub capturing: Option<u64>,
    /// Sounds whose key Windows refused (another app uses it).
    pub key_conflicts: Vec<u64>,
    pub playing: Vec<u64>,
    pub dirty: bool,
    /// Whether the Super Booster mic effect is set up in Windows.
    pub effect_installed: bool,
    save_due: Option<Instant>,
}

impl Soundboard {
    pub fn new(app_dir: &Path) -> Self {
        let path = app_dir.join("booster_soundboard.json");
        let mut s: SoundboardSettings = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        for sound in &mut s.sounds {
            sound.auto_image = sibling_image(Path::new(&sound.path));
        }
        let (decode_tx, decode_rx) = channel();
        let (thumb_tx, thumb_rx) = channel();
        let (scan_tx, scan_rx) = channel();
        let mut board = Self {
            s,
            path,
            library: app_dir.join("Sounds"),
            clips: HashMap::new(),
            last_played: HashMap::new(),
            decoder: Workers::new(2, decode_tx, decode_job),
            decode_rx,
            pending_play: None,
            images: HashMap::new(),
            thumbs: Workers::new(1, thumb_tx, thumb_job),
            thumb_rx,
            scan_tx,
            scan_rx,
            scanning: false,
            next_scan: Instant::now(),
            active: None,
            retry_at: None,
            status: "Soundboard off".into(),
            capturing: None,
            key_conflicts: Vec::new(),
            playing: Vec::new(),
            dirty: true,
            effect_installed: false,
            save_due: None,
        };
        board.adopt_added_sounds();
        engine::set_mic_gain(board.s.mic_gain);
        engine::set_clip_gain(board.s.sounds_gain);
        engine::set_mic_enabled(board.s.mic_enabled);
        engine::set_monitor(board.s.monitor);
        // Sounds with a key must play the instant the key is pressed.
        let keyed: Vec<(u64, String)> =
            board.s.sounds.iter().filter(|s| !s.key.is_empty()).map(|s| (s.id, s.path.clone())).collect();
        for (id, path) in keyed {
            board.decode(id, path, false);
        }
        board
    }

    fn changed(&mut self) {
        self.dirty = true;
        self.save_due = Some(Instant::now() + Duration::from_millis(400));
    }

    pub fn save_now(&mut self) {
        self.save_due = None;
        let Ok(text) = serde_json::to_string_pretty(&self.s) else { return };
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    fn decode(&mut self, id: u64, path: String, urgent: bool) {
        if matches!(self.clips.get(&id), Some(ClipSlot::Loading | ClipSlot::Ready(_))) {
            return;
        }
        self.clips.insert(id, ClipSlot::Loading);
        self.decoder.push((id, path), urgent);
    }

    /// Lets go of the least recently played sounds once decoded audio passes
    /// the memory budget. Sounds with a key and sounds playing stay.
    fn trim_clips(&mut self) {
        let size = |slot: &ClipSlot| match slot {
            ClipSlot::Ready(clip) => clip.samples.len() * 4,
            _ => 0,
        };
        let mut total: usize = self.clips.values().map(size).sum();
        if total <= CLIP_BUDGET_BYTES {
            return;
        }
        let keep: HashSet<u64> = self
            .s
            .sounds
            .iter()
            .filter(|s| !s.key.is_empty())
            .map(|s| s.id)
            .chain(self.playing.iter().copied())
            .collect();
        let mut candidates: Vec<(Instant, u64)> = self
            .clips
            .iter()
            .filter(|(id, slot)| matches!(slot, ClipSlot::Ready(_)) && !keep.contains(id))
            .map(|(id, _)| (self.last_played.get(id).copied().unwrap_or(Instant::now()), *id))
            .collect();
        candidates.sort();
        for (_, id) in candidates {
            if total <= CLIP_BUDGET_BYTES * 3 / 4 {
                break;
            }
            if let Some(slot) = self.clips.remove(&id) {
                total -= size(&slot);
            }
        }
    }

    /// Why a sound cannot play, or "" when it can.
    pub fn problem(&self, id: u64) -> String {
        match self.clips.get(&id) {
            Some(ClipSlot::Failed(e)) => e.clone(),
            Some(ClipSlot::Ready(clip)) if clip.truncated => "Only the first two minutes play".into(),
            _ => String::new(),
        }
    }

    pub fn is_loading(&self, id: u64) -> bool {
        matches!(self.clips.get(&id), Some(ClipSlot::Loading)) && self.pending_play.is_some_and(|(p, _)| p == id)
    }

    /// The tile picture for an image file, loading it in the background the
    /// first time. None until it is ready (or when it cannot be read).
    pub fn image(&mut self, path: &str) -> Option<Image> {
        if path.is_empty() {
            return None;
        }
        if let Some(slot) = self.images.get(path) {
            return slot.clone();
        }
        self.images.insert(path.to_owned(), None);
        self.thumbs.push(path.to_owned(), false);
        None
    }

    fn sound_mut(&mut self, id: u64) -> Option<&mut Sound> {
        self.s.sounds.iter_mut().find(|s| s.id == id)
    }

    pub fn sound(&self, id: u64) -> Option<&Sound> {
        self.s.sounds.iter().find(|s| s.id == id)
    }

    fn next_id(&self) -> u64 {
        self.s.sounds.iter().map(|s| s.id).max().unwrap_or(0) + 1
    }

    // ----- Tiles and pages ------------------------------------------------------

    /// Pages to choose from: (id, label). "All" first, then sounds added one by
    /// one, then each imported folder.
    pub fn pages(&self) -> Vec<(String, String)> {
        let mut pages = vec![(PAGE_ALL.to_owned(), "All".to_owned())];
        if !self.s.folders.is_empty() && self.s.sounds.iter().any(|s| s.folder.is_empty()) {
            pages.push((PAGE_ADDED.to_owned(), "Added".to_owned()));
        }
        for folder in &self.s.folders {
            pages.push((folder.clone(), folder_label(folder)));
        }
        pages
    }

    fn valid_page(&self, page: &str) -> bool {
        self.pages().iter().any(|(id, _)| id == page)
    }

    /// Sounds shown on a page, in order.
    pub fn page_sounds(&self, page: &str) -> Vec<&Sound> {
        let page = if self.valid_page(page) { page } else { PAGE_ALL };
        self.s
            .sounds
            .iter()
            .filter(|s| match page {
                PAGE_ALL => true,
                PAGE_ADDED => s.folder.is_empty(),
                folder => same_path(&s.folder, folder),
            })
            .collect()
    }

    pub fn page_index(&self, page: &str) -> usize {
        self.pages().iter().position(|(id, _)| id == page).unwrap_or(0)
    }

    pub fn set_page(&mut self, page: String) {
        self.s.page = page;
        self.changed();
    }

    // ----- Adding and removing ---------------------------------------------------

    /// Adds sounds one by one; each gets its own tile right away.
    /// The tile keeps playing even if the original is moved or deleted: the
    /// sound (and a picture next to it with the same name) is copied into the
    /// app's Sounds folder. Returns the files that could not be copied; those
    /// tiles play the original.
    pub fn add_files(&mut self, files: Vec<PathBuf>) -> Vec<String> {
        let mut next = self.next_id();
        let mut failed = Vec::new();
        for file in files {
            let source = file.display().to_string();
            let known = self.s.sounds.iter().any(|s| same_path(&s.source, &source) || same_path(&s.path, &source));
            if !is_audio_file(&file) || known {
                continue;
            }
            self.s.skipped.retain(|p| !same_path(p, &source));
            let (path, auto_image) = match self.keep_copy(&file) {
                Ok(copy) => copy,
                Err(_) => {
                    failed.push(name_of(&file));
                    (source.clone(), sibling_image(&file))
                }
            };
            self.s.sounds.push(Sound { id: next, name: name_of(&file), path, auto_image, source, ..Default::default() });
            next += 1;
        }
        self.changed();
        failed
    }

    /// Copies a sound and its same-named picture into the library.
    fn keep_copy(&self, file: &Path) -> std::io::Result<(String, String)> {
        let copy = copy_into(file, &self.library)?;
        let picture = sibling_image(file);
        if !picture.is_empty() && sibling_image(&copy).is_empty() {
            // The picture must keep the sound's (possibly numbered) name to be found.
            let ext = Path::new(&picture).extension().and_then(|e| e.to_str()).unwrap_or("png");
            let _ = std::fs::copy(&picture, copy.with_extension(ext));
        }
        Ok((copy.display().to_string(), sibling_image(&copy)))
    }

    /// Sounds added one by one before the app kept its own copies: copy them in
    /// now, while the originals still exist.
    fn adopt_added_sounds(&mut self) {
        let mut moved = false;
        for i in 0..self.s.sounds.len() {
            let sound = &self.s.sounds[i];
            if !sound.folder.is_empty() || is_inside(&sound.path, &self.library) {
                continue;
            }
            let original = PathBuf::from(&sound.path);
            if !original.is_file() {
                continue;
            }
            if let Ok((path, auto_image)) = self.keep_copy(&original) {
                let sound = &mut self.s.sounds[i];
                sound.source = std::mem::replace(&mut sound.path, path);
                sound.auto_image = auto_image;
                moved = true;
            }
        }
        for i in 0..self.s.sounds.len() {
            let image = self.s.sounds[i].image.clone();
            if !image.is_empty() && !is_inside(&image, &self.library) && Path::new(&image).is_file() {
                if let Ok(copy) = copy_into(Path::new(&image), &self.library.join("Pictures")) {
                    self.s.sounds[i].image = copy.display().to_string();
                    moved = true;
                }
            }
        }
        if moved {
            self.changed();
        }
    }

    /// Deletes the app's copies a removed tile used, unless another tile uses them.
    fn delete_copies(&self, sound: &Sound) {
        let used = |path: &str| self.s.sounds.iter().any(|s| s.id != sound.id && (same_path(&s.path, path) || same_path(&s.image, path)));
        let mut files = vec![sound.path.clone(), sound.image.clone()];
        if is_inside(&sound.auto_image, &self.library) && !used(&sound.path) {
            files.push(sound.auto_image.clone());
        }
        for file in files {
            if !file.is_empty() && is_inside(&file, &self.library) && !used(&file) {
                let _ = std::fs::remove_file(&file);
            }
        }
    }

    /// Imports every sound in a folder (and its subfolders) as tiles, and keeps
    /// following the folder: files added or deleted there show up here.
    pub fn import_folder(&mut self, folder: PathBuf) {
        let folder = folder.display().to_string();
        if !self.s.folders.iter().any(|f| same_path(f, &folder)) {
            self.s.folders.push(folder.clone());
        }
        self.s.page = folder.clone();
        let listing = scan_folder(Path::new(&folder));
        self.apply_scan(vec![(folder, listing)]);
        self.changed();
    }

    pub fn remove_folder(&mut self, folder: &str) {
        let ids: Vec<u64> = self.s.sounds.iter().filter(|s| same_path(&s.folder, folder)).map(|s| s.id).collect();
        for id in ids {
            self.forget(id);
        }
        self.s.folders.retain(|f| !same_path(f, folder));
        let prefix = format!("{}\\", folder.trim_end_matches('\\')).to_lowercase();
        self.s.skipped.retain(|p| !p.to_lowercase().starts_with(&prefix));
        if same_path(&self.s.page, folder) {
            self.s.page = PAGE_ALL.into();
        }
        self.changed();
    }

    fn forget(&mut self, id: u64) {
        engine::stop_clip(id);
        self.s.sounds.retain(|s| s.id != id);
        self.clips.remove(&id);
        self.last_played.remove(&id);
        if self.capturing == Some(id) {
            self.capturing = None;
        }
    }

    pub fn remove(&mut self, id: u64) {
        if let Some(sound) = self.sound(id).cloned() {
            // A tile from a folder would come back on the next scan; remember it was removed.
            if !sound.folder.is_empty() {
                self.s.skipped.push(sound.path.clone());
            }
            self.delete_copies(&sound);
        }
        self.forget(id);
        self.changed();
    }

    /// Brings the tiles of an imported folder in line with its files.
    fn apply_scan(&mut self, listings: Vec<Listing>) {
        let mut structural = false;
        let mut next = self.next_id();
        for (folder, listing) in listings {
            // The folder is missing (unplugged drive?): leave its tiles alone.
            let Some(files) = listing else { continue };
            if !self.s.folders.iter().any(|f| same_path(f, &folder)) {
                continue;
            }
            let present: HashSet<String> = files.iter().map(|(p, _)| p.to_lowercase()).collect();
            let gone: Vec<u64> = self
                .s
                .sounds
                .iter()
                .filter(|s| same_path(&s.folder, &folder) && !present.contains(&s.path.to_lowercase()))
                .map(|s| s.id)
                .collect();
            for id in gone {
                self.forget(id);
                structural = true;
            }
            for (path, image) in files {
                if let Some(sound) = self.s.sounds.iter_mut().find(|s| same_path(&s.path, &path)) {
                    if sound.auto_image != image {
                        sound.auto_image = image;
                        self.dirty = true;
                    }
                    continue;
                }
                if self.s.skipped.iter().any(|p| same_path(p, &path)) {
                    continue;
                }
                let file = PathBuf::from(&path);
                self.s.sounds.push(Sound {
                    id: next,
                    name: name_of(&file),
                    path,
                    folder: folder.clone(),
                    auto_image: image,
                    ..Default::default()
                });
                next += 1;
                structural = true;
            }
        }
        if structural {
            self.changed();
        }
    }

    // ----- Editing a tile ----------------------------------------------------------

    pub fn rename(&mut self, id: u64, name: &str) {
        let name = name.trim();
        if let Some(sound) = self.sound_mut(id) {
            if !name.is_empty() && sound.name != name {
                sound.name = name.to_owned();
                self.changed();
            }
        }
    }

    /// Sets the tile's picture, keeping a copy in the app's Sounds folder.
    pub fn set_image(&mut self, id: u64, image: Option<PathBuf>) {
        let Some(old) = self.sound(id).map(|s| s.image.clone()) else { return };
        let new = match image {
            Some(file) => copy_into(&file, &self.library.join("Pictures")).unwrap_or(file).display().to_string(),
            None => String::new(),
        };
        if let Some(sound) = self.sound_mut(id) {
            sound.image = new;
        }
        let in_use = self.s.sounds.iter().any(|s| same_path(&s.image, &old));
        if !old.is_empty() && !in_use && is_inside(&old, &self.library) {
            let _ = std::fs::remove_file(&old);
        }
        self.changed();
    }

    pub fn set_looping(&mut self, id: u64, on: bool) {
        if let Some(sound) = self.sound_mut(id) {
            sound.looping = on;
            engine::set_looping(id, on);
            self.changed();
        }
    }

    pub fn set_volume(&mut self, id: u64, volume: f32) {
        if let Some(sound) = self.sound_mut(id) {
            sound.volume = volume.clamp(0.0, 2.0);
            self.changed();
        }
    }

    pub fn play(&mut self, id: u64) {
        if !engine::is_running() {
            self.status = if self.s.enabled {
                "The soundboard is still starting. Try again in a moment.".into()
            } else {
                "Turn the soundboard on to play sounds.".into()
            };
            self.dirty = true;
            return;
        }
        let Some(sound) = self.sound(id) else { return };
        let (volume, looping, path) = (sound.volume, sound.looping, sound.path.clone());
        self.last_played.insert(id, Instant::now());
        match self.clips.get(&id) {
            Some(ClipSlot::Ready(clip)) => engine::play(id, clip.clone(), volume, looping),
            Some(ClipSlot::Failed(_)) => {}
            _ => {
                self.decode(id, path, true);
                self.pending_play = Some((id, Instant::now()));
                self.dirty = true;
            }
        }
    }

    /// Plays the sound, or stops it if it is playing.
    pub fn toggle(&mut self, id: u64) {
        if self.playing.contains(&id) {
            engine::stop_clip(id);
        } else {
            self.play(id);
        }
    }

    pub fn stop_all(&mut self) {
        self.pending_play = None;
        engine::stop_all();
    }

    // ----- Keys ---------------------------------------------------------------

    pub fn begin_capture(&mut self, id: u64) {
        self.capturing = Some(id);
        self.dirty = true;
    }

    pub fn cancel_capture(&mut self) {
        self.capturing = None;
        self.dirty = true;
    }

    /// Applies a key the user pressed while a sound waited for one.
    /// Returns an error to show when the key cannot be used.
    pub fn capture_key(&mut self, text: &str, ctrl: bool, alt: bool, shift: bool, win: bool) -> Result<(), String> {
        let Some(id) = self.capturing else { return Ok(()) };
        match text {
            "\u{1b}" => {
                self.cancel_capture();
                return Ok(());
            }
            "\u{8}" | "\u{7f}" => {
                if let Some(sound) = self.sound_mut(id) {
                    sound.key.clear();
                }
                self.capturing = None;
                self.changed();
                return Ok(());
            }
            _ => {}
        }
        let Some(key) = key_name(text) else {
            return Err("Use a letter, a number or F1–F24.".into());
        };
        let is_function = key.starts_with('F') && key.len() > 1;
        if !is_function && !(ctrl || alt) {
            return Err("Add Ctrl or Alt, so the key still types normally elsewhere.".into());
        }
        let mut parts = Vec::new();
        if ctrl {
            parts.push("Ctrl");
        }
        if alt {
            parts.push("Alt");
        }
        if shift {
            parts.push("Shift");
        }
        if win {
            parts.push("Win");
        }
        parts.push(&key);
        let shortcut = parts.join("+");
        if RESERVED.contains(&shortcut.as_str()) {
            return Err(format!("{shortcut} already controls the boost."));
        }
        if let Some(other) = self.s.sounds.iter().find(|s| s.id != id && s.key == shortcut) {
            return Err(format!("{shortcut} already plays “{}”.", other.name));
        }
        let mut path = None;
        if let Some(sound) = self.sound_mut(id) {
            sound.key = shortcut;
            path = Some(sound.path.clone());
        }
        if let Some(path) = path {
            self.decode(id, path, false);
        }
        self.capturing = None;
        self.changed();
        Ok(())
    }

    /// Hot keys to register while the soundboard is on.
    pub fn hotkeys(&self) -> Vec<(HotKey, u64)> {
        // While a new key is being chosen, Windows must let every key reach the window.
        if !self.s.enabled || self.capturing.is_some() {
            return Vec::new();
        }
        self.s.sounds.iter().filter_map(|s| parse_shortcut(&s.key).map(|k| (k, s.id))).collect()
    }

    // ----- Desktop widget ----------------------------------------------------------

    pub fn set_widget_visible(&mut self, on: bool) {
        self.s.widget.visible = on;
        self.changed();
    }

    pub fn set_widget_position(&mut self, x: i32, y: i32) {
        let w = &mut self.s.widget;
        if !w.placed || w.x != x || w.y != y {
            (w.placed, w.x, w.y) = (true, x, y);
            self.save_due = Some(Instant::now() + Duration::from_millis(800));
        }
    }

    pub fn set_widget_button(&mut self, button: Option<(i32, i32, bool, bool)>) {
        if self.s.widget.button != button {
            self.s.widget.button = button;
            self.save_due = Some(Instant::now() + Duration::from_millis(800));
        }
    }

    pub fn change_widget_columns(&mut self, step: i32) {
        let w = &mut self.s.widget;
        w.columns = (w.columns as i32 + step).clamp(WIDGET_COLUMNS.0 as i32, WIDGET_COLUMNS.1 as i32) as u32;
        self.changed();
    }

    pub fn change_widget_tile(&mut self, step: i32) {
        let w = &mut self.s.widget;
        w.tile = (w.tile as i32 + step).clamp(WIDGET_TILE.0 as i32, WIDGET_TILE.1 as i32) as u32;
        self.changed();
    }

    pub fn set_widget_pinned(&mut self, on: bool) {
        self.s.widget.pinned = on;
        self.changed();
    }

    pub fn set_widget_auto_hide(&mut self, on: bool) {
        self.s.widget.auto_hide = on;
        self.changed();
    }

    pub fn set_widget_page(&mut self, page: String) {
        self.s.widget.page = page;
        self.changed();
    }

    // ----- Settings -------------------------------------------------------------

    pub fn set_enabled(&mut self, on: bool) {
        self.s.enabled = on;
        self.retry_at = None;
        if !on {
            engine::stop();
            self.active = None;
            self.status = "Soundboard off".into();
        }
        self.changed();
    }

    pub fn set_mic_device(&mut self, id: String) {
        self.s.mic_device = id;
        self.changed();
    }

    pub fn set_output_device(&mut self, id: String) {
        self.s.output_device = id;
        self.changed();
    }

    pub fn set_mic_enabled(&mut self, on: bool) {
        self.s.mic_enabled = on;
        engine::set_mic_enabled(on);
        self.changed();
    }

    pub fn set_monitor(&mut self, on: bool) {
        self.s.monitor = on;
        engine::set_monitor(on);
        self.changed();
    }

    pub fn set_mic_gain(&mut self, gain: f32) {
        self.s.mic_gain = gain.clamp(0.0, 2.0);
        engine::set_mic_gain(self.s.mic_gain);
        self.changed();
    }

    pub fn set_sounds_gain(&mut self, gain: f32) {
        self.s.sounds_gain = gain.clamp(0.0, 2.0);
        engine::set_clip_gain(self.s.sounds_gain);
        self.changed();
    }

    // ----- Devices ----------------------------------------------------------------

    /// The playback device that feeds the virtual microphone.
    pub fn virtual_mic_output(devices: &DeviceLists) -> Option<&Device> {
        VIRTUAL_MIC_PLAYBACK
            .iter()
            .find_map(|needle| devices.outputs.iter().find(|d| d.name.contains(needle)))
    }

    pub fn is_virtual_recording(device: &Device) -> bool {
        VIRTUAL_MIC_RECORDING.iter().any(|needle| device.name.contains(needle))
    }

    /// Microphones the mix may use (never the virtual microphone itself).
    pub fn microphones(devices: &DeviceLists) -> Vec<&Device> {
        devices.inputs.iter().filter(|d| !Self::is_virtual_recording(d)).collect()
    }

    fn resolve(&self, devices: &DeviceLists) -> Result<Config, String> {
        // The mic effect adds the sounds inside Windows; the voice never passes through the app.
        let effect = engine::MIC_EFFECT_OUTPUT;
        if self.s.output_device == effect || (self.s.output_device.is_empty() && self.effect_installed) {
            if !self.effect_installed {
                return Err("The mic effect is not installed. Click \u{201c}Install mic effect\u{201d}.".into());
            }
            return Ok(Config { mic: None, output: effect.into(), monitor: self.s.monitor.then(String::new) });
        }
        let output = if !self.s.output_device.is_empty() {
            devices
                .outputs
                .iter()
                .find(|d| d.id == self.s.output_device)
                .map(|d| d.id.clone())
                .ok_or("The chosen soundboard output is unavailable. Pick another in the Soundboard tab.")?
        } else {
            Self::virtual_mic_output(devices)
                .map(|d| d.id.clone())
                .ok_or("Click \u{201c}Install mic effect\u{201d} so people in your calls hear the sounds.")?
        };
        let mics = Self::microphones(devices);
        let mic = if !self.s.mic_device.is_empty() {
            mics.iter().find(|d| d.id == self.s.mic_device).map(|d| d.id.clone())
        } else {
            mics.iter()
                .find(|d| d.is_communications_default)
                .or_else(|| mics.iter().find(|d| d.is_default))
                .or_else(|| mics.first())
                .map(|d| d.id.clone())
        };
        Ok(Config { mic, output, monitor: self.s.monitor.then(String::new) })
    }

    /// Collects finished background work: decoded sounds, tile pictures and
    /// folder scans.
    fn collect_work(&mut self) {
        let mut decoded_any = false;
        while let Ok((id, path, result)) = self.decode_rx.try_recv() {
            // Ignore results for a sound that was removed or re-pointed since.
            if !self.s.sounds.iter().any(|s| s.id == id && s.path == path) {
                continue;
            }
            let slot = match result {
                Ok(clip) => ClipSlot::Ready(clip),
                Err(e) => ClipSlot::Failed(e),
            };
            self.clips.insert(id, slot);
            decoded_any = true;
            if let Some((pending, asked)) = self.pending_play {
                if pending == id {
                    self.pending_play = None;
                    // Too late to feel like a response to the click: skip it.
                    if asked.elapsed() < Duration::from_secs(3) {
                        self.play(id);
                    }
                }
            }
            self.dirty = true;
        }
        if decoded_any {
            self.trim_clips();
        }
        while let Ok((path, pixels)) = self.thumb_rx.try_recv() {
            let image = pixels.map(Image::from_rgba8);
            self.images.insert(path, image);
            self.dirty = true;
        }
        while let Ok(listings) = self.scan_rx.try_recv() {
            self.scanning = false;
            self.apply_scan(listings);
        }
        if !self.scanning && !self.s.folders.is_empty() && Instant::now() >= self.next_scan {
            self.scanning = true;
            self.next_scan = Instant::now() + RESCAN_EVERY;
            let (folders, tx) = (self.s.folders.clone(), self.scan_tx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(scan_job(folders));
            });
        }
    }

    /// Runs every ~100 ms on the UI thread.
    pub fn tick(&mut self, devices: &DeviceLists) {
        self.collect_work();
        if self.save_due.is_some_and(|t| Instant::now() >= t) {
            self.save_now();
        }
        let playing = engine::playing();
        if playing != self.playing {
            self.playing = playing;
            self.dirty = true;
        }

        let running = engine::is_running() || engine::is_starting();
        if !self.s.enabled {
            return;
        }
        let wanted = self.resolve(devices);
        match wanted {
            Err(problem) => {
                if running {
                    engine::stop();
                    self.active = None;
                }
                if self.status != problem {
                    self.status = problem;
                    self.dirty = true;
                }
            }
            Ok(config) => {
                let stale = self.active.as_ref() != Some(&config);
                if running && !stale {
                    let status = engine::status();
                    if status != self.status {
                        self.status = status;
                        self.dirty = true;
                    }
                    return;
                }
                if !running && !stale {
                    // It stopped on its own (a device vanished): retry after a pause.
                    let status = engine::status();
                    if status != self.status {
                        self.status = status;
                        self.dirty = true;
                    }
                    match self.retry_at {
                        None => {
                            self.retry_at = Some(Instant::now() + Duration::from_secs(3));
                            return;
                        }
                        Some(t) if Instant::now() < t => return,
                        Some(_) => {}
                    }
                }
                self.retry_at = None;
                engine::start(config.mic.clone(), config.output.clone(), config.monitor.clone());
                self.active = Some(config);
                self.status = engine::status();
                self.dirty = true;
            }
        }
    }

    pub fn shutdown(&mut self) {
        if self.save_due.is_some() {
            self.save_now();
        }
        engine::stop();
    }
}

/// Shortcuts the app already uses for the boost.
const RESERVED: [&str; 3] = ["Ctrl+Alt+Up", "Ctrl+Alt+Down", "Ctrl+Alt+B"];

/// Key text from Slint to the name used in shortcuts ("A", "7", "F5").
fn key_name(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match c {
        'a'..='z' | 'A'..='Z' | '0'..='9' => Some(c.to_ascii_uppercase().to_string()),
        // Slint's function keys use the private-use range from U+F704 (F1).
        '\u{F704}'..='\u{F71B}' => Some(format!("F{}", c as u32 - 0xF704 + 1)),
        _ => None,
    }
}

pub fn parse_shortcut(shortcut: &str) -> Option<HotKey> {
    if shortcut.is_empty() {
        return None;
    }
    let mut mods = Modifiers::empty();
    let mut code = None;
    for part in shortcut.split('+') {
        match part {
            "Ctrl" => mods |= Modifiers::CONTROL,
            "Alt" => mods |= Modifiers::ALT,
            "Shift" => mods |= Modifiers::SHIFT,
            "Win" => mods |= Modifiers::META,
            key => code = Some(key_code(key)?),
        }
    }
    Some(HotKey::new((!mods.is_empty()).then_some(mods), code?))
}

fn key_code(key: &str) -> Option<Code> {
    const LETTERS: [Code; 26] = [
        Code::KeyA, Code::KeyB, Code::KeyC, Code::KeyD, Code::KeyE, Code::KeyF, Code::KeyG, Code::KeyH,
        Code::KeyI, Code::KeyJ, Code::KeyK, Code::KeyL, Code::KeyM, Code::KeyN, Code::KeyO, Code::KeyP,
        Code::KeyQ, Code::KeyR, Code::KeyS, Code::KeyT, Code::KeyU, Code::KeyV, Code::KeyW, Code::KeyX,
        Code::KeyY, Code::KeyZ,
    ];
    const DIGITS: [Code; 10] = [
        Code::Digit0, Code::Digit1, Code::Digit2, Code::Digit3, Code::Digit4,
        Code::Digit5, Code::Digit6, Code::Digit7, Code::Digit8, Code::Digit9,
    ];
    const FUNCTION: [Code; 24] = [
        Code::F1, Code::F2, Code::F3, Code::F4, Code::F5, Code::F6, Code::F7, Code::F8,
        Code::F9, Code::F10, Code::F11, Code::F12, Code::F13, Code::F14, Code::F15, Code::F16,
        Code::F17, Code::F18, Code::F19, Code::F20, Code::F21, Code::F22, Code::F23, Code::F24,
    ];
    let bytes = key.as_bytes();
    match bytes {
        [c @ b'A'..=b'Z'] => Some(LETTERS[(c - b'A') as usize]),
        [c @ b'0'..=b'9'] => Some(DIGITS[(c - b'0') as usize]),
        [b'F', rest @ ..] if !rest.is_empty() => {
            let n: usize = std::str::from_utf8(rest).ok()?.parse().ok()?;
            FUNCTION.get(n.checked_sub(1)?).copied()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names() {
        assert_eq!(key_name("q").as_deref(), Some("Q"));
        assert_eq!(key_name("\u{11}"), None, "the Ctrl key alone is not a shortcut key");
        assert_eq!(key_name("\u{F704}").as_deref(), Some("F1"));
        assert_eq!(key_name("\u{F71B}").as_deref(), Some("F24"));
        assert_eq!(key_name("\u{1b}"), None);
        assert_eq!(key_name("ab"), None);
    }

    #[test]
    fn shortcuts_round_trip() {
        let k = parse_shortcut("Ctrl+Alt+7").unwrap();
        assert_eq!(k, HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Digit7));
        assert_eq!(parse_shortcut("F13").unwrap(), HotKey::new(None, Code::F13));
        assert!(parse_shortcut("Ctrl+F25").is_none());
        assert!(parse_shortcut("").is_none());
    }

    #[test]
    fn capture_rules() {
        let dir = std::env::temp_dir();
        let mut board = Soundboard::new(&dir.join("sb-capture-test-missing-dir"));
        board.s.sounds = vec![
            Sound { id: 1, name: "Horn".into(), key: "Ctrl+Alt+1".into(), ..Default::default() },
            Sound { id: 2, name: "Clap".into(), ..Default::default() },
        ];
        board.begin_capture(2);
        assert!(board.capture_key("q", false, false, false, false).is_err(), "letters need a modifier");
        assert!(board.capture_key("1", true, true, false, false).is_err(), "taken by another sound");
        assert!(board.capture_key("b", true, true, false, false).is_err(), "reserved for boost");
        assert!(board.capture_key("2", true, true, false, false).is_ok());
        assert_eq!(board.s.sounds[1].key, "Ctrl+Alt+2");
        assert_eq!(board.capturing, None);
    }

    #[test]
    fn folders_follow_their_files() {
        let dir = std::env::temp_dir().join(format!("sb-folder-test-{}", std::process::id()));
        let sub = dir.join("more");
        std::fs::create_dir_all(&sub).unwrap();
        for f in ["b horn.mp3", "a clap.wav", "notes.txt", "a clap.png"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        std::fs::write(sub.join("c drum.ogg"), b"x").unwrap();

        let mut board = Soundboard::new(&dir.join("no-settings-here"));
        board.import_folder(dir.clone());
        let names: Vec<&str> = board.s.sounds.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a clap", "b horn", "c drum"], "sorted, subfolders included, no text files");
        assert!(board.s.sounds[0].auto_image.ends_with("a clap.png"), "image next to the sound is used");
        assert!(board.s.sounds.iter().all(|s| s.folder == dir.display().to_string()));

        // A removed tile stays removed; a deleted file loses its tile; a new file gets one.
        let horn = board.s.sounds[1].id;
        board.remove(horn);
        std::fs::remove_file(sub.join("c drum.ogg")).unwrap();
        std::fs::write(dir.join("d bell.flac"), b"x").unwrap();
        let listing = scan_folder(&dir);
        board.apply_scan(vec![(dir.display().to_string(), listing)]);
        let names: Vec<&str> = board.s.sounds.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a clap", "d bell"]);

        // Sounds added on their own sit on the "Added" page.
        board.add_files(vec![PathBuf::from("C:\\elsewhere\\solo.mp3")]);
        assert_eq!(board.page_sounds(PAGE_ADDED).len(), 1);
        assert_eq!(board.page_sounds(&dir.display().to_string()).len(), 2);
        assert_eq!(board.page_sounds(PAGE_ALL).len(), 3);

        board.remove_folder(&dir.display().to_string());
        assert_eq!(board.s.sounds.len(), 1);
        assert!(board.s.skipped.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn added_sounds_survive_the_original() {
        let dir = std::env::temp_dir().join(format!("sb-library-test-{}", std::process::id()));
        let outside = dir.join("Downloads");
        std::fs::create_dir_all(&outside).unwrap();
        let horn = outside.join("horn.mp3");
        std::fs::write(&horn, b"one").unwrap();
        std::fs::write(outside.join("horn.png"), b"pic").unwrap();
        let app = dir.join("app");
        let mut board = Soundboard::new(&app);

        assert!(board.add_files(vec![horn.clone()]).is_empty());
        let copy = board.s.sounds[0].path.clone();
        assert!(copy.starts_with(&app.join("Sounds").display().to_string()), "{copy}");
        assert!(board.s.sounds[0].auto_image.ends_with("horn.png"), "the picture came along");
        std::fs::remove_file(&horn).unwrap();
        assert!(Path::new(&copy).is_file(), "the tile still has its sound");

        // The same original is not added twice; another file with the same name is kept apart.
        std::fs::write(&horn, b"two").unwrap();
        board.add_files(vec![horn.clone()]);
        assert_eq!(board.s.sounds.len(), 1);
        let other = dir.join("horn.mp3");
        std::fs::write(&other, b"different").unwrap();
        board.add_files(vec![other]);
        assert!(board.s.sounds[1].path.ends_with("horn (2).mp3"));

        // Removing the tile removes the app's copy.
        let id = board.s.sounds[0].id;
        board.remove(id);
        assert!(!Path::new(&copy).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
