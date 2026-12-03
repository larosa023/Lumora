//! The window's place on the desktop: dragging and resizing the frameless
//! window, the tray icon and menu, hotkeys, notifications, start-with-Windows
//! and one-copy-at-a-time.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::ComponentHandle;

use crate::core::Core;
use crate::ctl::{post, Ctl};
use crate::{App, AppWindow};

/// Where a running Lumora Native listens for "show yourself".
const INSTANCE_PORT: u16 = 6751;

/// `true` if this is the only copy; otherwise asks the running one to show
/// itself and returns `false`.
pub fn single_instance(on_show: impl Fn() + Send + 'static) -> bool {
    // Restarted to switch renderers: the old copy is on its way out.
    if std::env::var_os("LUMORA_NATIVE_RELAUNCH").is_some() {
        for _ in 0..50 {
            if TcpListener::bind(("127.0.0.1", INSTANCE_PORT)).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    match TcpListener::bind(("127.0.0.1", INSTANCE_PORT)) {
        Ok(l) => {
            std::thread::spawn(move || {
                for s in l.incoming().flatten() {
                    let mut s = s;
                    let mut buf = [0u8; 16];
                    let n = s.read(&mut buf).unwrap_or(0);
                    if &buf[..n] == b"lumora-show" {
                        on_show();
                    }
                }
            });
            true
        }
        Err(_) => {
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", INSTANCE_PORT)) {
                let _ = s.write_all(b"lumora-show");
                false
            } else {
                // Something else has the port: run anyway.
                true
            }
        }
    }
}

/// How the window is drawn: "cpu" (the default: Slint's own renderer,
/// a few tens of MB) or "gpu" (OpenGL: smoother at high frame rates, but the
/// graphics driver alone takes 100 MB or more).
fn renderer_file() -> std::path::PathBuf {
    crate::core::config_dir().join("native-renderer")
}

pub fn renderer() -> String {
    match std::fs::read_to_string(renderer_file()).map(|s| s.trim().to_string()) {
        Ok(s) if s == "gpu" => s,
        _ => "cpu".into(),
    }
}

pub fn set_renderer(r: &str) {
    let _ = std::fs::write(renderer_file(), r);
}

/// The renderer this run started with.
static STARTED_WITH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn started_with() -> String {
    STARTED_WITH.get().cloned().unwrap_or_else(renderer)
}

/// Before the window exists: pick how it's drawn.
pub fn pick_renderer() {
    if std::env::var_os("SLINT_BACKEND").is_none() {
        let backend = if renderer() == "gpu" { "winit-femtovg" } else { "winit-software" };
        // SAFETY: nothing else runs yet.
        unsafe { std::env::set_var("SLINT_BACKEND", backend) };
    }
    let r = if std::env::var("SLINT_BACKEND").map(|b| b.contains("software")).unwrap_or(false) { "cpu" } else { "gpu" };
    let _ = STARTED_WITH.set(r.into());
}

/// Starts Lumora Native again (to switch renderers).
pub fn restart(c: &mut Ctl) {
    crate::system::overlay_close_all();
    c.core.shutdown();
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).env("LUMORA_NATIVE_RELAUNCH", "1").env_remove("SLINT_BACKEND").spawn();
    }
    std::process::exit(0);
}

/// Shows the window; if the GPU drawing can't start, switches to CPU
/// drawing and starts again.
pub fn show_or_fallback(ui: &AppWindow, core: &Core) {
    if let Err(e) = ui.show() {
        eprintln!("couldn't show the window ({e}); switching to CPU drawing");
        if std::env::var("SLINT_BACKEND").map(|b| b.contains("software")).unwrap_or(false) {
            panic!("the window can't be shown: {e}");
        }
        set_renderer("cpu");
        core.shutdown();
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .args(std::env::args().skip(1))
                .env("LUMORA_NATIVE_RELAUNCH", "1")
                .env_remove("SLINT_BACKEND")
                .spawn();
        }
        std::process::exit(0);
    }
}

