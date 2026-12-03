#![cfg_attr(not(windows), allow(dead_code))]
//! The tray panel: opens above the tray icon with a live strip of what's on
//! the lights, one-click effects and profiles, a dimmer and the
//! temperatures. It's only built while it's open (so it costs nothing the
//! rest of the time), and closes when it loses focus.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use slint::winit_030::{winit, WinitWindowAccessor};
use slint::ComponentHandle;

use lumora_core::device::LedPos;
use lumora_core::effects::{Effect, EffectConfig, Frame};
use lumora_core::Rgb;
use slint::{Color, Model, ModelRc, VecModel};

use crate::ctl::{post, with, Ctl};
use crate::{App, Theme, TrayChip, TrayEffect, TrayPanel};

/// The effects offered in the panel (the one showing joins if it's not
/// among them).
const PICKS: [&str; 8] = ["static", "breathing", "spectrum", "rainbow_wave", "color_wave", "aurora", "comet", "fire"];
/// LEDs in the live strip.
const STRIP: usize = 48;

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
    /// The live strip: the effect showing (and the settings it was built
    /// from), its LEDs, and its clock.
    fx: Option<(String, Box<dyn Effect>, Vec<Rgb>)>,
    leds: Vec<LedPos>,
    clock: Option<Instant>,
    anim: Option<slint::Timer>,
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
    let size = ((352.0 * k) as i32, (520.0 * k) as i32);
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
    // The strip moves like the lights do, at 30 frames a second.
    let a = slint::Timer::default();
    a.start(slint::TimerMode::Repeated, Duration::from_millis(33), || {
        with(animate);
    });
    panel(|p| {
        p.anim = Some(a);
        p.clock = Some(Instant::now());
        p.leds = (0..STRIP).map(|i| LedPos { x: i as f32 / (STRIP - 1) as f32, y: 0.5 }).collect();
    });
    animate(c);
}

/// One frame of the live strip.
fn animate(c: &mut Ctl) {
    let Some(w) = panel(|p| p.win.as_ref().map(|w| w.clone_strong())) else { return };
    let cfg = c.lt.snap.global.clone();
    let key = format!("{cfg:?}");
    let (img, avg) = panel(|p| {
        if p.fx.as_ref().map(|f| &f.0) != Some(&key) {
            p.fx = Some((key, lumora_core::effects::build(&cfg, STRIP), vec![Rgb::BLACK; STRIP]));
        }
        let t = p.clock.map(|c| c.elapsed().as_secs_f32()).unwrap_or(0.0);
        let leds = std::mem::take(&mut p.leds);
        let (_, fx, out) = p.fx.as_mut().unwrap();
        fx.render(&Frame { t, dt: 1.0 / 30.0, temp: lumora_core::temps::get("liquid").map(|v| v as f32).or(Some(40.0)) }, &leds, out);
        p.leds = leds;
        strip_image(out)
    });
    w.set_strip(img);
    w.set_glow(avg);
}

/// LED colors as a one-pixel-high picture (stretched smooth across the
/// strip), and their average for the glow.
fn strip_image(cols: &[Rgb]) -> (slint::Image, Color) {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(cols.len().max(1) as u32, 1);
    let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
    for (p, c) in buf.make_mut_slice().iter_mut().zip(cols) {
        *p = slint::Rgb8Pixel { r: c.r, g: c.g, b: c.b };
        r += c.r as u32;
        g += c.g as u32;
        b += c.b as u32;
    }
    let n = cols.len().max(1) as u32;
    (slint::Image::from_rgb8(buf), Color::from_rgb_u8((r / n) as u8, (g / n) as u8, (b / n) as u8))
}

/// A still frame of an effect for its button.
fn still(cfg: &EffectConfig) -> slint::Image {
    let leds: Vec<LedPos> = (0..24).map(|i| LedPos { x: i as f32 / 23.0, y: 0.5 }).collect();
    let mut fx = lumora_core::effects::build(cfg, 24);
    let mut out = vec![Rgb::BLACK; 24];
    for k in 0..3 {
        fx.render(&Frame { t: 1.2 + k as f32 / 30.0, dt: 1.0 / 30.0, temp: Some(45.0) }, &leds, &mut out);
    }
    strip_image(&out).0
}

