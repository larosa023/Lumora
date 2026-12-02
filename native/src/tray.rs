#![cfg_attr(not(windows), allow(dead_code))]
//! The tray panel: a small card that opens above the tray icon with what's
//! on the lights, brightness, temperatures and quick actions. It's only
//! built while it's open, and closes when it loses focus.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::ComponentHandle;

use crate::ctl::{post, with, Ctl};
use crate::{App, Theme, TrayPanel};

#[derive(Default)]
struct Panel {
    win: Option<TrayPanel>,
    timer: Option<slint::Timer>,
    // When it last closed by losing focus: a click on the tray icon takes
    // the focus first, and shouldn't then open it straight back up.
    blurred: Option<Instant>,
    focused: bool,
    #[cfg(windows)]
    hwnd: isize,
    opened: Option<Instant>,
}

thread_local!(static PANEL: RefCell<Panel> = RefCell::new(Panel::default()));

fn panel<R>(f: impl FnOnce(&mut Panel) -> R) -> R {
    PANEL.with(|p| f(&mut p.borrow_mut()))
}

pub fn shown() -> bool {
    panel(|p| p.win.is_some())
}

/// A left click on the tray icon. `icon` is the icon's place on screen
/// (left, top, width, height) in physical pixels.
pub fn toggle(c: &mut Ctl, icon: (i32, i32, u32, u32)) {
    if shown() {
        return close(c);
    }
    if panel(|p| p.blurred.take()).is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
        return;
    }
    open(c, icon);
}

fn open(c: &mut Ctl, icon: (i32, i32, u32, u32)) {
    let Ok(w) = TrayPanel::new() else { return };
    wire(&w);
    let k = c.ui().window().scale_factor();
    let size = ((352.0 * k) as i32, (452.0 * k) as i32);
    let (x, y) = place(icon, size);
    w.window().set_position(slint::PhysicalPosition::new(x, y));
    panel(|p| {
        p.win = Some(w.clone_strong());
        p.focused = false;
        p.opened = Some(Instant::now());
    });
    c.core.monitor.watch("tray", true);
    refresh(c);
    let _ = w.show();
    w.window().with_winit_window(|ww| {
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowExtWindows;
            ww.set_skip_taskbar(true);
        }
        ww.focus_window();
        #[cfg(windows)]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = ww.window_handle() {
                if let RawWindowHandle::Win32(h) = h.as_raw() {
                    let hwnd = h.hwnd.get();
                    // SAFETY: our own window.
                    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd as _) };
                    panel(|p| p.hwnd = hwnd);
                }
            }
        }
    });
    w.window().on_winit_window_event(|_, ev| {
        if std::env::var_os("LUMORA_NATIVE_DEBUG").is_some() {
            eprintln!("tray panel: {ev:?}");
        }
        // Closes when something else is clicked (once it has had the focus:
        // windows can report "not focused" while they're still appearing).
        match ev {
            winit::event::WindowEvent::Focused(true) => panel(|p| p.focused = true),
            winit::event::WindowEvent::Focused(false) if panel(|p| p.focused) => {
                panel(|p| p.blurred = Some(Instant::now()));
                post(close);
            }
            _ => {}
        }
        if let winit::event::WindowEvent::KeyboardInput { event, .. } = ev {
            if event.logical_key == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape) {
                post(close);
            }
        }
        slint::winit_030::EventResult::Propagate
    });
    // Temperatures and the rest keep up once a second while it's open. On
    // Windows it also closes once another window comes to the front, in
    // case the focus never reached it.
    let t = slint::Timer::default();
    let ticks = std::cell::Cell::new(0u32);
    t.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
        #[cfg(windows)]
        {
            let (hwnd, opened) = panel(|p| (p.hwnd, p.opened));
            // SAFETY: a plain query.
            let front = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } as isize;
            let held = std::env::var("LUMORA_NATIVE_OPEN").is_ok_and(|v| v == "tray");
            if !held && hwnd != 0 && front != hwnd && opened.is_some_and(|o| o.elapsed() > Duration::from_millis(600)) {
                panel(|p| p.blurred = Some(Instant::now()));
                return post(close);
            }
        }
        ticks.set(ticks.get() + 1);
        if ticks.get() % 4 == 0 {
            post(|c| refresh(c));
        }
    });
    panel(|p| p.timer = Some(t));
}