pub fn show_window(c: &mut Ctl) {
    let ui = c.ui();
    if !c.window_visible {
        show_or_fallback(&ui, &c.core);
        c.window_visible = true;
        c.core.engine.set_preview(true);
        c.lt.drop_views();
        c.render_all();
    }
    ui.window().set_minimized(false);
    ui.window().with_winit_window(|w| w.focus_window());
}

/// Moving the window by its title bar. A second press soon after the first
/// is a double-click: maximize or restore instead.
pub fn drag(c: &mut Ctl) {
    thread_local!(static LAST: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) });
    let now = std::time::Instant::now();
    let double = LAST.with(|l| l.replace(Some(now))).is_some_and(|t| now.duration_since(t).as_millis() < 450);
    if double {
        LAST.with(|l| l.set(None));
        return toggle_maximize(c);
    }
    os_drag(c, 2 /* HTCAPTION */, None);
}

pub fn resize(c: &mut Ctl, dir: &str) {
    use winit::window::ResizeDirection as D;
    // Windows' hit-test codes for each edge.
    let (ht, d) = match dir {
        "n" => (12, D::North),
        "s" => (15, D::South),
        "e" => (11, D::East),
        "w" => (10, D::West),
        "se" => (17, D::SouthEast),
        "sw" => (16, D::SouthWest),
        "ne" => (14, D::NorthEast),
        _ => (13, D::NorthWest),
    };
    os_drag(c, ht, Some(d));
}

/// An edge being dragged: which, where the mouse started (screen pixels) and
/// the window's place and size then.
struct Sizing {
    dir: String,
    start: (f32, f32),
    pos: (i32, i32),
    size: (u32, u32),
}

thread_local!(static SIZING: std::cell::RefCell<Option<Sizing>> = const { std::cell::RefCell::new(None) });

/// The mouse, in screen pixels, from a point in the window.
fn screen_point(c: &Ctl, x: f32, y: f32) -> (f32, f32) {
    #[cfg(windows)]
    {
        let _ = (c, x, y);
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: a plain query.
        unsafe { GetCursorPos(&mut p) };
        return (p.x as f32, p.y as f32);
    }
    #[allow(unreachable_code)]
    let ui = c.ui();
    let w = ui.window();
    let k = w.scale_factor();
    let p = w.position();
    (p.x as f32 + x * k, p.y as f32 + y * k)
}

pub fn resize_start(c: &mut Ctl, dir: &str, x: f32, y: f32) {
    let ui = c.ui();
    let w = ui.window();
    let (p, s) = (w.position(), w.size());
    let start = screen_point(c, x, y);
    if std::env::var_os("LUMORA_NATIVE_DEBUG").is_some() {
        eprintln!("resize start {dir} at {start:?}, window {:?} {:?}", (p.x, p.y), (s.width, s.height));
    }
    SIZING.with(|z| *z.borrow_mut() = Some(Sizing { dir: dir.into(), start, pos: (p.x, p.y), size: (s.width, s.height) }));
}

pub fn resize_move(c: &mut Ctl, x: f32, y: f32) {
    let now = screen_point(c, x, y);
    let Some((dir, start, pos, size)) = SIZING.with(|z| z.borrow().as_ref().map(|s| (s.dir.clone(), s.start, s.pos, s.size))) else { return };
    let ui = c.ui();
    let w = ui.window();
    let k = w.scale_factor();
    let (min_w, min_h) = ((940.0 * k) as i32, (620.0 * k) as i32);
    let (dx, dy) = ((now.0 - start.0) as i32, (now.1 - start.1) as i32);
    let (mut l, mut t) = pos;
    let (mut r, mut b) = (pos.0 + size.0 as i32, pos.1 + size.1 as i32);
    if dir.contains('w') {
        l = (pos.0 + dx).min(r - min_w);
    }
    if dir.contains('e') {
        r = (r + dx).max(l + min_w);
    }
    if dir.contains('n') {
        t = (pos.1 + dy).min(b - min_h);
    }
    if dir.contains('s') {
        b = (b + dy).max(t + min_h);
    }
    if (l, t) != (w.position().x, w.position().y) {
        w.set_position(slint::PhysicalPosition::new(l, t));
    }
    w.set_size(slint::PhysicalSize::new((r - l) as u32, (b - t) as u32));
    if std::env::var_os("LUMORA_NATIVE_DEBUG").is_some() {
        eprintln!("resize move to {now:?}: asked {l},{t} {}x{}, now {:?} {:?}", r - l, b - t, w.position(), w.size());
    }
    // The previews are rebuilt for the new size once it settles, not on
    // every step of the drag.
    thread_local!(static SETTLE: slint::Timer = slint::Timer::default());
    SETTLE.with(|t| t.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(150), || post(|c| c.lt.drop_views())));
}

