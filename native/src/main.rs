//! Lumora Native: Lumora with a natively drawn window (no web view).
//! It shares Lumora's engine, settings, profiles and history; only the
//! window is different.

// No console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "../../src-tauri/src/engine_host.rs"]
#[allow(dead_code)]
mod engine_host;

mod cooling;
mod core;
mod ctl;
mod dialogs;
mod lighting;
mod monitor;
mod platform;
mod render;
mod report;
mod settings;
mod system;
mod tray;
mod traymenu;
mod updater;

use std::sync::Arc;

use slint::ComponentHandle;

slint::include_modules!();

use crate::core::{Core, Event};
use crate::ctl::{post, with, Ctl, PickerTarget};

fn state_path() -> std::path::PathBuf {
    crate::core::config_dir().join("native-window.json")
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct WindowState {
    pub selected: String,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub w: Option<u32>,
    pub h: Option<u32>,
    pub maximized: bool,
}

fn load_state() -> WindowState {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state_pub(f: impl FnOnce(&mut WindowState)) {
    save_state(f)
}

fn save_state(f: impl FnOnce(&mut WindowState)) {
    let mut s = load_state();
    f(&mut s);
    if let Ok(t) = serde_json::to_string(&s) {
        let _ = std::fs::write(state_path(), t);
    }
}

pub fn remember_selection(id: &str) {
    save_state(|s| s.selected = id.to_string());
}

thread_local! {
    static RESTORE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Opens the page that was open last time, once its device has shown up.
pub fn restore_selection(c: &mut Ctl) -> bool {
    let id = RESTORE.with(|r| r.borrow().clone());
    if id.is_empty() || !c.selected.is_empty() {
        return false;
    }
    let known = id.starts_with("sys:")
        || if let Some(cid) = id.strip_prefix("cooler:") {
            c.core.cooling.views().iter().any(|v| v.id == cid)
        } else {
            c.lt.device(&id).is_some()
        };
    if !known {
        return false;
    }
    RESTORE.with(|r| r.borrow_mut().clear());
    c.select(&id, true);
    true
}

fn main() {
    // The elevated helper (RAM & motherboard setup) runs without any window.
    if let Some(code) = engine_host::run_elevated_from_args() {
        std::process::exit(code);
    }
    let minimized = std::env::args().any(|a| a == "--minimized");
    // One copy at a time: a second launch just shows the first one.
    if !platform::single_instance(|| post(|c| platform::show_window(c))) {
        return;
    }
    // If something goes wrong, keep what happened for the troubleshooting
    // report (a window-less app can't show it).
    std::panic::set_hook(Box::new(|info| {
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let msg = format!("{at} Lumora Native {} stopped: {info}\n", env!("CARGO_PKG_VERSION"));
        eprint!("{msg}");
        let path = crate::core::config_dir().join("native-crash.txt");
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        let keep: String = old.lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().map(|l| format!("{l}\n")).collect();
        let _ = std::fs::write(&path, keep + &msg);
    }));
    platform::pick_renderer();
    let ui = AppWindow::new().expect("window");
    ui.global::<App>().set_version(env!("CARGO_PKG_VERSION").into());

    // Background events go to the window's thread.
    let frames: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>> = Default::default();
    let f2 = frames.clone();
    let sink: crate::core::Sink = Arc::new(move |e: Event| match e {
        Event::Frames(list) => {
            let mut f = f2.lock().unwrap();
            for (id, rgb) in list {
                f.insert(id, rgb);
            }
        }
        other => post(move |c| c.on_event(other)),
    });
    let core = Core::start(sink);
    let ctl = Ctl::install(&ui, core.clone());
    {
        let mut c = ctl.borrow_mut();
        c.frames = frames;
        c.extra_nav = Box::new(|c| {
            let mut rows = crate::cooling::nav_rows(c);
            rows.extend(crate::system::nav_rows(c));
            rows
        });
    }
    RESTORE.with(|r| *r.borrow_mut() = load_state().selected);

    wire(&ui);
    settings::install(&ui);
    cooling::install(&ui);
    system::install(&ui);
    dialogs::install(&ui);

    {
        let mut c = ctl.borrow_mut();
        settings::apply_theme(&c);
        restore_selection(&mut c);
        c.render_all();
        c.start_timers();
    }
    platform::start(&ui, core.clone());

    let st = load_state();
    if let (Some(w), Some(h)) = (st.w, st.h) {
        ui.window().set_size(slint::PhysicalSize::new(w.max(800), h.max(560)));
    } else {
        ui.window().set_size(slint::LogicalSize::new(1200.0, 780.0));
    }
    if let (Some(x), Some(y)) = (st.x, st.y) {
        // Only where a screen still is (a monitor may be gone, or an older
        // version saved the off-screen spot of a minimized window).
        if platform::on_a_screen(x, y) {
            ui.window().set_position(slint::PhysicalPosition::new(x, y));
        }
    }
    let start_hidden = core.settings().start_minimized || minimized;
    if !start_hidden {
        platform::show_or_fallback(&ui, &core);
        if st.maximized || std::env::var_os("LUMORA_NATIVE_START_MAX").is_some() {
            ui.window().set_maximized(true);
            ui.global::<App>().set_maximized(true);
            for ms in [300, 1200] {
                slint::Timer::single_shot(std::time::Duration::from_millis(ms), || post(platform::fit_layout));
            }
        }
    } else {
        with(|c| c.window_visible = false);
    }
    core.engine.set_preview(!start_hidden);

    {
        use slint::winit_030::{winit, WinitWindowAccessor};
        ui.window().on_winit_window_event(|_, ev| {
            // Minimized (Windows reports a 0×0 size) or covered: stop drawing
            // previews until it's back.
            let hidden = match ev {
                winit::event::WindowEvent::Occluded(o) => Some(*o),
                winit::event::WindowEvent::Resized(s) => Some(s.width == 0 || s.height == 0),
                _ => None,
            };
            if let Some(h) = hidden {
                with(|c| {
                    if c.minimized && !h {
                        if let Some(ui) = c.ui.upgrade() {
                            c.lt.redraw(&ui);
                        }
                    }
                    c.minimized = h;
                });
            }
            // Every size change is checked a moment later: if the layout
            // didn't follow the window (seen once maximized: the bottom
            // stayed empty), it's brought up to the window's real size.
            if matches!(ev, winit::event::WindowEvent::Resized(_) | winit::event::WindowEvent::Moved(_)) {
                for ms in [60, 400] {
                    slint::Timer::single_shot(std::time::Duration::from_millis(ms), || with(platform::fit_layout));
                }
            }
            // Maximized or not as the window really is: Windows can restore
            // it without Lumora's button (dragging the title bar, snapping),
            // and the resize edges only exist while it isn't maximized.
            if let winit::event::WindowEvent::Resized(_) = ev {
                slint::Timer::single_shot(std::time::Duration::from_millis(20), || with(platform::sync_maximized));
            }
            if std::env::var_os("LUMORA_NATIVE_DEBUG").is_some() {
                if let winit::event::WindowEvent::Resized(s) = ev {
                    eprintln!("main window: resized to {}x{}", s.width, s.height);
                    // What Slint lays out to, a moment later.
                    slint::Timer::single_shot(std::time::Duration::from_millis(500), || {
                        with(|c| {
                            let ui = c.ui();
                            let s = ui.window().size();
                            eprintln!("main window: slint size {}x{} maximized {}", s.width, s.height, ui.window().is_maximized());
                        })
                    });
                }
            }
            if let winit::event::WindowEvent::MouseInput { state: winit::event::ElementState::Pressed, button, .. } = ev {
                match button {
                    winit::event::MouseButton::Back => with(|c| c.go_back()),
                    winit::event::MouseButton::Forward => with(|c| c.go_forward()),
                    _ => {}
                }
            }
            slint::winit_030::EventResult::Propagate
        });
    }
    dialogs::spawn_update_checks(core.clone());
    post(dialogs::check_classic_running);
    // For checking pages without clicking (screenshots): LUMORA_NATIVE_OPEN=sys:cpu, settings…
    if let Ok(what) = std::env::var("LUMORA_NATIVE_OPEN") {
        let t = slint::Timer::default();
        t.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(2500), move || {
            let what = what.clone();
            with(move |c| match what.as_str() {
                "settings" => settings::open(c),
                "full-access" => dialogs::open_full_access(c),
                "profiles" => {}
                "overlay" => system::toggle_overlay(c, Some(true)),
                "overlay-span" => {
                    system::toggle_overlay(c, Some(true));
                    slint::Timer::single_shot(std::time::Duration::from_secs(2), || {
                        system::overlay::press_span();
                        eprintln!("overlay: span pressed");
                    });
                }
                "tray" => tray::toggle(c, (1100, 760, 24, 24)),
                "menu" => traymenu::open(c, (1100, 760)),
                "max" => platform::toggle_maximize(c),
                w if w.starts_with("page:") => c.select(&w[5..], false),
                "drift" => {
                    // A layout that didn't follow the window (the check puts
                    // it right unless LUMORA_NATIVE_NOFIT is set).
                    let ui = c.ui();
                    let s = ui.window().size();
                    platform::tell_size(ui.window(), s.width, s.height.saturating_sub(200));
                }
                w if w.starts_with("cooler") => {
                    let n: usize = w.rsplit(':').next().and_then(|n| n.parse().ok()).unwrap_or(1);
                    if let Some(r) = cooling::nav_rows(c).get(n) {
                        let id = r.id.to_string();
                        c.select(&id, false);
                        if what.starts_with("cooler-on") {
                            cooling::take_over_now(c, id.trim_start_matches("cooler:"));
                        }
                        if let Some(y) = std::env::var("LUMORA_NATIVE_SCROLL").ok().and_then(|y| y.parse::<f32>().ok()) {
                            c.ui().global::<Cool>().set_scroll_y(-y);
                        }
                    }
                }
                id => c.select(id, false),
            })
        });
        std::mem::forget(t);
    }

    ui.window().on_close_requested(|| {
        with(platform::close_requested);
        slint::CloseRequestResponse::KeepWindowShown
    });

    slint::run_event_loop_until_quit().expect("event loop");
    core.shutdown();
}

fn wire(ui: &AppWindow) {
    let a = ui.global::<App>();
    a.on_drag_window(|| with(platform::drag));
    a.on_resize_window(|dir| with(|c| platform::resize(c, &dir)));
    a.on_stage_bg_size(|w, h| {
        // Sizes arrive while the window lays itself out (many of them while
        // it's being resized): draw once, just after, at the latest size.
        thread_local!(static PENDING: std::cell::Cell<Option<(f32, f32)>> = const { std::cell::Cell::new(None) });
        if PENDING.with(|p| p.replace(Some((w, h)))).is_some() {
            return;
        }
        post(|c| {
            let Some(size) = PENDING.with(|p| p.take()) else { return };
            if c.stage_bg.0 != size {
                c.stage_bg.0 = size;
                c.render_stage_bg(true);
            }
        });
    });
    a.on_resize_start(|dir, x, y| with(|c| platform::resize_start(c, &dir, x, y)));
    a.on_resize_move(|x, y| with(|c| platform::resize_move(c, x, y)));
    a.on_minimize(|| with(platform::minimize));
    a.on_toggle_maximize(|| with(platform::toggle_maximize));
    a.on_close_window(|| with(platform::close_requested));
    a.on_select(|id| with(|c| c.select(&id, false)));
    a.on_back(|| with(|c| c.go_back()));
    a.on_forward(|| with(|c| c.go_forward()));
    a.on_toggle_power(|| {
        with(|c| {
            let on = !c.lt.snap.enabled;
            c.lt.snap.enabled = on;
            c.core.set_enabled(on);
            c.render_power();
            platform::sync_tray(c);
        })
    });
    a.on_load_profile(|name| {
        with(|c| {
            match c.core.load_profile(&name) {
                Ok(()) => {
                    c.profile_modified = false;
                    c.lt.snap = c.core.engine.snapshot();
                    c.render_all();
                }
                Err(e) => c.toast(e),
            }
        })
    });
    a.on_delete_profile(|name| {
        with(|c| {
            if let Err(e) = c.core.delete_profile(&name) {
                c.toast(e);
            }
            c.render_profiles();
        })
    });
    a.on_save_profile(|name| {
        with(|c| match c.core.save_profile(&name) {
            Ok(_) => {
                c.profile_modified = false;
                c.render_profiles();
                c.toast(format!("Saved {}", name.trim()));
            }
            Err(e) => c.toast(e),
        })
    });
    a.on_toggle_group(|id| {
        with(|c| {
            let id = id.to_string();
            if !c.folded.remove(&id) {
                c.folded.insert(id);
            }
            c.render_nav();
        })
    });
    a.on_conn_action_clicked(|| with(|c| settings::open(c)));
    a.on_open_settings(|| with(settings::open));
    a.on_open_update(|| with(dialogs::open_update));
    a.on_overlay_switch(|on| with(|c| system::toggle_overlay(c, Some(on))));

    // Stage
    a.on_stage_resized(|w, h| {
        with(|c| {
            let ui = c.ui();
            let scale = ui.window().scale_factor();
            if (c.lt.stage.0 - w).abs() < 1.0 && (c.lt.stage.1 - h).abs() < 1.0 && (c.lt.scale - scale).abs() < 0.01 {
                return;
            }
            c.lt.stage = (w, h);
            c.lt.scale = scale;
            if c.page() == "lighting" {
                if c.lt.device(&c.selected).is_some() {
                    let sel = c.selected.clone();
                    c.lt.layout_single(&ui, &sel);
                } else {
                    c.lt.layout_cards(&ui);
                }
            }
        })
    });
    a.on_add_board(|| with(dialogs::open_full_access));
    a.on_sync_all(|| {
        with(|c| {
            let g = c.lt.snap.global.clone();
            c.core.sync_all(g);
            c.lt.snap.overrides.clear();
            c.mark_modified();
            c.render_all();
            c.toast("Every device now runs the same effect");
        })
    });
    a.on_follow_all(|| {
        with(|c| {
            let id = c.selected.clone();
            c.lt.snap.overrides.remove(&id);
            c.core.clear_override(&id);
            c.mark_modified();
            c.render_all();
        })
    });
    a.on_control_toggled(|on| {
        with(|c| {
            let Some(d) = c.lt.device(&c.selected).cloned() else { return };
            if on {
                dialogs::ask_control(c, &d);
            } else {
                dialogs::set_control(c, &d, false);
            }
        })
    });
    a.on_take_control(|| {
        with(|c| {
            if let Some(d) = c.lt.device(&c.selected).cloned() {
                dialogs::ask_control(c, &d);
            }
        })
    });
    a.on_zone_size(|zone, text| {
        with(|c| {
            let Some(d) = c.lt.device(&c.selected).cloned() else { return };
            let Some(z) = d.zones.get(zone as usize) else { return };
            let Some((lo, hi)) = z.resizable else { return };
            let n = text.trim().parse::<usize>().unwrap_or(0).clamp(lo, hi);
            match c.core.resize_zone(&d.id, zone as usize, n) {
                Ok(()) => c.toast(format!("{} set to {n} LED{}", z.name, if n == 1 { "" } else { "s" })),
                Err(e) => c.toast(e),
            }
        })
    });

    // Effects & inspector
    a.on_pick_effect(|id| with(|c| c.select_effect(&id)));
    a.on_palette(|name| with(|c| c.palette(&name)));
    a.on_add_color(|| with(|c| c.add_color()));
    a.on_color_clicked(|i, x, y| {
        with(|c| {
            let cfg = c.lt.config(&c.selected);
            let e = c.lt.effect(&cfg.effect);
            let Some(col) = cfg.colors.get(i as usize).copied() else { return };
            let removable = cfg.colors.len() > (e.min_colors as usize).max(1);
            c.open_picker(PickerTarget::EffectColor(i as usize), col, x - 100.0, y, removable);
        })
    });
    let num = |f: fn(&mut lumora_core::EffectConfig, u8)| {
        move |v: f32, done: bool| {
            with(|c| {
                let mut cfg = c.lt.config(&c.selected);
                f(&mut cfg, v.round().clamp(0.0, 100.0) as u8);
                c.apply_config(cfg, done);
            })
        }
    };
    a.on_speed_changed(num(|c, v| c.speed = v));
    a.on_size_changed(num(|c, v| c.size = v));
    a.on_temp_low_changed(num(|c, v| c.temp_low = v));
    a.on_temp_high_changed(num(|c, v| c.temp_high = v));
    a.on_direction_picked(|d| {
        with(|c| {
            let mut cfg = c.lt.config(&c.selected);
            if let Ok(dir) = serde_json::from_value(serde_json::Value::String(d.to_string())) {
                cfg.direction = dir;
                c.apply_config(cfg, true);
            }
        })
    });
    a.on_temp_source_picked(|s| {
        with(|c| {
            let mut cfg = c.lt.config(&c.selected);
            let (lo, hi) = match s.as_str() {
                "gpu" => (40, 80),
                "cpu" => (40, 85),
                _ => (30, 45),
            };
            cfg.temp_source = s.to_string();
            cfg.temp_low = lo;
            cfg.temp_high = hi;
            c.apply_config(cfg, true);
        })
    });
    a.on_brightness_changed(|v, _| {
        with(|c| {
            let v = v.round().clamp(0.0, 100.0) as u8;
            c.lt.snap.brightness = v;
            c.core.set_brightness(v);
            c.mark_modified();
        })
    });
    a.on_setup_cpu_sensor(|| with(dialogs::setup_helper));

    // Color picker
    a.on_picker_changed(|h, s, v| with(|c| c.picker_color(ctl::from_hsv(h, s, v), true)));
    a.on_picker_hex_entered(|t| {
        with(|c| {
            if let Some(col) = lumora_core::Rgb::from_hex(t.trim()) {
                c.picker_color(col, false);
            }
        })
    });
    a.on_picker_swatch(|col| with(|c| c.picker_color(lighting::color_rgb(col), false)));
    a.on_picker_remove(|| with(|c| c.picker_remove()));
    a.on_picker_closed(|| {
        with(|c| {
            c.close_picker();
            c.render_inspector();
            c.render_tiles();
            settings::picker_closed(c);
        })
    });
}
