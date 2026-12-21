// Super Booster: native Rust + Slint (GPU-rendered) front end for the audio_core engine.
#![windows_subsystem = "windows"]

mod backend;
mod notify;
mod devices;
mod mic_effect;
mod platform;
mod route;
mod settings;
mod soundboard;
mod tray;
mod updater;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::Duration;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, PhysicalPosition, SharedString, VecModel};

use backend::Backend;
use devices::DIGITAL_SOURCE;
use settings::MATERIALS;
use updater::{State as UpdateState, Updater};

slint::include_modules!();

static MAIN_WEAK: Mutex<Option<slint::Weak<MainWindow>>> = Mutex::new(None);

/// Ids behind each combo box row, in the same order as the names shown.
#[derive(Default)]
struct ComboIds {
    playback: Vec<String>,
    source: Vec<String>,
    input: Vec<String>,
}

struct App {
    main: MainWindow,
    mini: MiniWindow,
    backend: RefCell<Backend>,
    ids: RefCell<ComboIds>,
    main_prepared: RefCell<bool>,
    hotkeys: Option<GlobalHotKeyManager>,
    hotkey_ids: [u32; 3],
    hotkeys_registered: RefCell<bool>,
    tray: RefCell<Option<tray::Tray>>,
    update_win: UpdateWindow,
    updater: RefCell<Updater>,
    install_after_download: Cell<bool>,
    toast_tx: Sender<&'static str>,
    toast_rx: Receiver<&'static str>,
    board: RefCell<soundboard::Soundboard>,
    /// Sound shortcuts registered with Windows, with the sound each plays.
    sound_keys: RefCell<Vec<(HotKey, u64)>>,
    /// Device ids behind the soundboard's microphone and output lists.
    board_ids: RefCell<(Vec<String>, Vec<String>)>,
    capture_error: RefCell<String>,
    last_sound_key: Cell<(u64, std::time::Instant)>,
    /// Result of a running mic effect install or removal.
    effect_rx: RefCell<Option<Receiver<Result<(), String>>>>,
    effect_note: RefCell<String>,
    /// The floating desktop soundboard.
    widget: SoundboardWidget,
    main_tiles: Rc<VecModel<SoundItem>>,
    widget_tiles: Rc<VecModel<SoundItem>>,
    /// Page ids behind the page names shown.
    page_ids: RefCell<Vec<String>>,
    /// Tile open in the editor.
    selected: Cell<Option<u64>>,
    /// The widget is shrunk to its button: which corner the button sits in
    /// (right, bottom), so it opens back over the same spot.
    widget_shrunk: Cell<Option<(bool, bool)>>,
    /// When the mouse left the widget.
    widget_left_at: Cell<Option<std::time::Instant>>,
    /// Where the collapsed button sat (and which corner of the open widget it
    /// marks), so shrinking puts it back there even if the open widget had to
    /// move to fit on screen. Forgotten when the open widget is dragged.
    widget_button: Cell<Option<(PhysicalPosition, (bool, bool))>>,
    /// Files and folders dropped on a window, added on the next tick.
    dropped: RefCell<Vec<std::path::PathBuf>>,
}

/// Colour for a tile without a picture, the same for the same name.
fn tile_tint(name: &str) -> slint::Color {
    const TINTS: [(u8, u8, u8); 10] = [
        (59, 130, 246), (16, 185, 129), (239, 68, 68), (245, 158, 11), (139, 92, 246),
        (236, 72, 153), (20, 184, 166), (249, 115, 22), (99, 102, 241), (132, 204, 22),
    ];
    let hash = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
    let (r, g, b) = TINTS[hash as usize % TINTS.len()];
    slint::Color::from_rgb_u8(r, g, b)
}

/// Updates a tile model in place, so tiles that did not change keep their
/// hover and press state.
fn fill_tiles(model: &VecModel<SoundItem>, items: Vec<SoundItem>) {
    use slint::Model;
    if model.row_count() != items.len() {
        model.set_vec(items);
        return;
    }
    for (i, item) in items.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&item) {
            model.set_row_data(i, item);
        }
    }
}

fn to_model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn names(list: Vec<String>) -> ModelRc<SharedString> {
    to_model(list.into_iter().map(SharedString::from).collect())
}

impl App {
    fn hotkey_list() -> [HotKey; 3] {
        let mods = Some(Modifiers::CONTROL | Modifiers::ALT);
        [
            HotKey::new(mods, Code::ArrowUp),
            HotKey::new(mods, Code::ArrowDown),
            HotKey::new(mods, Code::KeyB),
        ]
    }

    fn sync_hotkeys(&self) {
        let Some(manager) = &self.hotkeys else { return };
        let want = self.backend.borrow().s.hotkeys_enabled;
        let mut registered = self.hotkeys_registered.borrow_mut();
        if want == *registered {
            return;
        }
        let keys = Self::hotkey_list();
        if want {
            let _ = manager.register_all(&keys);
        } else {
            let _ = manager.unregister_all(&keys);
        }
        *registered = want;
    }

    /// Copies the fast-changing meter values (every frame).
    fn sync_meters(&self) {
        let b = self.backend.borrow();
        let m = &self.main;
        m.set_out_l(b.out_l);
        m.set_out_r(b.out_r);
        m.set_in_peak(b.in_l.max(b.in_r));
        m.set_limiter_reduction(b.limiter_reduction);
        m.set_spectrum(to_model(b.spectrum.to_vec()));
        self.mini.set_out_l(b.out_l);
        self.mini.set_out_r(b.out_r);
    }