pub fn close(c: &mut Ctl) {
    let (w, t, a) = panel(|p| {
        p.fx = None;
        (p.win.take(), p.timer.take(), p.anim.take())
    });
    drop((t, a));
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
    w.on_pick_effect(|id| with(|c| pick_effect(c, &id)));
    w.on_pick_profile(|name| with(|c| load_profile(c, &name)));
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
                refresh(c);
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

fn load_profile(c: &mut Ctl, name: &str) {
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

/// An effect on every device, keeping the colors when they fit.
fn pick_effect(c: &mut Ctl, id: &str) {
    let cfg = c.lt.snap.global.clone();
    let e = c.lt.effect(id);
    let own = ["fire", "temperature"].contains(&id) && cfg.effect != id;
    let keep = if !cfg.colors.is_empty() && !own { cfg.colors.clone() } else { e.default_colors.clone() };
    let next = EffectConfig { effect: id.into(), colors: crate::lighting::colors_for(&e, &keep), ..cfg };
    if !c.lt.snap.enabled {
        c.lt.snap.enabled = true;
        c.core.set_enabled(true);
        c.render_power();
        crate::platform::sync_tray(c);
    }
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

thread_local!(static TILES_KEY: RefCell<String> = const { RefCell::new(String::new()) });

trait WithImage {
    fn with_image(self, img: Option<slint::Image>) -> Self;
}

impl WithImage for TrayEffect {
    fn with_image(mut self, img: Option<slint::Image>) -> Self {
        if let Some(i) = img {
            self.image = i;
        }
        self
    }
}

/// Fills the panel from the current state.
pub fn refresh(c: &mut Ctl) {
    let Some(w) = panel(|p| p.win.as_ref().map(|w| w.clone_strong())) else { return };
    let ui = c.ui();
    let snap = &c.lt.snap;
    w.set_accent(ui.global::<Theme>().get_accent());
    w.set_lights_on(snap.enabled);

    let names: Vec<String> = c.core.profiles.lock().unwrap().iter().map(|p| p.name.clone()).collect();
    let active = c.core.active_profile.lock().unwrap().clone();
    let effect = c.lt.effect(&snap.global.effect).name;
    let real = snap.devices.iter().filter(|d| !d.virtual_device).count();
    let devices = if real > 0 { real } else { snap.devices.len() };
    let count = match devices {
        0 => "no devices yet".to_string(),
        1 => "1 device".to_string(),
        n => format!("{n} devices"),
    };
    w.set_effect_name(effect.to_string().into());
    w.set_detail(match &active {
        Some(name) if c.profile_modified => format!("{name} (edited) \u{b7} {count}"),
        Some(name) => format!("{name} \u{b7} {count}"),
        None => format!("On {count}"),
    }
    .into());
    w.set_brightness(snap.brightness as f32);

    // Effect buttons (their stills only change with the colors).
    let mut ids: Vec<&str> = PICKS.to_vec();
    if !ids.contains(&snap.global.effect.as_str()) && c.lt.effects.iter().any(|e| e.id == snap.global.effect) {
        ids[7] = c.lt.effects.iter().find(|e| e.id == snap.global.effect).map(|e| e.id).unwrap_or("fire");
    }
    let key = format!("{:?}{:?}", ids, snap.global.colors);
    let fresh = panel(|p| p.fx.is_none()) || TILES_KEY.with(|k| k.replace(key.clone()) != key);
    let tiles: Vec<TrayEffect> = ids
        .iter()
        .filter_map(|id| c.lt.effects.iter().find(|e| e.id == *id))
        .map(|e| {
            let own = ["fire", "temperature"].contains(&e.id);
            let keep = if !snap.global.colors.is_empty() && !own { snap.global.colors.clone() } else { e.default_colors.clone() };
            TrayEffect {
                id: e.id.into(),
                name: e.name.into(),
                image: slint::Image::default(),
                on: e.id == snap.global.effect,
            }
            .with_image(fresh.then(|| {
                still(&EffectConfig { effect: e.id.into(), colors: crate::lighting::colors_for(e, &keep), speed: 50, ..snap.global.clone() })
            }))
        })
        .collect();
    let old: Vec<TrayEffect> = w.get_effects_a().iter().chain(w.get_effects_b().iter()).collect();
    let tiles: Vec<TrayEffect> = tiles
        .into_iter()
        .enumerate()
        .map(|(i, mut t)| {
            if !fresh {
                if let Some(o) = old.iter().find(|o| o.id == t.id).or(old.get(i)) {
                    t.image = o.image.clone();
                }
            }
            t
        })
        .collect();
    let (a, b) = tiles.split_at(tiles.len().min(4));
    w.set_effects_a(ModelRc::new(VecModel::from(a.to_vec())));
    w.set_effects_b(ModelRc::new(VecModel::from(b.to_vec())));

    // Profiles (as many as fit on one line; the rest are in the app).
    let chips: Vec<TrayChip> = names
        .iter()
        .take(4)
        .map(|n| TrayChip { name: n.into(), on: active.as_deref() == Some(n.as_str()) })
        .collect();
    w.set_profiles(ModelRc::new(VecModel::from(chips)));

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