/// Hands a press on the title bar to the system, which then moves the
/// window. winit does the work (and tells the window the button was let go
/// when the move ends); it's only asked while the button is still down, as
/// a late request leaves winit refusing every later one.
fn os_drag(c: &mut Ctl, ht: u32, dir: Option<winit::window::ResizeDirection>) {
    let _ = ht;
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
        // SAFETY: a plain query.
        if unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } as u16 & 0x8000 == 0 {
            return;
        }
    }
    c.ui().window().with_winit_window(|w| {
        let _ = match dir {
            Some(d) => w.drag_resize_window(d),
            None => w.drag_window(),
        };
    });
}

pub fn minimize(c: &mut Ctl) {
    c.ui().window().set_minimized(true);
}

/// The window's handle on Windows.
#[cfg(windows)]
pub fn hwnd(w: &slint::Window) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    w.with_winit_window(|ww| match ww.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    })
    .flatten()
}

/// Tells the layout the window is `w`×`h` (physical pixels): on Windows the
/// same "size changed" message Windows itself sends, so nothing about the
/// window (maximized or not) changes, only what the layout believes.
pub fn tell_size(win: &slint::Window, w: u32, h: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, SIZE_MAXIMIZED, SIZE_RESTORED, WM_SIZE};
        let Some(hwnd) = hwnd(win) else { return };
        let kind = if win.is_maximized() { SIZE_MAXIMIZED } else { SIZE_RESTORED };
        // SAFETY: a message to our own window.
        unsafe { PostMessageW(hwnd as _, WM_SIZE, kind as usize, ((h << 16) | (w & 0xffff)) as isize) };
    }
    #[cfg(not(windows))]
    {
        let k = win.scale_factor();
        win.dispatch_event(slint::platform::WindowEvent::Resized { size: slint::LogicalSize::new(w as f32 / k, h as f32 / k) });
    }
}

/// Makes the layout match the window's real size, when they've drifted
/// apart (seen once maximized: the window got bigger, the layout never
/// heard, and the bottom stayed empty).
pub fn fit_layout(c: &mut Ctl) {
    if std::env::var_os("LUMORA_NATIVE_NOFIT").is_some() {
        return;
    }
    let ui = c.ui();
    let w = ui.window();
    let Some(real) = w.with_winit_window(|ww| ww.inner_size()) else { return };
    if real.width == 0 || real.height == 0 || w.is_minimized() {
        return;
    }
    let laid = w.size();
    if laid.width == real.width && laid.height == real.height {
        return;
    }
    if std::env::var_os("LUMORA_NATIVE_DEBUG").is_some() {
        eprintln!("main window: layout {}x{} != window {}x{}, fixing", laid.width, laid.height, real.width, real.height);
    }
    tell_size(w, real.width, real.height);
    w.request_redraw();
}

/// Keeps the maximize button and the resize edges in step with the window.
pub fn sync_maximized(c: &mut Ctl) {
    let ui = c.ui();
    let max = ui.window().is_maximized();
    if ui.global::<App>().get_maximized() != max {
        ui.global::<App>().set_maximized(max);
    }
}

pub fn toggle_maximize(c: &mut Ctl) {
    let ui = c.ui();
    let max = !ui.window().is_maximized();
    ui.window().set_maximized(max);
    ui.global::<App>().set_maximized(max);
    for ms in [150, 600] {
        slint::Timer::single_shot(std::time::Duration::from_millis(ms), || post(fit_layout));
    }
    c.lt.drop_views();
}