    /// Copies everything else after a change.
    fn sync_all(&self) {
        let mut b = self.backend.borrow_mut();
        b.ui_dirty = false;
        let m = &self.main;
        let s = &b.s;
        m.set_volume(s.volume as f32);
        m.set_decibel_text(b.decibel_text().into());
        m.set_engine_active(b.engine_active);
        m.set_engine_starting(b.engine_starting);
        m.set_direct_mode(s.direct_mode);
        m.set_status_message(b.status.clone().into());
        m.set_setup_issue(b.audio_setup_issue().into());
        m.set_super_boost(s.super_boost);
        m.set_limiter_enabled(s.limiter_enabled);
        m.set_bass_boost(s.bass_boost as f32);
        m.set_master_volume(b.master_volume as f32);
        m.set_autostart(s.autostart);
        m.set_hotkeys_enabled(s.hotkeys_enabled);
        m.set_show_tray_msg(s.show_tray_msg);
        m.set_material(s.appearance_material.clone().into());

        m.set_sessions(to_model(
            b.sessions
                .iter()
                .map(|x| SessionItem {
                    pid: x.pid as i32,
                    name: x.name.clone().into(),
                    volume: x.volume,
                    muted: x.muted,
                    peak: x.peak,
                })
                .collect(),
        ));

        let mut ids = self.ids.borrow_mut();
        let outputs = &b.devices.outputs;
        let auto = b.automatic_playback_name();
        let mut playback_names = vec![if auto.is_empty() {
            "Automatic playback (no suitable device)".to_string()
        } else {
            format!("Automatic playback ({auto})")
        }];
        ids.playback = vec![String::new()];
        let digital = b.digital_source_name();
        let mut source_names = vec![
            "Choose a source".to_string(),
            if digital.is_empty() {
                "Automatic Digital Output (unavailable)".to_string()
            } else {
                format!("Automatic Digital Output ({digital})")
            },
        ];
        ids.source = vec![String::new(), DIGITAL_SOURCE.to_string()];
        for d in outputs {
            playback_names.push(d.name.clone());
            ids.playback.push(d.id.clone());
            source_names.push(d.name.clone());
            ids.source.push(d.id.clone());
        }
        ids.input = b.devices.inputs.iter().map(|d| d.id.clone()).collect();
        let index_of = |list: &[String], id: &str| list.iter().position(|x| x == id).unwrap_or(0) as i32;
        m.set_playback_index(index_of(&ids.playback, &s.out_device));
        m.set_source_index(index_of(&ids.source, &s.system_audio_source));
        m.set_input_index(index_of(&ids.input, &s.in_device));
        m.set_playback_names(names(playback_names));
        m.set_source_names(names(source_names));
        m.set_input_names(names(b.devices.inputs.iter().map(|d| d.name.clone()).collect()));
        let win_out = b.windows_output_name();
        m.set_windows_output_text(if s.out_device.is_empty() {
            SharedString::new()
        } else if win_out.is_empty() {
            "Windows has no default playback device.".into()
        } else {
            format!("Windows default output is {win_out}").into()
        });
        m.set_source_help(if s.system_audio_source == DIGITAL_SOURCE {
            "Use this if nothing is plugged into your PC’s digital audio port. Boost routes Windows’ default media audio through that output and plays it through your speakers or headphones. Pausing restores the previous Windows outputs."
        } else {
            "Choose Automatic Digital Output to use an unused digital audio port with no install. For a manually selected source, assign your apps to that device in Windows Volume Mixer."
        }.into());

        let mini = &self.mini;
        mini.set_volume(s.volume as f32);
        mini.set_engine_active(b.engine_active);
        mini.set_engine_starting(b.engine_starting);
        mini.set_direct_mode(s.direct_mode);

        if let Some(t) = self.tray.borrow().as_ref() {
            t.update(b.engine_active, b.engine_starting, s.volume);
        }
        drop(ids);
        drop(b);
        self.sync_hotkeys();
    }

    fn sync_updates(&self) {
        let mut u = self.updater.borrow_mut();
        u.dirty = false;
        let state = match u.state {
            UpdateState::Idle => "idle",
            UpdateState::Checking => "checking",
            UpdateState::Current => "current",
            UpdateState::Available => "available",
            UpdateState::Downloading => "downloading",
            UpdateState::Ready => "ready",
            UpdateState::Installing => "installing",
            UpdateState::Error => "error",
        };
        let status: SharedString = u.status_text().into();
        let m = &self.main;
        m.set_current_version(updater::CURRENT_VERSION.into());
        m.set_update_status(status.clone());
        m.set_auto_install(u.auto_install());
        m.set_auto_check(u.automatic());
        m.set_notify_index(match u.notification_mode() {
            "quiet" => 0,
            "toast" => 1,
            "dialog" => 3,
            _ => 2,
        });
        m.set_update_busy(matches!(u.state, UpdateState::Checking | UpdateState::Downloading | UpdateState::Installing));
        m.set_update_available(matches!(u.state, UpdateState::Available | UpdateState::Ready | UpdateState::Downloading));
        let w = &self.update_win;
        w.set_current_version(updater::CURRENT_VERSION.into());
        w.set_version(u.version().into());
        w.set_notes(u.release.as_ref().map(|r| r.notes.clone()).unwrap_or_default().into());
        w.set_state(state.into());
        w.set_status(status);
        w.set_progress(u.progress as f32);
    }

    /// Shows the update window in the screen corner (`corner`) or centered.
    fn show_update_window(&self, corner: bool) {
        self.sync_updates();
        let (cursor, work) = platform::cursor_and_work_area();
        let _ = cursor;
        self.update_win.show().ok();
        let scale = self.update_win.window().scale_factor();
        let (w, h) = ((420.0 * scale) as i32, (330.0 * scale) as i32);
        let (x, y) = if corner {
            (work.right - w - 16, work.bottom - h - 16)
        } else {
            ((work.left + work.right - w) / 2, (work.top + work.bottom - h) / 2)
        };
        self.update_win.window().set_position(PhysicalPosition::new(x, y));
        platform::bring_to_front(self.update_win.window());
    }

    fn handle_update_events(&self) {
        let events = self.updater.borrow_mut().tick();
        for event in events {
            match event {
                updater::Event::Offer => {
                    let corner = self.updater.borrow().notification_mode() != "dialog";
                    self.show_update_window(corner);
                }
                updater::Event::Notify(version) => {
                    notify::show(
                        &format!("Super Booster {version} is available"),
                        "Open the update details to download and install it.",
                        "update",
                        Some(self.toast_tx.clone()),
                    );
                }
                updater::Event::InstallReady => self.quit(),
            }
        }
        // Continue an interactive "Update" once the download is verified.
        if self.install_after_download.get() {
            let state = self.updater.borrow().state;
            if state == UpdateState::Ready {
                self.install_after_download.set(false);
                self.updater.borrow_mut().install();
            } else if !matches!(state, UpdateState::Downloading) {
                self.install_after_download.set(false);
            }
        }
        while let Ok(tag) = self.toast_rx.try_recv() {
            match tag {
                "update" => self.show_update_window(false),
                _ => self.show_main(),
            }
        }
        // Background installs wait until nobody is looking and audio is idle.
        let allowed = {
            let b = self.backend.borrow();
            let window_away = !self.main.window().is_visible() || self.main.window().is_minimized();
            let audio_idle = !b.engine_active || b.out_l.max(b.out_r) <= 0.0001;
            window_away && !self.mini.window().is_visible() && audio_idle
        };
        self.updater.borrow_mut().set_background_install_allowed(allowed);
        if self.updater.borrow().dirty {
            self.sync_updates();
        }
    }

    fn after_change(&self) {
        let dirty = self.backend.borrow().ui_dirty;
        if dirty {
            self.sync_all();
        }
        let setup = std::mem::take(&mut self.backend.borrow_mut().show_setup_requested);
        if setup {
            self.main.set_active_tab(2);
            self.show_main();
        }
    }

    fn apply_material(&self) {
        let material = self.backend.borrow().s.appearance_material.clone();
        let applied = platform::apply_material(self.main.window(), &material);
        self.main.set_tint_only(!applied);
        self.main.set_material(material.into());
    }