pub fn close(c: &mut Ctl) {
    let (w, t) = panel(|p| (p.win.take(), p.timer.take()));
    drop(t);
    if let Some(w) = w {
        let _ = w.hide();
        c.core.monitor.watch("tray", false);
    }
}

/// Above the icon with the taskbar at the bottom (below it with the taskbar
/// at the top), kept on the screen.
fn place(icon: (i32, i32, u32, u32), size: (i32, i32)) -> (i32, i32) {
    let (ix, iy, iw, ih) = icon;
    let (cx, cy) = (ix + iw as i32 / 2, iy + ih as i32 / 2);
    let area = crate::platform::work_area(cx, cy);
    let gap = 6;
    let mut x = cx - size.0 / 2;
    let mut y = iy - size.1 - gap;
    if let Some((l, t, r, b)) = area {
        if iy < (t + b) / 2 {
            y = iy + ih as i32 + gap;
        }
        // The taskbar's edge, when the icon sits on it.
        if y + size.1 > b {
            y = b - size.1 - gap;
        }
        x = x.clamp(l + gap, (r - size.0 - gap).max(l + gap));
        y = y.max(t + gap);
    }
    (x, y)
}

fn wire(w: &TrayPanel) {
    w.on_close_clicked(|| post(close));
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
    w.on_prev(|| with(|c| step_profile(c, -1)));
    w.on_next(|| with(|c| step_profile(c, 1)));
    w.on_brightness_moved(|v, done| {
        with(|c| {
            let v = v.round().clamp(0.0, 100.0) as u8;
            if v != c.lt.snap.brightness {
                c.lt.snap.brightness = v;
                c.core.set_brightness(v);
                c.mark_modified();
            }
            if done {
                c.render_inspector();
            }
        })
    });
    w.on_open_app(|| {
        post(|c| {
            close(c);
            crate::platform::show_window(c);
        })
    });
    w.on_overlay(|| {
        with(|c| {
            crate::system::toggle_overlay(c, None);
            refresh(c);
        })
    });
    w.on_system(|| {
        post(|c| {
            close(c);
            crate::platform::show_window(c);
            c.select("sys:overview", false);
        })
    });
    w.on_settings(|| {
        post(|c| {
            close(c);
            crate::platform::show_window(c);
            crate::settings::open(c);
        })
    });
    w.on_quit(|| post(|c| {
        close(c);
        crate::platform::quit();
    }));
}

/// The saved profiles in turn, wrapping round.
fn step_profile(c: &mut Ctl, by: i32) {
    let names: Vec<String> = c.core.profiles.lock().unwrap().iter().map(|p| p.name.clone()).collect();
    if names.is_empty() {
        return step_effect(c, by);
    }
    let active = c.core.active_profile.lock().unwrap().clone();
    let n = names.len() as i32;
    let next = match active.and_then(|a| names.iter().position(|x| *x == a)) {
        Some(i) => (i as i32 + by).rem_euclid(n),
        None if by > 0 => 0,
        None => n - 1,
    };
    let name = &names[next as usize];
    match c.core.load_profile(name) {
        Ok(()) => {
            c.profile_modified = false;
            c.lt.snap = c.core.engine.snapshot();
            if c.window_visible {
                c.render_all();
            } else {
                c.render_profiles();
            }
        }
        Err(e) => c.toast(e),
    }
    refresh(c);
}