/// The close button: to the tray, or quit.
pub fn close_requested(c: &mut Ctl) {
    let ui = c.ui();
    save_geometry(&ui);
    c.core.monitor.window_closed();
    crate::system::leave(c);
    if c.core.settings().close_to_tray {
        let _ = ui.hide();
        c.window_visible = false;
        c.core.engine.set_preview(false);
        c.lt.drop_views();
        c.lt.last.clear();
    } else {
        quit();
    }
}

pub fn quit() {
    crate::system::overlay_close_all();
    let _ = slint::quit_event_loop();
}

/// Whether a window placed at (x, y) would have its title bar on a screen.
pub fn on_a_screen(x: i32, y: i32) -> bool {
    if x <= -30000 || y <= -30000 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
        // A point a little inside the window's top edge.
        let p = POINT { x: x + 60, y: y + 16 };
        // SAFETY: a plain query.
        return !unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONULL) }.is_null();
    }
    #[allow(unreachable_code)]
    true
}

/// The usable part (without the taskbar) of the screen holding a point:
/// left, top, right, bottom.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn work_area(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
        // SAFETY: plain queries with a properly sized struct.
        unsafe {
            let m = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(m, &mut info) != 0 {
                let r = info.rcWork;
                return Some((r.left, r.top, r.right, r.bottom));
            }
        }
    }
    let _ = (x, y);
    None
}

fn save_geometry(ui: &AppWindow) {
    let w = ui.window();
    // Minimized, Windows parks the window at -32000 with no size: keep
    // the last real place instead.
    if w.is_minimized() || w.position().x <= -30000 || w.size().width < 200 {
        return;
    }
    let max = w.is_maximized();
    let size = w.size();
    let pos = w.position();
    crate::save_state_pub(move |s| {
        s.maximized = max;
        if !max {
            s.w = Some(size.width);
            s.h = Some(size.height);
            s.x = Some(pos.x);
            s.y = Some(pos.y);
        }
    });
}

// ---- Tray, hotkeys, notifications (Windows) -------------------------------------