    fn show_main(&self) {
        self.mini.hide().ok();
        let first = !*self.main_prepared.borrow();
        if first {
            if let Some((w, h, pos)) = self.backend.borrow().s.geometry() {
                self.main.window().set_size(LogicalSize::new(w.max(860) as f32, h.max(560) as f32));
                if let Some((x, y)) = pos {
                    self.main.window().set_position(LogicalPosition::new(x as f32, y as f32));
                }
            }
        }
        self.main.show().ok();
        if first {
            *self.main_prepared.borrow_mut() = true;
            platform::set_window_icon(self.main.window());
            self.apply_material();
        }
        platform::bring_to_front(self.main.window());
    }

    fn remember_geometry(&self) {
        let w = self.main.window();
        if !w.is_visible() || w.is_maximized() || w.is_minimized() {
            return;
        }
        let scale = w.scale_factor();
        let size = w.size().to_logical(scale);
        let pos = w.position().to_logical(scale);
        self.backend.borrow_mut().s.set_geometry(
            size.width.round() as u32,
            size.height.round() as u32,
            pos.x.round() as i32,
            pos.y.round() as i32,
        );
    }

    fn hide_main(&self) {
        self.remember_geometry();
        self.backend.borrow_mut().save_now();
        if self.tray.borrow().is_some() {
            self.main.hide().ok();
            if self.backend.borrow().s.show_tray_msg {
                notify::show(
                    "Super Booster",
                    "Still boosting in the background. Click the tray icon for quick volume control.",
                    "hidden",
                    Some(self.toast_tx.clone()),
                );
            }
        } else {
            self.main.window().set_minimized(true);
        }
    }

    fn toggle_mini(&self) {
        if self.mini.window().is_visible() {
            self.mini.hide().ok();
            return;
        }
        let (cursor, work) = platform::cursor_and_work_area();
        self.mini.show().ok();
        let scale = self.mini.window().scale_factor();
        let (pw, ph) = ((320.0 * scale) as i32, (170.0 * scale) as i32);
        let mut x = cursor.x - pw / 2;
        let mut y = cursor.y - ph - 14;
        if x + pw > work.right {
            x = work.right - pw - 8;
        }
        if x < work.left {
            x = work.left + 8;
        }
        if y < work.top {
            y = cursor.y + 14;
        }
        if y + ph > work.bottom {
            y = work.bottom - ph - 8;
        }
        self.mini.window().set_position(PhysicalPosition::new(x, y));
        platform::bring_to_front(self.mini.window());
    }

    fn refresh_effect_note(&self, error: Option<String>) {
        let installed = self.board.borrow().effect_installed;
        *self.effect_note.borrow_mut() = match error {
            Some(e) => e,
            None if installed => {
                let skipped = mic_effect::mics_using_effect_pack();
                if skipped.is_empty() {
                    "Installed. Discord, games and every app that uses your mic hear the sounds.".into()
                } else {
                    format!(
                        "Installed, but skipped on {}: in Windows Sound settings, set its Audio enhancements to \u{201c}Device Default Effects\u{201d}.",
                        skipped.join(", ")
                    )
                }
            }
            None => "Adds the sounds to your real microphone. One Windows permission prompt, no restart.".into(),
        };
    }

