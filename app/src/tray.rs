//! Notification-area icon and menu.

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use std::cell::Cell;
use std::time::{Duration, Instant};

use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum Action {
    TogglePopup,
    OpenMain,
    ToggleBoost,
    ToggleWidget,
    /// Show the tray menu (call [`Tray::show_menu`]).
    ShowMenu,
    Quit,
}

/// Mouse buttons on the tray icon, told apart without the crate's enum.
#[derive(Clone, Copy, PartialEq)]
enum Button {
    Left,
    Right,
}

pub struct Tray {
    icon: TrayIcon,
    open_popup: MenuItem,
    open_main: MenuItem,
    toggle: MenuItem,
    widget: MenuItem,
    quit: MenuItem,
    /// A single click waiting to see whether a second click follows.
    pending: Cell<Option<(Button, Instant)>>,
    /// The button-up that Windows sends right after a double click.
    swallow_up: Cell<Option<Button>>,
    shown_state: std::cell::Cell<Option<(bool, bool, i64)>>,
}

/// Draws the speaker icon (green with sound waves when boosting, red with an X when paused).
fn speaker_icon(active: bool) -> Icon {
    const N: usize = 32;
    const SS: usize = 4; // supersampling
    let col: [u8; 3] = if active { [46, 204, 113] } else { [231, 76, 60] };
    let mut rgba = vec![0u8; N * N * 4];
    let inside = |x: f32, y: f32| -> bool {
        // Coordinates in a 64-unit design space, like the original icon.
        let (x, y) = (x * 2.0, y * 2.0);
        let body = (12.0..=25.0).contains(&x) && (22.0..=42.0).contains(&y);
        let cone = (24.0..=40.0).contains(&x) && {
            let t = (x - 24.0) / 16.0;
            y >= 22.0 - 12.0 * t && y <= 42.0 + 12.0 * t
        };
        let waves = active && {
            let d = ((x - 32.0).powi(2) + (y - 32.0).powi(2)).sqrt();
            let in_angle = x > 34.0 && (y - 32.0).abs() < (x - 32.0) * 1.2;
            in_angle && ((10.0..=14.5).contains(&d) || (19.0..=23.5).contains(&d))
        };
        let cross = !active && (45.0..=57.0).contains(&x) && (24.0..=40.0).contains(&y) && {
            let u = (x - 45.0) / 12.0 * 16.0 + 24.0;
            (y - u).abs() < 3.2 || (y - (64.0 - u)).abs() < 3.2
        };
        body || cone || waves || cross
    };
    for py in 0..N {
        for px in 0..N {
            let mut hits = 0;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = px as f32 + (sx as f32 + 0.5) / SS as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    hits += inside(x, y) as u32;
                }
            }
            let i = (py * N + px) * 4;
            rgba[i..i + 3].copy_from_slice(&col);
            rgba[i + 3] = (hits * 255 / (SS * SS) as u32) as u8;
        }
    }
    Icon::from_rgba(rgba, N as u32, N as u32).expect("valid icon")
}

impl Tray {
    pub fn new() -> Option<Self> {
        let menu = Menu::new();
        let open_popup = MenuItem::new("Open Volume Slider", true, None);
        let open_main = MenuItem::new("Open Super Booster", true, None);
        let toggle = MenuItem::new("Start Boost", true, None);
        let widget = MenuItem::new("Soundboard Widget", true, None);
        let quit = MenuItem::new("Quit Completely", true, None);
        menu.append_items(&[&open_popup, &open_main, &toggle, &widget, &PredefinedMenuItem::separator(), &quit])
            .ok()?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            // Right-click is also used for a double click, so the menu opens from code.
            .with_menu_on_right_click(false)
            .with_tooltip("Super Booster — Paused")
            .with_icon(speaker_icon(false))
            .build()
            .ok()?;
        Some(Self {
            icon,
            open_popup,
            open_main,
            toggle,
            widget,
            quit,
            pending: Cell::new(None),
            swallow_up: Cell::new(None),
            shown_state: Default::default() })
    }

    pub fn update(&self, active: bool, starting: bool, volume: f64) {
        let key = (active, starting, volume.round() as i64);
        if self.shown_state.get() == Some(key) {
            return;
        }
        if self.shown_state.get().map(|s| s.0) != Some(active) {
            let _ = self.icon.set_icon(Some(speaker_icon(active)));
        }
        self.shown_state.set(Some(key));
        let tip = if active {
            format!("Super Booster ({}%) — Active", volume.round())
        } else if starting {
            "Super Booster — Connecting".into()
        } else {
            "Super Booster — Paused".into()
        };
        let _ = self.icon.set_tooltip(Some(tip));
        self.toggle.set_text(if active { "Pause Boost" } else if starting { "Cancel Boost" } else { "Start Boost" });
    }

    pub fn poll(&self) -> Vec<Action> {
        let mut out = Vec::new();
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            let id = event.id();
            if id == self.open_popup.id() {
                out.push(Action::TogglePopup);
            } else if id == self.open_main.id() {
                out.push(Action::OpenMain);
            } else if id == self.toggle.id() {
                out.push(Action::ToggleBoost);
            } else if id == self.widget.id() {
                out.push(Action::ToggleWidget);
            } else if id == self.quit.id() {
                out.push(Action::Quit);
            }
        }
        // Left click: volume slider. Double left click: the app.
        // Right click: the menu. Double right click: volume slider.
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            let button = |b: MouseButton| match b {
                MouseButton::Left => Some(Button::Left),
                MouseButton::Right => Some(Button::Right),
                _ => None,
            };
            // Windows does not always report double clicks on tray icons, so two
            // clicks of the same button within the double-click time count as one too.
            let double = |b: Button| match b {
                Button::Left => Action::OpenMain,
                Button::Right => Action::TogglePopup,
            };
            match event {
                TrayIconEvent::Click { button: b, button_state: MouseButtonState::Up, .. } => {
                    let Some(b) = button(b) else { continue };
                    if self.swallow_up.get() == Some(b) {
                        // The release that ends a double click already handled.
                        self.swallow_up.set(None);
                    } else if self.pending.get().is_some_and(|(p, at)| p == b && at.elapsed() < double_click_time()) {
                        self.pending.set(None);
                        out.push(double(b));
                    } else {
                        self.pending.set(Some((b, Instant::now())));
                    }
                }
                TrayIconEvent::DoubleClick { button: b, .. } => {
                    let Some(b) = button(b) else { continue };
                    // Only when the second release has not counted it already.
                    if self.pending.get().is_some_and(|(p, _)| p == b) {
                        self.pending.set(None);
                        self.swallow_up.set(Some(b));
                        out.push(double(b));
                    }
                }
                _ => {}
            }
        }
        if let Some((b, at)) = self.pending.get() {
            if at.elapsed() >= double_click_time() {
                self.pending.set(None);
                out.push(match b {
                    Button::Left => Action::TogglePopup,
                    Button::Right => Action::ShowMenu,
                });
            }
        }
        out
    }
}

impl Tray {
    /// Opens the tray menu at the icon. Returns once the menu closes.
    pub fn show_menu(&self) {
        self.icon.show_menu();
    }
}

/// How long Windows waits for a second click to count as a double click.
fn double_click_time() -> Duration {
    let ms = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() };
    Duration::from_millis(u64::from(ms.clamp(200, 900)))
}