#[cfg(windows)]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    pub struct Tray {
        pub icon: TrayIcon,
        pub toggle: MenuItem,
        pub overlay: MenuItem,
        pub plans: Vec<(String, CheckMenuItem)>,
    }

    thread_local! {
        pub static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
        pub static HOTKEYS: RefCell<Option<(global_hotkey::GlobalHotKeyManager, Vec<(global_hotkey::hotkey::HotKey, &'static str)>)>> = const { RefCell::new(None) };
    }

    pub fn logo() -> Option<Icon> {
        let png = include_bytes!("../ui/logo.png");
        let decoder = png::Decoder::new(std::io::Cursor::new(&png[..]));
        let mut reader = decoder.read_info().ok()?;
        let mut buf = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut buf).ok()?;
        Icon::from_rgba(buf[..info.buffer_size()].to_vec(), info.width, info.height).ok()
    }

    pub fn build_tray() {
        let menu = Menu::new();
        let show = MenuItem::with_id("show", "Open Lumora Native", true, None);
        let toggle = MenuItem::with_id("toggle", "Turn lights off", true, None);
        let overlay = MenuItem::with_id("overlay", "Show overlay", true, None);
        let plans: Vec<(String, CheckMenuItem)> = lumora_core::monitor::power::plans()
            .into_iter()
            .map(|p| {
                let item = CheckMenuItem::with_id(format!("plan:{}", p.id), &p.name, true, p.active, None);
                (p.id, item)
            })
            .collect();
        let power = Submenu::with_id("power", "Power plan", !plans.is_empty());
        for (_, i) in &plans {
            let _ = power.append(i);
        }
        let quit = MenuItem::with_id("quit", "Quit", true, None);
        let _ = menu.append_items(&[&show, &toggle, &overlay, &power, &PredefinedMenuItem::separator(), &quit]);
        let mut b = TrayIconBuilder::new().with_tooltip("Lumora Native").with_menu(Box::new(menu)).with_menu_on_left_click(false);
        if let Some(i) = logo() {
            b = b.with_icon(i);
        }
        let Ok(icon) = b.build() else { return };
        TRAY.with(|t| *t.borrow_mut() = Some(Tray { icon, toggle, overlay, plans }));

        MenuEvent::set_event_handler(Some(|e: MenuEvent| {
            let id = e.id().0.clone();
            post(move |c| match id.as_str() {
                "show" => super::show_window(c),
                "toggle" => {
                    let on = !c.lt.snap.enabled;
                    c.lt.snap.enabled = on;
                    c.core.set_enabled(on);
                    c.render_power();
                    super::sync_tray(c);
                }
                "overlay" => crate::system::toggle_overlay(c, None),
                "quit" => super::quit(),
                other => {
                    if let Some(plan) = other.strip_prefix("plan:") {
                        let _ = lumora_core::monitor::power::set_plan(plan);
                        sync_plans();
                    }
                }
            });
        }));
        TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| match e {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } => {
                let icon = (rect.position.x as i32, rect.position.y as i32, rect.size.width, rect.size.height);
                post(move |c| crate::tray::toggle(c, icon));
            }
            TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
                post(|c| {
                    crate::tray::close(c);
                    super::show_window(c);
                });
            }
            TrayIconEvent::Click { button: MouseButton::Right, button_state: MouseButtonState::Down, .. } => {
                post(|_| sync_plans());
            }
            _ => {}
        }));
    }

    pub fn sync_plans() {
        let plans = lumora_core::monitor::power::plans();
        TRAY.with(|t| {
            if let Some(t) = t.borrow().as_ref() {
                for (id, item) in &t.plans {
                    item.set_checked(plans.iter().any(|p| &p.id == id && p.active));
                }
            }
        });
    }

    pub fn set_tray_text(lights_on: bool, overlay_shown: bool) {
        TRAY.with(|t| {
            if let Some(t) = t.borrow().as_ref() {
                t.toggle.set_text(if lights_on { "Turn lights off" } else { "Turn lights on" });
                t.overlay.set_text(if overlay_shown { "Hide overlay" } else { "Show overlay" });
            }
        });
    }

    pub fn set_tray_icon(shown: Option<(String, [u8; 3])>) {
        let icon = match shown {
            Some((text, color)) => {
                let n = lumora_core::monitor::tray_icon::SIZE as u32;
                Icon::from_rgba(lumora_core::monitor::tray_icon::render(&text, color), n, n).ok()
            }
            None => logo(),
        };
        TRAY.with(|t| {
            if let Some(t) = t.borrow().as_ref() {
                let _ = t.icon.set_icon(icon);
            }
        });
    }

    pub fn notify(title: &str, body: &str) {
        use tauri_winrt_notification::Toast;
        let shown = Toast::new("app.lumora.native").title(title).text1(body).show();
        if shown.is_err() {
            let _ = Toast::new(Toast::POWERSHELL_APP_ID).title(title).text1(body).show();
        }
    }

    /// (Re)registers the hotkeys. Returns any that couldn't be used.
    pub fn register_hotkeys(open: &str, overlay: &str) -> Vec<String> {
        use global_hotkey::hotkey::HotKey;
        use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
        let mut failed = Vec::new();
        HOTKEYS.with(|h| {
            let mut h = h.borrow_mut();
            if h.is_none() {
                let Ok(m) = GlobalHotKeyManager::new() else { return };
                GlobalHotKeyEvent::set_event_handler(Some(|e: GlobalHotKeyEvent| {
                    if e.state != HotKeyState::Pressed {
                        return;
                    }
                    let id = e.id;
                    post(move |c| {
                        let what = HOTKEYS.with(|h| h.borrow().as_ref().and_then(|(_, keys)| keys.iter().find(|(k, _)| k.id() == id).map(|(_, w)| *w)));
                        match what {
                            Some("open") => super::show_window(c),
                            Some("overlay") => crate::system::toggle_overlay(c, None),
                            _ => {}
                        }
                    });
                }));
                *h = Some((m, Vec::new()));
            }
            let Some((m, keys)) = h.as_mut() else { return };
            for (k, _) in keys.drain(..) {
                let _ = m.unregister(k);
            }
            for (text, what) in [(open, "open"), (overlay, "overlay")] {
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                match text.parse::<HotKey>() {
                    Ok(k) if m.register(k).is_ok() => keys.push((k, what)),
                    _ => failed.push(text.to_string()),
                }
            }
        });
        failed
    }

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_NAME: &str = "Lumora Native";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn launch_at_login() -> bool {
        use windows_sys::Win32::System::Registry::*;
        let mut k = std::ptr::null_mut();
        let p = wide(RUN_KEY);
        // SAFETY: reading our own value.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, p.as_ptr(), 0, KEY_QUERY_VALUE, &mut k) != 0 {
                return false;
            }
            let n = wide(RUN_NAME);
            let found = RegQueryValueExW(k, n.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) == 0;
            RegCloseKey(k);
            found
        }
    }

    pub fn set_launch_at_login(on: bool) -> Result<(), String> {
        use windows_sys::Win32::System::Registry::*;
        let mut k = std::ptr::null_mut();
        let p = wide(RUN_KEY);
        // SAFETY: our own value under the user's Run key.
        unsafe {
            if RegCreateKeyExW(HKEY_CURRENT_USER, p.as_ptr(), 0, std::ptr::null(), 0, KEY_SET_VALUE, std::ptr::null(), &mut k, std::ptr::null_mut()) != 0 {
                return Err("Windows didn't allow it".into());
            }
            let n = wide(RUN_NAME);
            let r = if on {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let v = wide(&format!("\"{}\" --minimized", exe.display()));
                RegSetValueExW(k, n.as_ptr(), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32)
            } else {
                RegDeleteValueW(k, n.as_ptr())
            };
            RegCloseKey(k);
            if r == 0 || (!on && r == 2) {
                Ok(())
            } else {
                Err(format!("Windows didn't allow it (error {r})"))
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn build_tray() {}
    pub fn sync_plans() {}
    pub fn set_tray_text(_: bool, _: bool) {}
    pub fn set_tray_icon(_: Option<(String, [u8; 3])>) {}
    pub fn notify(title: &str, body: &str) {
        eprintln!("[notification] {title}: {body}");
    }
    pub fn register_hotkeys(_: &str, _: &str) -> Vec<String> {
        Vec::new()
    }
    pub fn launch_at_login() -> bool {
        false
    }
    pub fn set_launch_at_login(_: bool) -> Result<(), String> {
        Err("Starting with your computer is set up on Windows".into())
    }
}

pub use imp::{launch_at_login, notify, register_hotkeys, set_launch_at_login, sync_plans};

/// Opens a web page in the default browser.
/// Asks for a picture file (blocking; call it off the UI thread).
pub fn pick_image() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        rfd::FileDialog::new()
            .set_title("Choose a picture")
            .add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
            .pick_file()
    }
    #[cfg(not(windows))]
    {
        // For testing elsewhere: a picture named in the environment.
        std::env::var_os("LUMORA_NATIVE_PICTURE").map(Into::into)
    }
}