    /// Starts installing or removing the mic effect with administrator rights.
    fn change_effect(&self, action: &'static str) {
        if self.effect_rx.borrow().is_some() {
            return;
        }
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(mic_effect::run_elevated(action));
        });
        *self.effect_rx.borrow_mut() = Some(rx);
        *self.effect_note.borrow_mut() = if action == "install" {
            "Setting up… Allow the Windows prompt. Sound pauses for a second.".into()
        } else {
            "Removing… Allow the Windows prompt. Sound pauses for a second.".into()
        };
    }

    /// Copies the soundboard state into the UI after a change.
    fn sync_soundboard(&self) {
        let mut board = self.board.borrow_mut();
        board.dirty = false;
        let b = self.backend.borrow();
        let g = self.main.global::<Soundboard>();
        let virtual_mic = soundboard::Soundboard::virtual_mic_output(&b.devices);

        let mics = soundboard::Soundboard::microphones(&b.devices);
        let mut mic_names = vec!["Automatic (Windows communications microphone)".to_string()];
        let mut mic_ids = vec![String::new()];
        for d in &mics {
            mic_names.push(d.name.clone());
            mic_ids.push(d.id.clone());
        }
        let mut out_names = vec![if board.effect_installed {
            "Automatic (into my microphone with the mic effect)".to_string()
        } else {
            match virtual_mic {
                Some(d) => format!("Automatic virtual microphone ({})", d.name),
                None => "Automatic (install the mic effect first)".to_string(),
            }
        }];
        let mut out_ids = vec![String::new()];
        out_names.push("Into my microphone (mic effect)".to_string());
        out_ids.push(audio_core::soundboard::MIC_EFFECT_OUTPUT.to_string());
        for d in &b.devices.outputs {
            out_names.push(d.name.clone());
            out_ids.push(d.id.clone());
        }
        let index_of = |list: &[String], id: &str| list.iter().position(|x| x == id).unwrap_or(0) as i32;
        g.set_mic_names(names(mic_names));
        g.set_mic_index(index_of(&mic_ids, &board.s.mic_device));
        g.set_output_names(names(out_names));
        g.set_output_index(index_of(&out_ids, &board.s.output_device));
        *self.board_ids.borrow_mut() = (mic_ids, out_ids);

        g.set_enabled(board.s.enabled);
        g.set_running(audio_core::soundboard::is_running());
        g.set_status(board.status.clone().into());
        g.set_virtual_mic_found(virtual_mic.is_some());
        g.set_effect_installed(board.effect_installed);
        g.set_effect_busy(self.effect_rx.borrow().is_some());
        g.set_effect_message(self.effect_note.borrow().clone().into());
        g.set_mic_enabled(board.s.mic_enabled);
        g.set_monitor(board.s.monitor);
        g.set_mic_gain(board.s.mic_gain);
        g.set_sounds_gain(board.s.sounds_gain);
        g.set_capturing_id(board.capturing.map_or(-1, |id| id as i32));
        g.set_capture_error(self.capture_error.borrow().clone().into());
        let pages = board.pages();
        g.set_pages(names(pages.iter().map(|(_, label)| label.clone()).collect()));
        let main_page = board.s.page.clone();
        g.set_page_index(board.page_index(&main_page) as i32);
        let folder_page = board.s.folders.iter().find(|f| **f == main_page).cloned().unwrap_or_default();
        g.set_page_folder(folder_page.into());
        g.set_total_sounds(board.s.sounds.len() as i32);
        let main_items = Self::tile_items(&mut board, &main_page);
        fill_tiles(&self.main_tiles, main_items);

        if self.selected.get().is_some_and(|id| board.sound(id).is_none()) {
            self.selected.set(None);
        }
        match self.selected.get().and_then(|id| board.sound(id).cloned()) {
            Some(sound) => {
                let item = Self::tile_item(&mut board, &sound);
                g.set_selected(item);
                g.set_selected_id(sound.id as i32);
                g.set_selected_path(sound.path.clone().into());
                g.set_selected_custom_image(!sound.image.is_empty());
            }
            None => g.set_selected_id(-1),
        }

        let w = &self.widget;
        let widget = board.s.widget.clone();
        g.set_widget_visible(widget.visible);
        w.set_pages(names(pages.iter().map(|(_, label)| label.clone()).collect()));
        w.set_page_index(board.page_index(&widget.page) as i32);
        let widget_items = Self::tile_items(&mut board, &widget.page);
        fill_tiles(&self.widget_tiles, widget_items);
        w.set_columns(widget.columns as i32);
        w.set_tile(widget.tile as f32);
        w.set_pinned(widget.pinned);
        w.set_auto_hide(widget.auto_hide);
        w.set_any_playing(!board.playing.is_empty());
        w.set_enabled(board.s.enabled);
        w.set_running(audio_core::soundboard::is_running());
        w.set_status(board.status.clone().into());
        *self.page_ids.borrow_mut() = pages.into_iter().map(|(id, _)| id).collect();
        drop(board);
        drop(b);
        self.sync_widget_window();
    }

    fn tile_item(board: &mut soundboard::Soundboard, s: &soundboard::Sound) -> SoundItem {
        let mut problem = board.problem(s.id);
        if problem.is_empty() && board.key_conflicts.contains(&s.id) {
            problem = format!("{} is used by another app. Pick another key.", s.key);
        }
        let image = board.image(s.tile_image());
        SoundItem {
            id: s.id as i32,
            name: s.name.clone().into(),
            key: s.key.clone().into(),
            volume: s.volume,
            looping: s.looping,
            playing: board.playing.contains(&s.id),
            loading: board.is_loading(s.id),
            problem: problem.into(),
            has_image: image.is_some(),
            image: image.unwrap_or_default(),
            tint: tile_tint(&s.name),
            group: if s.folder.is_empty() { SharedString::new() } else { soundboard::folder_label(&s.folder).into() },
        }
    }

    fn tile_items(board: &mut soundboard::Soundboard, page: &str) -> Vec<SoundItem> {
        let sounds: Vec<soundboard::Sound> = board.page_sounds(page).into_iter().cloned().collect();
        sounds.iter().map(|s| Self::tile_item(board, s)).collect()
    }

    /// Shows, places or hides the desktop widget to match the settings.
    fn sync_widget_window(&self) {
        let (want, placed, x, y, button, auto) = {
            let board = self.board.borrow();
            let w = &board.s.widget;
            (w.visible, w.placed, w.x, w.y, w.button, w.auto_hide)
        };
        let window = self.widget.window();
        if want == window.is_visible() {
            return;
        }
        if !want {
            self.widget.hide().ok();
            // Open in full next time it is shown.
            self.widget_shrunk.set(None);
            self.widget_left_at.set(None);
            self.widget_button.set(None);
            self.widget.set_collapsed(false);
            return;
        }
        let handle = (self.widget.get_handle() * window.scale_factor()).round() as i32;
        if let Some((bx, by, right, bottom)) = button.filter(|b| platform::on_screen(b.0 + handle / 2, b.1 + handle / 2)) {
            // The button goes exactly where it was left; with auto-shrink on
            // the widget starts as that button.
            self.widget_button.set(Some((PhysicalPosition::new(bx, by), (right, bottom))));
            if auto {
                self.widget_shrunk.set(Some((right, bottom)));
                self.widget.set_collapsed(true);
                self.widget.show().ok();
                window.set_position(PhysicalPosition::new(bx, by));
                platform::keep_floating_tool(window);
                return;
            }
        }
        self.widget.show().ok();
        if placed && self.widget_button.get().is_some() {
            let (w, h) = self.widget_open_size();
            let (x, y) = platform::fit_on_screen(x, y, w, h);
            window.set_position(PhysicalPosition::new(x, y));
        } else if placed && platform::on_screen(x + 40, y + 20) {
            let (w, h) = self.widget_open_size();
            // The saved spot is where the open widget would be with the button
            // in its corner: remember that button, then fit the widget.
            let work = platform::work_area_at(x + w / 2, y + h / 2);
            let corner = (x + w / 2 > (work.left + work.right) / 2, y + h / 2 > (work.top + work.bottom) / 2);
            let bx = if corner.0 { x + w - handle } else { x };
            let by = if corner.1 { y + h - handle } else { y };
            if platform::on_screen(bx + handle / 2, by + handle / 2) {
                self.widget_button.set(Some((PhysicalPosition::new(bx, by), corner)));
            }
            let (x, y) = platform::fit_on_screen(x, y, w, h);
            window.set_position(PhysicalPosition::new(x, y));
        } else {
            let work = platform::primary_work_area();
            let width = window.size().width as i32;
            let margin = (16.0 * window.scale_factor()) as i32;
            window.set_position(PhysicalPosition::new(work.right - width - margin, work.top + margin));
        }
        platform::keep_floating_tool(window);
    }

    /// Registers the sound shortcuts with Windows when they change.
    fn sync_sound_keys(&self) {
        let Some(manager) = &self.hotkeys else { return };
        let wanted = self.board.borrow().hotkeys();
        let mut current = self.sound_keys.borrow_mut();
        if *current == wanted {
            return;
        }
        for (key, _) in current.iter() {
            let _ = manager.unregister(*key);
        }
        let mut conflicts = Vec::new();
        for (key, id) in &wanted {
            if manager.register(*key).is_err() {
                conflicts.push(*id);
            }
        }
        // Remember what was asked for, so a refused key is not retried every frame.
        *current = wanted;
        drop(current);
        let mut board = self.board.borrow_mut();
        if board.key_conflicts != conflicts {
            board.key_conflicts = conflicts;
            board.dirty = true;
        }
    }

    /// A sound shortcut was pressed. Holding a key repeats the press; ignore
    /// repeats so a held key does not keep restarting the sound.
    fn sound_key_pressed(&self, hotkey_id: u32) {
        let Some(sound) = self.sound_keys.borrow().iter().find(|(k, _)| k.id() == hotkey_id).map(|(_, s)| *s) else {
            return;
        };
        let now = std::time::Instant::now();
        let (last_sound, last_time) = self.last_sound_key.get();
        if last_sound == sound && now.duration_since(last_time) < Duration::from_millis(300) {
            self.last_sound_key.set((sound, now));
            return;
        }
        self.last_sound_key.set((sound, now));
        self.board.borrow_mut().play(sound);
    }

    /// Adds what was dragged onto the app or the widget: sound files become
    /// tiles (copied into the app's Sounds folder), folders become pages.
    fn add_dropped(&self) {
        let dropped = std::mem::take(&mut *self.dropped.borrow_mut());
        if dropped.is_empty() {
            return;
        }
        let (folders, files): (Vec<_>, Vec<_>) = dropped.into_iter().partition(|p| p.is_dir());
        let (sounds, others): (Vec<_>, Vec<_>) = files.into_iter().partition(|p| soundboard::is_audio_file(p));
        let mut board = self.board.borrow_mut();
        let mut failed = Vec::new();
        if !sounds.is_empty() {
            failed = board.add_files(sounds);
            board.set_page(soundboard::PAGE_ALL.into());
        }
        for folder in folders {
            board.import_folder(folder);
        }
        drop(board);
        if !others.is_empty() {
            notify::show(
                "Not a sound",
                "Only sound files (WAV, MP3, OGG, FLAC, M4A, AAC) and folders can be added to the soundboard.",
                "drop-skipped",
                None,
            );
        }
        if !failed.is_empty() {
            notify::show(
                "Some sounds were not copied",
                &format!("{} could not be copied into the app's Sounds folder, so those tiles play the original file.", failed.join(", ")),
                "copy-failed",
                None,
            );
        }
        self.set_drop_hover(false);
        self.sync_soundboard();
    }

    fn set_drop_hover(&self, on: bool) {
        self.main.global::<Soundboard>().set_drop_hover(on);
        self.widget.set_drop_hover(on);
    }

    fn tick_soundboard(&self, visible: bool) {
        self.add_dropped();
        let finished = self.effect_rx.borrow().as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(result) = finished {
            self.effect_rx.borrow_mut().take();
            self.board.borrow_mut().effect_installed = mic_effect::is_installed();
            self.refresh_effect_note(result.err());
            self.board.borrow_mut().dirty = true;
        }
        {
            let enabled = self.board.borrow().s.enabled;
            self.backend.borrow_mut().keep_devices_fresh = enabled;
            let devices = self.backend.borrow().devices.clone();
            self.board.borrow_mut().tick(&devices);
        }
        self.sync_sound_keys();
        if visible && self.main.get_active_tab() == 3 {
            let (mic, out) = audio_core::soundboard::peaks();
            let g = self.main.global::<Soundboard>();
            g.set_mic_peak(mic);
            g.set_out_peak(out);
            g.set_running(audio_core::soundboard::is_running());
        }
        if self.board.borrow().dirty {
            self.sync_soundboard();
        }
        let window = self.widget.window();
        if window.is_visible() {
            platform::keep_floating_tool(window);
            self.auto_hide_widget();
            self.keep_widget_on_screen();
            let (x, y) = self.widget_open_position();
            // While shrunk the button is wherever the window is (it may have been dragged).
            let button = match self.widget_shrunk.get() {
                Some(corner) => Some((window.position(), corner)),
                None => self.widget_button.get(),
            };
            let mut board = self.board.borrow_mut();
            board.set_widget_position(x, y);
            board.set_widget_button(button.map(|(p, (r, b))| (p.x, p.y, r, b)));
            self.widget.set_running(audio_core::soundboard::is_running());
        }
    }

    /// Size the widget has when open, in physical pixels.
    fn widget_open_size(&self) -> (i32, i32) {
        let scale = self.widget.window().scale_factor();
        let w = &self.widget;
        ((w.get_full_width() * scale).round() as i32, (w.get_full_height() * scale).round() as i32)
    }

    /// Where the open widget's top-left corner is (or would be, while shrunk).
    fn widget_open_position(&self) -> (i32, i32) {
        let window = self.widget.window();
        let p = window.position();
        let Some((right, bottom)) = self.widget_shrunk.get() else { return (p.x, p.y) };
        let handle = (self.widget.get_handle() * window.scale_factor()).round() as i32;
        let (w, h) = self.widget_open_size();
        (if right { p.x + handle - w } else { p.x }, if bottom { p.y + handle - h } else { p.y })
    }

    /// Pulls the open widget back inside the screen when it grew past an edge
    /// (more sounds, wider tiles, the settings rows) or was left partly off it.
    /// Not while the mouse button is held, so dragging it is never fought.
    fn keep_widget_on_screen(&self) {
        if self.widget_shrunk.get().is_some() || platform::left_button_down() {
            return;
        }
        let window = self.widget.window();
        let p = window.position();
        let (w, h) = self.widget_open_size();
        let (x, y) = platform::fit_on_screen(p.x, p.y, w, h);
        if (x, y) != (p.x, p.y) {
            window.set_position(PhysicalPosition::new(x, y));
        }
    }

    /// Opens the widget from its button (a click on it, or auto-shrink was
    /// turned off). The button's spot is remembered for when it shrinks again.
    fn expand_widget(&self) {
        let Some(corner) = self.widget_shrunk.get() else { return };
        let window = self.widget.window();
        let (x, y) = self.widget_open_position();
        let (w, h) = self.widget_open_size();
        let (x, y) = platform::fit_on_screen(x, y, w, h);
        self.widget_button.set(Some((window.position(), corner)));
        self.widget_shrunk.set(None);
        self.widget_left_at.set(None);
        self.widget.set_collapsed(false);
        window.set_position(PhysicalPosition::new(x, y));
        window.set_size(slint::PhysicalSize::new(w as u32, h as u32));
    }

    /// Shrinks the widget to its button a moment after the mouse leaves. The
    /// button goes back where it was, or (after the open widget was dragged)
    /// into the widget's corner nearest the screen edge.
    fn auto_hide_widget(&self) {
        let auto = self.board.borrow().s.widget.auto_hide && !self.widget.get_tuning();
        let window = self.widget.window();
        let over = platform::cursor_over(window, 2);
        let now = std::time::Instant::now();
        if over {
            self.widget_left_at.set(None);
        } else if self.widget_left_at.get().is_none() {
            self.widget_left_at.set(Some(now));
        }
        let shrunk = self.widget_shrunk.get().is_some();
        let away_long = self.widget_left_at.get().is_some_and(|t| now.duration_since(t) > Duration::from_millis(1200));
        if shrunk && !auto {
            self.expand_widget();
        } else if !shrunk && auto && away_long {
            let handle = (self.widget.get_handle() * window.scale_factor()).round() as i32;
            let (position, corner) = self.widget_button.get().unwrap_or_else(|| {
                let p = window.position();
                let (w, h) = self.widget_open_size();
                let work = platform::work_area_of(window);
                let right = p.x + w / 2 > (work.left + work.right) / 2;
                let bottom = p.y + h / 2 > (work.top + work.bottom) / 2;
                let x = if right { p.x + w - handle } else { p.x };
                let y = if bottom { p.y + h - handle } else { p.y };
                (PhysicalPosition::new(x, y), (right, bottom))
            });
            self.widget_shrunk.set(Some(corner));
            self.widget.set_collapsed(true);
            window.set_position(position);
            window.set_size(slint::PhysicalSize::new(handle as u32, handle as u32));
        }
    }

    fn quit(&self) {
        self.remember_geometry();
        self.board.borrow_mut().shutdown();
        self.backend.borrow_mut().shutdown();
        self.tray.borrow_mut().take();
        self.update_win.hide().ok();
        self.widget.hide().ok();
        self.mini.hide().ok();
        self.main.hide().ok();
        let _ = slint::quit_event_loop();
    }
}

