//! Win32 glue: window handle, dragging, backdrop material, autostart,
//! single instance, and opening shell links.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY,
    MonitorFromWindow,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowLongPtrW, GetWindowRect, IsIconic, LoadImageW, SetWindowLongPtrW, GWL_EXSTYLE, SW_HIDE, SW_RESTORE,
    SW_SHOWNOACTIVATE, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, PostMessageW, SendMessageW, SetForegroundWindow, ShowWindow, HTBOTTOMRIGHT,
    HTCAPTION, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, SW_SHOWNORMAL, WM_NCLBUTTONDOWN, WM_SETICON,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APP_REG_NAME: PCWSTR = w!("SuperBoosterAudio");

pub fn hwnd(window: &slint::Window) -> Option<HWND> {
    let handle = window.window_handle();
    let raw = handle.window_handle().ok()?.as_raw();
    match raw {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

fn begin_nc_drag(window: &slint::Window, hit: u32) {
    if let Some(h) = hwnd(window) {
        unsafe {
            let _ = ReleaseCapture();
            let _ = PostMessageW(h, WM_NCLBUTTONDOWN, WPARAM(hit as usize), LPARAM(0));
        }
    }
}

/// Windows' move/size loop swallows the mouse-up, so Slint would keep the
/// pressed title bar grabbed and send every later click to it. Tell Slint the
/// button went up (off-window, so no click fires) on the next loop turn.
fn release_pointer_soon<C: slint::ComponentHandle + 'static>(component: &C) {
    let weak = component.as_weak();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        if let Some(c) = weak.upgrade() {
            let position = slint::LogicalPosition::new(-10_000.0, -10_000.0);
            let window = c.window();
            window.dispatch_event(slint::platform::WindowEvent::PointerReleased {
                position,
                button: slint::platform::PointerEventButton::Left,
            });
            window.dispatch_event(slint::platform::WindowEvent::PointerExited);
        }
    });
}

/// Hands the drag to Windows so moving gets Aero Snap and stays smooth.
pub fn start_drag<C: slint::ComponentHandle + 'static>(component: &C) {
    begin_nc_drag(component.window(), HTCAPTION);
    release_pointer_soon(component);
}

pub fn start_resize<C: slint::ComponentHandle + 'static>(component: &C) {
    begin_nc_drag(component.window(), HTBOTTOMRIGHT);
    release_pointer_soon(component);
}

/// Uses the icon embedded in the executable for the window and taskbar.
pub fn set_window_icon(window: &slint::Window) {
    let Some(h) = hwnd(window) else { return };
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        for (kind, size) in [(ICON_BIG, 32), (ICON_SMALL, 16)] {
            if let Ok(icon) = LoadImageW(module, PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTSIZE) {
                SendMessageW(h, WM_SETICON, WPARAM(kind as usize), LPARAM(icon.0 as isize));
            }
        }
    }
}

/// Applies the Windows compositor backdrop. Returns false when the material is
/// not supported, so the UI can draw an opaque tint instead.
pub fn apply_material(window: &slint::Window, material: &str) -> bool {
    let handle = window.window_handle();
    let _ = window_vibrancy::clear_acrylic(&handle);
    let _ = window_vibrancy::clear_mica(&handle);
    let _ = window_vibrancy::clear_tabbed(&handle);
    let applied = match material {
        "acrylic" => window_vibrancy::apply_acrylic(&handle, Some((12, 18, 32, 140))).is_ok(),
        "mica" => window_vibrancy::apply_mica(&handle, Some(true)).is_ok(),
        "tabbed" => window_vibrancy::apply_tabbed(&handle, Some(true)).is_ok(),
        _ => false,
    };
    if let Some(h) = hwnd(window) {
        unsafe {
            let dark: i32 = 1;
            let _ = DwmSetWindowAttribute(h, DWMWINDOWATTRIBUTE(20), &dark as *const _ as _, 4);
            let round: i32 = 2; // DWMWCP_ROUND
            let _ = DwmSetWindowAttribute(h, DWMWINDOWATTRIBUTE(33), &round as *const _ as _, 4);
        }
    }
    applied
}

pub fn bring_to_front(window: &slint::Window) {
    if let Some(h) = hwnd(window) {
        unsafe {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            let _ = SetForegroundWindow(h);
        }
    }
}

pub fn open_shell(target: &str) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(target), None, None, SW_SHOWNORMAL);
    }
}

/// Whether a point (physical pixels) is on any connected monitor.
pub fn on_screen(x: i32, y: i32) -> bool {
    unsafe { !MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL).is_invalid() }
}

/// Work area of the main monitor (physical pixels).
pub fn primary_work_area() -> RECT {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        info.rcWork
    }
}

/// Whether the mouse pointer is over the window (or within `margin` pixels of it).
pub fn cursor_over(window: &slint::Window, margin: i32) -> bool {
    let Some(h) = hwnd(window) else { return false };
    unsafe {
        let mut rect = RECT::default();
        let mut pt = POINT::default();
        if GetWindowRect(h, &mut rect).is_err() || GetCursorPos(&mut pt).is_err() {
            return false;
        }
        pt.x >= rect.left - margin && pt.x < rect.right + margin && pt.y >= rect.top - margin && pt.y < rect.bottom + margin
    }
}