pub fn open_url(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(not(windows))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// Puts text on the clipboard.
pub fn copy_text(text: &str) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
        use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        const CF_UNICODETEXT: u32 = 13;
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        // SAFETY: the usual clipboard dance; the system owns the memory after SetClipboardData.
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return false;
            }
            EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
            if h.is_null() {
                CloseClipboard();
                return false;
            }
            let p = GlobalLock(h) as *mut u16;
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            GlobalUnlock(h);
            let ok = !SetClipboardData(CF_UNICODETEXT, h).is_null();
            CloseClipboard();
            ok
        }
    }
    #[cfg(not(windows))]
    {
        println!("{text}");
        false
    }
}

/// Starts the tray, hotkeys and the system monitor.
pub fn start(ui: &AppWindow, core: Arc<Core>) {
    imp::build_tray();
    let s = core.settings();
    let failed = register_hotkeys(&s.hotkeys.open, &s.hotkeys.overlay);
    if !failed.is_empty() {
        eprintln!("hotkeys in use elsewhere: {failed:?}");
    }
    crate::system::start_monitor(ui, core);
    post(|c| {
        sync_tray(c);
        crate::system::overlay::restore(c);
    });
}

pub fn sync_tray(c: &mut Ctl) {
    imp::set_tray_text(c.lt.snap.enabled, crate::system::overlay_shown());
    imp::sync_plans();
}

pub fn set_tray_icon(shown: Option<(String, [u8; 3])>) {
    imp::set_tray_icon(shown);
}