/// Runs `f` on the backend, then refreshes the UI if anything changed.
fn with_backend(app: &Rc<App>, f: impl FnOnce(&mut Backend)) {
    f(&mut app.backend.borrow_mut());
    app.after_change();
}

fn wire_callbacks(app: &Rc<App>) {
    let m = &app.main;
    let weak = Rc::downgrade(app);
    macro_rules! on {
        ($setter:ident, |$app:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
            let weak = weak.clone();
            m.$setter(move |$($arg: $ty),*| {
                if let Some($app) = weak.upgrade() {
                    $body;
                }
            });
        }};
    }

    on!(on_start_drag, |a| platform::start_drag(&a.main));
    on!(on_start_resize, |a| platform::start_resize(&a.main));
    on!(on_minimize, |a| a.main.window().set_minimized(true));
    on!(on_toggle_maximize, |a| {
        let w = a.main.window();
        let maximized = !w.is_maximized();
        w.set_maximized(maximized);
        a.main.set_maximized_state(maximized);
    });
    on!(on_hide_to_tray, |a| a.hide_main());
    on!(on_cycle_material, |a| {
        let next = {
            let b = a.backend.borrow();
            let i = MATERIALS.iter().position(|m| *m == b.s.appearance_material).unwrap_or(0);
            MATERIALS[(i + 1) % MATERIALS.len()]
        };
        a.backend.borrow_mut().set_material(next);
        a.apply_material();
    });

    on!(on_volume_moved, |a, v: f32| with_backend(&a, |b| b.set_volume(v as f64)));
    on!(on_apply_boost, |a, v: f32| with_backend(&a, |b| b.apply_boost_level(v as f64)));
    on!(on_toggle_engine, |a| with_backend(&a, |b| b.toggle_engine()));
    on!(on_super_boost_toggled, |a, v: bool| with_backend(&a, |b| b.set_super_boost(v)));
    on!(on_limiter_toggled, |a, v: bool| with_backend(&a, |b| b.set_limiter(v)));
    on!(on_bass_moved, |a, v: f32| with_backend(&a, |b| b.set_bass_boost(v as f64)));

    on!(on_refresh_sessions, |a| with_backend(&a, |b| b.refresh_sessions()));
    on!(on_set_session_volume, |a, pid: i32, v: f32| with_backend(&a, |b| b.set_session_volume(pid as u32, v as f64)));
    on!(on_set_session_mute, |a, pid: i32, mute: bool| with_backend(&a, |b| b.set_session_mute(pid as u32, mute)));

    on!(on_set_direct_mode, |a, v: bool| with_backend(&a, |b| b.set_direct_mode(v)));
    on!(on_playback_selected, |a, i: i32| {
        let id = a.ids.borrow().playback.get(i as usize).cloned().unwrap_or_default();
        with_backend(&a, |b| b.set_out_device(id));
    });
    on!(on_source_selected, |a, i: i32| {
        let id = a.ids.borrow().source.get(i as usize).cloned().unwrap_or_default();
        with_backend(&a, |b| b.set_source_device(id));
    });
    on!(on_input_selected, |a, i: i32| {
        let id = a.ids.borrow().input.get(i as usize).cloned().unwrap_or_default();
        with_backend(&a, |b| b.set_in_device(id));
    });
    on!(on_refresh_devices, |a| with_backend(&a, |b| {
        b.refresh_devices();
        b.ui_dirty = true;
    }));
    on!(on_master_moved, |a, v: f32| with_backend(&a, |b| b.set_master_volume(v as f64)));
    on!(on_autostart_toggled, |a, v: bool| with_backend(&a, |b| b.set_autostart(v)));
    on!(on_hotkeys_toggled, |a, v: bool| with_backend(&a, |b| b.set_hotkeys_enabled(v)));
    on!(on_tray_msg_toggled, |a, v: bool| with_backend(&a, |b| b.set_show_tray_msg(v)));
    on!(on_open_volume_mixer, |_a| platform::open_shell("ms-settings:apps-volume"));
    on!(on_open_mini, |a| a.toggle_mini());
    on!(on_quit, |a| a.quit());

    on!(on_auto_install_toggled, |a, v: bool| {
        a.updater.borrow_mut().set_auto_install(v);
        a.sync_updates();
    });
    on!(on_auto_check_toggled, |a, v: bool| {
        a.updater.borrow_mut().set_automatic(v);
        a.sync_updates();
    });
    on!(on_notify_selected, |a, i: i32| {
        let mode = ["quiet", "toast", "notify", "dialog"].get(i as usize).copied().unwrap_or("notify");
        a.updater.borrow_mut().set_notification_mode(mode);
        a.sync_updates();
    });
    on!(on_check_updates, |a| {
        a.updater.borrow_mut().check();
        a.sync_updates();
    });
    on!(on_open_update_details, |a| a.show_update_window(false));
    on!(on_open_releases, |_a| platform::open_shell(updater::RELEASES_PAGE));

    let win = &app.update_win;
    macro_rules! on_update {
        ($setter:ident, |$app:ident| $body:expr) => {{
            let weak = weak.clone();
            win.$setter(move || {
                if let Some($app) = weak.upgrade() {
                    $body;
                }
            });
        }};
    }
    on_update!(on_primary, |a| {
        let state = a.updater.borrow().state;
        match state {
            UpdateState::Available => {
                a.install_after_download.set(true);
                a.updater.borrow_mut().download();
            }
            UpdateState::Ready => a.updater.borrow_mut().install(),
            _ => a.updater.borrow_mut().check(),
        }
        a.sync_updates();
    });
    on_update!(on_later, |a| {
        a.updater.borrow_mut().remind_later();
        a.update_win.hide().ok();
    });
    on_update!(on_dismiss, |a| {
        let busy = matches!(a.updater.borrow().state, UpdateState::Downloading | UpdateState::Installing);
        if !busy && a.updater.borrow().state == UpdateState::Available {
            a.updater.borrow_mut().dismiss();
        }
        a.update_win.hide().ok();
    });
    on_update!(on_open_releases, |_a| platform::open_shell(updater::RELEASES_PAGE));
    on_update!(on_start_drag, |a| platform::start_drag(&a.update_win));

    // ----- Soundboard ---------------------------------------------------------
    let g = app.main.global::<Soundboard>();
    macro_rules! on_board {
        ($setter:ident, |$app:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
            let weak = weak.clone();
            g.$setter(move |$($arg: $ty),*| {
                if let Some($app) = weak.upgrade() {
                    $body;
                    $app.sync_soundboard();
                }
            });
        }};
    }
    on_board!(on_toggled, |a, on: bool| a.board.borrow_mut().set_enabled(on));
    on_board!(on_mic_selected, |a, i: i32| {
        let id = a.board_ids.borrow().0.get(i as usize).cloned().unwrap_or_default();
        a.board.borrow_mut().set_mic_device(id)
    });
    on_board!(on_output_selected, |a, i: i32| {
        let id = a.board_ids.borrow().1.get(i as usize).cloned().unwrap_or_default();
        a.board.borrow_mut().set_output_device(id)
    });
    on_board!(on_mic_enabled_toggled, |a, on: bool| a.board.borrow_mut().set_mic_enabled(on));
    on_board!(on_monitor_toggled, |a, on: bool| a.board.borrow_mut().set_monitor(on));
    on_board!(on_mic_gain_moved, |a, v: f32| a.board.borrow_mut().set_mic_gain(v));
    on_board!(on_sounds_gain_moved, |a, v: f32| a.board.borrow_mut().set_sounds_gain(v));
    on_board!(on_stop_all, |a| a.board.borrow_mut().stop_all());
    on_board!(on_install_effect, |a| a.change_effect("install"));
    on_board!(on_remove_effect, |a| a.change_effect("remove"));
    on_board!(on_play, |a, id: i32| a.board.borrow_mut().toggle(id as u64));
    on_board!(on_remove, |a, id: i32| {
        a.selected.set(None);
        a.board.borrow_mut().remove(id as u64)
    });
    on_board!(on_edit, |a, id: i32| {
        a.selected.set(Some(id as u64));
        a.board.borrow_mut().dirty = true
    });
    on_board!(on_close_editor, |a| {
        a.selected.set(None);
        a.board.borrow_mut().cancel_capture()
    });
    on_board!(on_rename, |a, id: i32, name: SharedString| a.board.borrow_mut().rename(id as u64, &name));
    on_board!(on_pick_image, |a, id: i32| {
        let picked = rfd::FileDialog::new()
            .set_title("Pick a picture for this tile")
            .add_filter("Pictures", &soundboard::IMAGE_EXTENSIONS)
            .set_parent(&a.main.window().window_handle())
            .pick_file();
        if picked.is_some() {
            a.board.borrow_mut().set_image(id as u64, picked);
        }
    });
    on_board!(on_loop_toggled, |a, id: i32, on: bool| a.board.borrow_mut().set_looping(id as u64, on));
    on_board!(on_clear_image, |a, id: i32| a.board.borrow_mut().set_image(id as u64, None));
    on_board!(on_page_selected, |a, i: i32| {
        let page = a.page_ids.borrow().get(i as usize).cloned().unwrap_or_default();
        a.board.borrow_mut().set_page(page)
    });
    on_board!(on_import_folder, |a| {
        let picked = rfd::FileDialog::new()
            .set_title("Import a folder of sounds")
            .set_parent(&a.main.window().window_handle())
            .pick_folder();
        if let Some(folder) = picked {
            a.board.borrow_mut().import_folder(folder);
        }
    });
    on_board!(on_open_folder, |a| {
        let folder = a.board.borrow().s.page.clone();
        if !folder.is_empty() {
            platform::open_shell(&folder);
        }
    });
    on_board!(on_remove_folder, |a| {
        let folder = a.board.borrow().s.page.clone();
        a.board.borrow_mut().remove_folder(&folder)
    });
    on_board!(on_widget_toggled, |a, on: bool| a.board.borrow_mut().set_widget_visible(on));
    on_board!(on_volume_moved, |a, id: i32, v: f32| a.board.borrow_mut().set_volume(id as u64, v));
    on_board!(on_set_key, |a, id: i32| {
        a.capture_error.borrow_mut().clear();
        a.board.borrow_mut().begin_capture(id as u64);
        a.sync_sound_keys();
    });
    on_board!(on_cancel_key, |a| {
        a.capture_error.borrow_mut().clear();
        a.board.borrow_mut().cancel_capture()
    });
    on_board!(on_key_captured, |a, text: SharedString, ctrl: bool, alt: bool, shift: bool, win: bool| {
        // Modifier keys alone arrive first; wait for the real key.
        let is_modifier = matches!(text.as_str(), "\u{10}" | "\u{11}" | "\u{12}" | "\u{13}" | "\u{14}" | "\u{15}" | "\u{16}" | "\u{17}" | "\u{18}" | "");
        if !is_modifier {
            let result = a.board.borrow_mut().capture_key(&text, ctrl, alt, shift, win);
            *a.capture_error.borrow_mut() = result.err().unwrap_or_default();
        }
    });
    on_board!(on_add_sounds, |a| {
        let picked = rfd::FileDialog::new()
            .set_title("Add sounds to the soundboard")
            .add_filter("Audio files", &soundboard::AUDIO_EXTENSIONS)
            .set_parent(&a.main.window().window_handle())
            .pick_files();
        if let Some(files) = picked {
            let failed = a.board.borrow_mut().add_files(files);
            if !failed.is_empty() {
                notify::show(
                    "Some sounds were not copied",
                    &format!(
                        "{} could not be copied into the app's Sounds folder, so those tiles play the original file.",
                        failed.join(", ")
                    ),
                    "copy-failed",
                    None,
                );
            }
        }
    });

    // ----- Desktop widget ---------------------------------------------------------
    let widget = &app.widget;
    macro_rules! on_widget {
        ($setter:ident, |$app:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
            let weak = weak.clone();
            widget.$setter(move |$($arg: $ty),*| {
                if let Some($app) = weak.upgrade() {
                    $body;
                    $app.sync_soundboard();
                }
            });
        }};
    }
    on_widget!(on_play, |a, id: i32| a.board.borrow_mut().toggle(id as u64));
    on_widget!(on_stop_all, |a| a.board.borrow_mut().stop_all());
    on_widget!(on_toggled, |a, on: bool| a.board.borrow_mut().set_enabled(on));
    on_widget!(on_page_step, |a, step: i32| {
        let ids = a.page_ids.borrow().clone();
        let mut board = a.board.borrow_mut();
        let current = board.page_index(&board.s.widget.page.clone()) as i32;
        let next = (current + step).rem_euclid(ids.len().max(1) as i32) as usize;
        board.set_widget_page(ids.get(next).cloned().unwrap_or_default())
    });
    on_widget!(on_columns_step, |a, step: i32| a.board.borrow_mut().change_widget_columns(step));
    on_widget!(on_tile_step, |a, step: i32| a.board.borrow_mut().change_widget_tile(step));
    on_widget!(on_auto_hide_toggled, |a, on: bool| a.board.borrow_mut().set_widget_auto_hide(on));
    on_widget!(on_pin_toggled, |a, on: bool| a.board.borrow_mut().set_widget_pinned(on));
    on_widget!(on_open_main, |a| {
        a.main.set_active_tab(3);
        a.show_main()
    });
    on_widget!(on_close_widget, |a| a.board.borrow_mut().set_widget_visible(false));
    on_widget!(on_start_drag, |a| {
        // Dragging the open widget gives the button a new home: its corner.
        if a.widget_shrunk.get().is_none() {
            a.widget_button.set(None);
        }
        platform::start_drag(&a.widget)
    });
    on_widget!(on_expand, |a| a.expand_widget());

    {
        let weak = weak.clone();
        m.window().on_close_requested(move || {
            if let Some(a) = weak.upgrade() {
                a.hide_main();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    let mini = &app.mini;
    macro_rules! on_mini {
        ($setter:ident, |$app:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
            let weak = weak.clone();
            mini.$setter(move |$($arg: $ty),*| {
                if let Some($app) = weak.upgrade() {
                    $body;
                }
            });
        }};
    }
    on_mini!(on_volume_moved, |a, v: f32| with_backend(&a, |b| b.set_volume(v as f64)));
    on_mini!(on_apply_boost, |a, v: f32| with_backend(&a, |b| b.apply_boost_level(v as f64)));
    on_mini!(on_toggle_engine, |a| with_backend(&a, |b| b.toggle_engine()));
    on_mini!(on_open_main, |a| a.show_main());
    on_mini!(on_close_popup, |a| { a.mini.hide().ok(); });
}

/// Collects files and folders dragged onto a window (the main window also
/// switches to the Soundboard tab while something is dragged over it).
fn watch_file_drops(app: &Rc<App>, window: &slint::Window, is_main: bool) {
    use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
    let weak = Rc::downgrade(app);
    window.on_winit_window_event(move |_, event| {
        let Some(a) = weak.upgrade() else { return EventResult::Propagate };
        match event {
            WindowEvent::HoveredFile(_) => {
                if is_main {
                    a.main.set_active_tab(3);
                }
                a.set_drop_hover(true);
            }
            WindowEvent::HoveredFileCancelled => a.set_drop_hover(false),
            WindowEvent::DroppedFile(path) => a.dropped.borrow_mut().push(path.clone()),
            _ => return EventResult::Propagate,
        }
        EventResult::PreventDefault
    });
}

fn main() -> Result<(), slint::PlatformError> {
    // The administrator copy that sets up or removes the mic effect.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--mic-effect") {
        std::process::exit(mic_effect::elevated_main(&args[2..]));
    }
    let start_minimized = std::env::args().any(|a| a == "--minimized");

    // Only one copy may run: a second launch asks the first to show itself.
    let first = platform::claim_single_instance(start_minimized, || {
        if let Some(weak) = MAIN_WEAK.lock().ok().and_then(|g| g.clone()) {
            let _ = weak.upgrade_in_event_loop(|main| main.invoke_open_main_request());
        }
    });
    if !first {
        return Ok(());
    }

    notify::register_app_id();
    let main = MainWindow::new()?;
    let mini = MiniWindow::new()?;
    let update_win = UpdateWindow::new()?;
    let widget = SoundboardWidget::new()?;
    let main_tiles = Rc::new(VecModel::<SoundItem>::default());
    let widget_tiles = Rc::new(VecModel::<SoundItem>::default());
    main.global::<Soundboard>().set_sounds(ModelRc::from(main_tiles.clone()));
    widget.set_tiles(ModelRc::from(widget_tiles.clone()));
    let app_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_default();
    let (toast_tx, toast_rx) = channel();
    if let Ok(mut g) = MAIN_WEAK.lock() {
        *g = Some(main.as_weak());
    }

    let hotkeys = GlobalHotKeyManager::new().ok();
    let hotkey_ids = App::hotkey_list().map(|k| k.id());
    let app = Rc::new(App {
        main,
        mini,
        backend: RefCell::new(Backend::new()),
        ids: RefCell::default(),
        main_prepared: RefCell::new(false),
        hotkeys,
        hotkey_ids,
        hotkeys_registered: RefCell::new(false),
        tray: RefCell::new(None),
        update_win,
        updater: RefCell::new(Updater::new(&app_dir)),
        install_after_download: Cell::new(false),
        toast_tx,
        toast_rx,
        board: RefCell::new(soundboard::Soundboard::new(&app_dir)),
        sound_keys: RefCell::new(Vec::new()),
        board_ids: RefCell::default(),
        capture_error: RefCell::new(String::new()),
        last_sound_key: Cell::new((0, std::time::Instant::now())),
        effect_rx: RefCell::new(None),
        effect_note: RefCell::new(String::new()),
        widget,
        main_tiles,
        widget_tiles,
        page_ids: RefCell::default(),
        selected: Cell::new(None),
        widget_shrunk: Cell::new(None),
        widget_left_at: Cell::new(None),
        widget_button: Cell::new(None),
        dropped: RefCell::new(Vec::new()),
    });
    app.board.borrow_mut().effect_installed = mic_effect::is_installed();
    app.refresh_effect_note(None);
    wire_callbacks(&app);
    watch_file_drops(&app, app.main.window(), true);
    watch_file_drops(&app, app.widget.window(), false);
    {
        let weak = Rc::downgrade(&app);
        app.main.on_open_main_request(move || {
            if let Some(a) = weak.upgrade() {
                a.show_main();
            }
        });
    }

    *app.tray.borrow_mut() = tray::Tray::new();
    app.sync_all();
    app.updater.borrow_mut().start();
    app.sync_updates();

    // ~30 fps meter refresh, plus tray / hotkey events. Slower while hidden.
    let meter_timer = slint::Timer::default();
    {
        let weak = Rc::downgrade(&app);
        meter_timer.start(slint::TimerMode::Repeated, Duration::from_millis(33), move || {
            let Some(a) = weak.upgrade() else { return };
            let visible = a.main.window().is_visible() && !a.main.window().is_minimized()
                || a.mini.window().is_visible();
            a.backend.borrow_mut().poll_meters();
            if visible {
                a.sync_meters();
            }
            a.after_change();
            a.handle_update_events();

            while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
                if event.state != HotKeyState::Pressed {
                    continue;
                }
                match a.hotkey_ids.iter().position(|id| *id == event.id) {
                    Some(0) => with_backend(&a, |b| b.step_volume(5.0)),
                    Some(1) => with_backend(&a, |b| b.step_volume(-5.0)),
                    Some(2) => with_backend(&a, |b| b.toggle_engine()),
                    _ => a.sound_key_pressed(event.id),
                }
            }
            a.tick_soundboard(visible);
            let actions = a.tray.borrow().as_ref().map(tray::Tray::poll).unwrap_or_default();
            for action in actions {
                match action {
                    tray::Action::TogglePopup => a.toggle_mini(),
                    tray::Action::OpenMain => a.show_main(),
                    tray::Action::ToggleBoost => with_backend(&a, |b| b.toggle_engine()),
                    tray::Action::ShowMenu => {
                        if let Some(t) = a.tray.borrow().as_ref() {
                            t.show_menu();
                        }
                    }
                    tray::Action::ToggleWidget => {
                        let on = !a.board.borrow().s.widget.visible;
                        a.board.borrow_mut().set_widget_visible(on);
                        a.sync_soundboard();
                    }
                    tray::Action::Quit => a.quit(),
                }
            }
        });
    }

    let session_timer = slint::Timer::default();
    {
        let weak = Rc::downgrade(&app);
        session_timer.start(slint::TimerMode::Repeated, Duration::from_millis(1200), move || {
            let Some(a) = weak.upgrade() else { return };
            let visible = a.main.window().is_visible() && !a.main.window().is_minimized();
            with_backend(&a, |b| b.poll_sessions(visible));
        });
    }

    if !start_minimized || app.tray.borrow().is_none() {
        app.show_main();
    }
    slint::run_event_loop_until_quit()?;
    drop(meter_timer);
    drop(session_timer);
    app.board.borrow_mut().shutdown();
    app.backend.borrow_mut().shutdown();
    Ok(())
}
