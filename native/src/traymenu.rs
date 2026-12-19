#![cfg_attr(not(windows), allow(dead_code))]
//! The tray icon's right-click menu, drawn by Lumora in its own look (in
//! place of the plain Windows one). Built when it opens and dropped when it
//! closes; it closes when something else is clicked or on Esc.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::ctl::{post, with, Ctl};
use crate::{Theme, TrayMenu, TrayPlan};

#[derive(Default)]
struct Menu {
    win: Option<TrayMenu>,
    watch: Option<slint::Timer>,
    focused: bool,
    opened: Option<Instant>,
    #[cfg(windows)]
    hwnd: isize,
}

thread_local!(static MENU: RefCell<Menu> = RefCell::new(Menu::default()));

fn menu<R>(f: impl FnOnce(&mut Menu) -> R) -> R {
    MENU.with(|m| f(&mut m.borrow_mut()))
}

pub fn shown() -> bool {
    menu(|m| m.win.is_some())
}

/// A right click on the tray icon at `at` (physical pixels on screen).
pub fn open(c: &mut Ctl, at: (i32, i32)) {
    close(c);
    crate::tray::close(c);
    let Ok(w) = TrayMenu::new() else { return };
    wire(&w);
    menu(|m| {
        m.win = Some(w.clone_strong());
        m.focused = false;
        m.opened = Some(Instant::now());
    });
    refresh(c);
    // Its size follows the number of power plans (as tray.slint works it out).
    let k = c.ui().window().scale_factor();
    let n = w.get_plans().row_count() as f32;
    let tall = 12.0 + 40.0 + 3.0 * 36.0 + 10.0 + if n > 0.0 { 22.0 + n * 32.0 + 10.0 } else { 0.0 } + 36.0 + 12.0;
    let size = ((252.0 * k).round() as i32, (tall * k).round() as i32);
    let (x, y) = place(at, size);
    w.window().set_position(slint::PhysicalPosition::new(x, y));
    let _ = w.show();
    w.window().with_winit_window(|ww| {
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowExtWindows;
            ww.set_skip_taskbar(true);
        }
        ww.focus_window();
    });
    #[cfg(windows)]
    if let Some(h) = crate::platform::hwnd(w.window()) {
        // SAFETY: our own window.
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(h as _) };
        menu(|m| m.hwnd = h);
    }
    w.window().on_winit_window_event(|_, ev| {
        match ev {
            winit::event::WindowEvent::Focused(true) => menu(|m| m.focused = true),
            // Once it has had the focus: windows can say "not focused"
            // while they're still appearing.
            winit::event::WindowEvent::Focused(false) if menu(|m| m.focused) => post(close),
            winit::event::WindowEvent::KeyboardInput { event, .. }
                if event.logical_key == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape) =>
            {
                post(close)
            }
            _ => {}
        }
        slint::winit_030::EventResult::Propagate
    });
    // On Windows it also closes once another window comes to the front, in
    // case the focus never reached it.
    let t = slint::Timer::default();
    t.start(slint::TimerMode::Repeated, Duration::from_millis(200), || {
        #[cfg(windows)]
        {
            let (hwnd, opened) = menu(|m| (m.hwnd, m.opened));
            // SAFETY: a plain query.
            let front = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } as isize;
            let held = std::env::var("LUMORA_NATIVE_OPEN").is_ok_and(|v| v == "menu");
            if !held && hwnd != 0 && front != hwnd && opened.is_some_and(|o| o.elapsed() > Duration::from_millis(500)) {
                post(close);
            }
        }
    });
    menu(|m| m.watch = Some(t));
}

pub fn close(_c: &mut Ctl) {
    let (w, t) = menu(|m| (m.win.take(), m.watch.take()));
    drop(t);
    if let Some(w) = w {
        let _ = w.hide();
    }
}

/// Like a Windows menu: above and to the right of the pointer, kept on the
/// screen (and off the taskbar).
fn place(at: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    let (mut x, mut y) = (at.0, at.1 - size.1);
    if let Some((l, t, r, b)) = crate::platform::work_area(at.0, at.1) {
        if x + size.0 > r {
            x = at.0 - size.0;
        }
        if y < t {
            y = at.1;
        }
        x = x.clamp(l, (r - size.0).max(l));
        y = y.clamp(t, (b - size.1).max(t));
    }
    (x, y)
}

fn wire(w: &TrayMenu) {
    w.on_open_app(|| {
        post(|c| {
            close(c);
            crate::platform::show_window(c);
        })
    });
    w.on_toggle_lights(|| {
        with(|c| {
            let on = !c.lt.snap.enabled;
            c.lt.snap.enabled = on;
            c.core.set_enabled(on);
            c.render_power();
            crate::platform::sync_tray(c);
            refresh(c);
        })
    });
    w.on_overlay(|| {
        with(|c| {
            crate::system::toggle_overlay(c, None);
            refresh(c);
        })
    });
    w.on_plan(|id| {
        with(|c| {
            if let Err(e) = lumora_core::monitor::power::set_plan(&id) {
                c.toast(e);
            }
            refresh(c);
        })
    });
    w.on_quit(|| {
        post(|c| {
            close(c);
            crate::platform::quit();
        })
    });
}

/// Fills it from the current state.
pub fn refresh(c: &mut Ctl) {
    let Some(w) = menu(|m| m.win.as_ref().map(|w| w.clone_strong())) else { return };
    w.set_accent(c.ui().global::<Theme>().get_accent());
    w.set_lights_on(c.lt.snap.enabled);
    w.set_overlay_on(crate::system::overlay_shown());
    let effect = c.lt.effect(&c.lt.snap.global.effect).name;
    w.set_status(if c.lt.snap.enabled { effect.to_string() } else { "Lights off".to_string() }.into());
    let plans: Vec<TrayPlan> = lumora_core::monitor::power::plans()
        .into_iter()
        .map(|p| TrayPlan { id: p.id.into(), name: p.name.into(), on: p.active })
        .collect();
    w.set_plans(ModelRc::new(VecModel::from(plans)));
}