/// Work area of the monitor nearest a point (physical pixels).
pub fn work_area_at(x: i32, y: i32) -> RECT {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        info.rcWork
    }
}

/// Moves a `w` x `h` rectangle at (x, y) the least needed to fit inside the
/// work area of the monitor nearest its centre. Too big to fit: its top-left
/// corner stays visible.
pub fn fit_on_screen(x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    let work = work_area_at(x + w / 2, y + h / 2);
    let fit = |pos: i32, size: i32, low: i32, high: i32| pos.min(high - size).max(low);
    (fit(x, w, work.left, work.right), fit(y, h, work.top, work.bottom))
}

/// Whether the left mouse button is held (for example while dragging a window).
pub fn left_button_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 }
}

/// Work area of the monitor showing most of the window (physical pixels).
pub fn work_area_of(window: &slint::Window) -> RECT {
    let Some(h) = hwnd(window) else { return primary_work_area() };
    unsafe {
        let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        info.rcWork
    }
}

/// Makes a window float like a tool palette: clicking it never takes the
/// keyboard away from the game or call app in front, and it has no taskbar
/// button. Cheap when the styles are already set, so it can run every tick
/// (winit rewrites the extended styles when, for example, always-on-top changes).
pub fn keep_floating_tool(window: &slint::Window) {
    let Some(h) = hwnd(window) else { return };
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let want = (style | (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) as isize) & !(WS_EX_APPWINDOW.0 as isize);
        if style == want {
            return;
        }
        // The taskbar only notices the change while the window is hidden.
        let _ = ShowWindow(h, SW_HIDE);
        SetWindowLongPtrW(h, GWL_EXSTYLE, want);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
    }
}

/// Cursor position and the work area of the monitor under it (physical pixels).
pub fn cursor_and_work_area() -> (POINT, RECT) {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        (pt, info.rcWork)
    }
}

fn run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
    let mut key = HKEY::default();
    unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, access, &mut key).is_ok().then_some(key) }
}

pub fn autostart_enabled() -> bool {
    let Some(key) = run_key(KEY_QUERY_VALUE) else { return false };
    unsafe {
        let exists = RegQueryValueExW(key, APP_REG_NAME, None, None, None, None).is_ok();
        let _ = RegCloseKey(key);
        exists
    }
}

/// The startup command for this copy of the app.
fn autostart_command() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    format!("\"{}\" --minimized", exe.display())
}

/// When start-with-Windows is on but the entry starts another copy (such as
/// an earlier installed version), points it at this one: the copy the user
/// opens is the one that should start with Windows.
pub fn claim_autostart() {
    let Some(key) = run_key(KEY_QUERY_VALUE) else { return };
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let current = unsafe {
        let ok = RegQueryValueExW(key, APP_REG_NAME, None, None, Some(buf.as_mut_ptr() as *mut u8), Some(&mut size)).is_ok();
        let _ = RegCloseKey(key);
        if !ok {
            return;
        }
        String::from_utf16_lossy(&buf[..(size as usize / 2)]).trim_end_matches('\0').to_owned()
    };
    if !current.eq_ignore_ascii_case(&autostart_command()) {
        set_autostart(true);
    }
}

pub fn set_autostart(enabled: bool) {
    let Some(key) = run_key(KEY_SET_VALUE) else { return };
    unsafe {
        if enabled {
            let cmd = autostart_command();
            let wide: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let _ = RegSetValueExW(key, APP_REG_NAME, 0, REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(key, APP_REG_NAME);
        }
        let _ = RegCloseKey(key);
    }
}

fn instance_names() -> (HSTRING, HSTRING) {
    let user = std::env::var("USERNAME").unwrap_or_default();
    (
        HSTRING::from(format!("Local\\SuperBoosterAudio-{user}")),
        HSTRING::from(format!("Local\\SuperBoosterAudio-show-{user}")),
    )
}

/// Returns false when another copy is running (after asking it to show itself
/// unless `quiet`). Otherwise calls `on_show` whenever a later launch asks.
pub fn claim_single_instance(quiet: bool, on_show: impl Fn() + Send + 'static) -> bool {
    let (mutex_name, event_name) = instance_names();
    unsafe {
        let mutex = CreateMutexW(None, true, &mutex_name);
        if mutex.is_ok() && GetLastError() == ERROR_ALREADY_EXISTS {
            if !quiet {
                if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, &event_name) {
                    let _ = SetEvent(event);
                    let _ = CloseHandle(event);
                }
            }
            return false;
        }
        // The mutex handle lives for the whole process on purpose.
        std::mem::forget(mutex);
        if let Ok(event) = CreateEventW(None, false, false, &event_name) {
            let raw = event.0 as usize;
            std::thread::Builder::new()
                .name("sb-instance".into())
                .spawn(move || loop {
                    WaitForSingleObject(HANDLE(raw as *mut _), INFINITE);
                    on_show();
                })
                .ok();
        }
        true
    }
}