/// Without saved profiles: the effects in turn, on every device.
fn step_effect(c: &mut Ctl, by: i32) {
    let ids: Vec<String> = c.lt.effects.iter().map(|e| e.id.to_string()).collect();
    if ids.is_empty() {
        return;
    }
    let cfg = c.lt.snap.global.clone();
    let n = ids.len() as i32;
    let i = ids.iter().position(|x| *x == cfg.effect).map(|i| (i as i32 + by).rem_euclid(n)).unwrap_or(0);
    let id = ids[i as usize].clone();
    let e = c.lt.effect(&id);
    let own = ["fire", "temperature"].contains(&id.as_str());
    let keep = if !cfg.colors.is_empty() && !own { cfg.colors.clone() } else { e.default_colors.clone() };
    let next = lumora_core::effects::EffectConfig { effect: id, colors: crate::lighting::colors_for(&e, &keep), ..cfg };
    c.lt.snap.global = next.clone();
    c.core.set_effect(None, next);
    c.mark_modified();
    if c.window_visible {
        c.render_inspector();
        c.render_head();
        c.render_nav();
        c.render_tiles();
    }
    refresh(c);
}

/// Fills the panel from the current state.
pub fn refresh(c: &mut Ctl) {
    let Some(w) = panel(|p| p.win.as_ref().map(|w| w.clone_strong())) else { return };
    let ui = c.ui();
    let snap = &c.lt.snap;
    w.set_accent(ui.global::<Theme>().get_accent());
    w.set_lights_on(snap.enabled);
    w.set_connected(format!("{:?}", snap.connection.status).eq_ignore_ascii_case("connected") || snap.devices.iter().any(|d| d.virtual_device));

    let profiles = c.core.profiles.lock().unwrap().len();
    let active = c.core.active_profile.lock().unwrap().clone();
    let effect = c.lt.effect(&snap.global.effect).name;
    let real = snap.devices.iter().filter(|d| !d.virtual_device).count();
    let devices = if real > 0 { real } else { snap.devices.len() };
    let count = match devices {
        0 => "No devices yet".to_string(),
        1 => "1 device".to_string(),
        n => format!("{n} devices"),
    };
    match active {
        Some(name) => {
            let edited = if c.profile_modified { " (edited)" } else { "" };
            w.set_heading(format!("{name}{edited}").into());
            w.set_sub(format!("{effect} \u{b7} {count}").into());
        }
        None => {
            w.set_heading(effect.to_string().into());
            w.set_sub(count.into());
        }
    }
    w.set_can_step(profiles > 0 || c.lt.effects.len() > 1);
    let k = ui.window().scale_factor();
    w.set_art(crate::ctl::art(&snap.global.colors, (92.0 * k) as u32, 14.0 * k));
    w.set_brightness(snap.brightness as f32);

    let f = c.core.settings().units.temp == "f";
    let temp = |v: Option<f32>| match v {
        None => "\u{2013}".to_string(),
        Some(v) => format!("{}\u{b0}", (if f { v * 9.0 / 5.0 + 32.0 } else { v }).round() as i32),
    };
    let tone = |v: Option<f32>, warm: f32, hot: f32| match v {
        Some(v) if v >= hot => "hot",
        Some(v) if v >= warm => "warn",
        _ => "",
    };
    let sample = c.core.monitor.latest();
    let cpu = sample.as_ref().and_then(|s| s.cpu.temp);
    let gpu = sample.as_ref().and_then(|s| s.gpu.as_ref().and_then(|g| g.temp));
    let liquid = lumora_core::temps::get("liquid").map(|v| v as f32);
    w.set_cpu(temp(cpu).into());
    w.set_cpu_tone(tone(cpu, 80.0, 90.0).into());
    w.set_gpu(temp(gpu).into());
    w.set_gpu_tone(tone(gpu, 75.0, 85.0).into());
    w.set_liquid(temp(liquid).into());
    w.set_liquid_tone(tone(liquid, 38.0, 42.0).into());
    w.set_overlay_on(crate::system::overlay_shown());

    // The footer is filled once per opening (asking Windows for the power
    // plan every second isn't worth it).
    if !w.get_footer().is_empty() {
        return;
    }
    let plan = lumora_core::monitor::power::plans().into_iter().find(|p| p.active).map(|p| p.name);
    let version = ui.global::<App>().get_version();
    w.set_footer(match plan {
        Some(p) => format!("Lumora Native {version} \u{b7} {p}"),
        None => format!("Lumora Native {version}"),
    }
    .into());
}
