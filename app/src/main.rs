// Super Booster: native Rust + Slint (GPU-rendered) front end for the audio_core engine.
#![windows_subsystem = "windows"]

mod backend;
mod devices;
mod platform;
mod route;
mod settings;
mod tray;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, PhysicalPosition, SharedString, VecModel};

use backend::Backend;
use devices::DIGITAL_SOURCE;
use settings::MATERIALS;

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

    fn quit(&self) {
        self.remember_geometry();
        self.backend.borrow_mut().shutdown();
        self.tray.borrow_mut().take();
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

    on!(on_start_drag, |a| platform::start_drag(a.main.window()));
    on!(on_start_resize, |a| platform::start_resize(a.main.window()));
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

fn main() -> Result<(), slint::PlatformError> {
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

    let main = MainWindow::new()?;
    let mini = MiniWindow::new()?;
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
    });
    wire_callbacks(&app);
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

            while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
                if event.state != HotKeyState::Pressed {
                    continue;
                }
                match a.hotkey_ids.iter().position(|id| *id == event.id) {
                    Some(0) => with_backend(&a, |b| b.step_volume(5.0)),
                    Some(1) => with_backend(&a, |b| b.step_volume(-5.0)),
                    Some(2) => with_backend(&a, |b| b.toggle_engine()),
                    _ => {}
                }
            }
            let actions = a.tray.borrow().as_ref().map(tray::Tray::poll).unwrap_or_default();
            for action in actions {
                match action {
                    tray::Action::TogglePopup => a.toggle_mini(),
                    tray::Action::OpenMain => a.show_main(),
                    tray::Action::ToggleBoost => with_backend(&a, |b| b.toggle_engine()),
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
    app.backend.borrow_mut().shutdown();
    Ok(())
}
