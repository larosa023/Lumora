//! The settings sheet, the theme and the accent.

use lumora_core::{DemoMode, Rgb, Settings};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::ctl::{with, Ctl, PickerTarget};
use crate::engine_host::{EngineMode, FullAccess};
use crate::{App, AppWindow, Prefs, Theme, ThemeCard};

const THEMES: &[(&str, &str, u32, u32, u32)] = &[
    ("dark", "Ink", 0x0f0e17, 0x1d1b29, 0x0b0a12),
    ("oled", "OLED black", 0x000000, 0x0d0d12, 0x000000),
    ("midnight", "Midnight", 0x0a1020, 0x152038, 0x070c19),
    ("light", "Daylight", 0xe9ebf2, 0xffffff, 0x15141d),
    ("frost", "Frost", 0x2a2a5e, 0x4a4a7e, 0x16162e),
];

const ACCENTS: &[&str] = &["#7c5cff", "#3d6bff", "#00b3ff", "#00c9a7", "#3ddc97", "#ffb000", "#ff5a1f", "#ff3d7f"];

fn hex(v: u32) -> slint::Color {
    slint::Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub fn open(c: &mut Ctl) {
    render(c);
    c.ui().global::<App>().set_settings_open(true);
}

/// Fills the sheet from the current settings.
pub fn render(c: &Ctl) {
    let ui = c.ui();
    let p = ui.global::<Prefs>();
    let s = c.core.settings();
    p.set_themes(ModelRc::new(VecModel::from(
        THEMES
            .iter()
            .map(|(id, name, bg, surface, stage)| ThemeCard {
                id: (*id).into(),
                name: (*name).into(),
                bg: hex(*bg),
                surface: hex(*surface),
                stage: hex(*stage),
            })
            .collect::<Vec<_>>(),
    )));
    p.set_theme(s.theme.clone().into());
    p.set_accents(ModelRc::new(VecModel::from(
        ACCENTS.iter().filter_map(|h| Rgb::from_hex(h)).map(crate::lighting::rgb_color).collect::<Vec<_>>(),
    )));
    p.set_accent(crate::lighting::rgb_color(s.accent));
    p.set_accent_custom(!ACCENTS.iter().any(|h| Rgb::from_hex(h) == Some(s.accent)));
    p.set_accent_follows(s.accent_follows_lighting);
    render_hardware(c);
    p.set_host(s.host.clone().into());
    p.set_port(s.port.to_string().into());
    p.set_demo(
        match s.demo_devices {
            DemoMode::Always => "always",
            DemoMode::Never => "never",
            _ => "auto",
        }
        .into(),
    );
    p.set_fps(s.fps.to_string().into());
    let r = crate::platform::renderer();
    p.set_renderer_restart(r != crate::platform::started_with());
    p.set_renderer(r.into());
    p.set_unit_temp(s.units.temp.clone().into());
    p.set_unit_memory(s.units.memory.clone().into());
    p.set_unit_network(s.units.network.clone().into());
    p.set_tray_icon(s.tray_icon.clone().into());
    p.set_alerts(s.alerts.enabled);
    let f = s.units.temp == "f";
    let to_unit = |v: f32| if f { (v * 9.0 / 5.0 + 32.0).round() } else { v.round() };
    p.set_temp_unit_label(if f { "°F" } else { "°C" }.into());
    p.set_alert_cpu(format!("{}", to_unit(s.alerts.cpu_temp)).into());
    p.set_alert_gpu(format!("{}", to_unit(s.alerts.gpu_temp)).into());
    p.set_alert_ram(format!("{}", s.alerts.ram).into());
    p.set_alert_disk(format!("{}", s.alerts.disk_free).into());
    p.set_overlay_shown(crate::system::overlay_shown());
    p.set_overlay_locked(s.overlay.locked);
    p.set_hotkey_open(s.hotkeys.open.clone().into());
    p.set_hotkey_overlay(s.hotkeys.overlay.clone().into());
    p.set_auto_update(s.check_for_updates);
    p.set_launch_at_login(crate::platform::launch_at_login());
    p.set_start_minimized(s.start_minimized);
    p.set_close_to_tray(s.close_to_tray);
    p.set_about(format!("Lumora Native {}", env!("CARGO_PKG_VERSION")).into());
    crate::dialogs::render_update_status(c, None);
}

pub fn render_hardware(c: &Ctl) {
    let ui = c.ui();
    let p = ui.global::<Prefs>();
    let e = c.core.host.status();
    let fa = c.core.host.full_access();
    p.set_full_access(
        match fa {
            FullAccess::Unsupported => "unsupported",
            FullAccess::Off => "off",
            FullAccess::On => "on",
            FullAccess::NeedsUpdate => "needs_update",
        }
        .into(),
    );
    p.set_full_access_text(
        match fa {
            FullAccess::Off => "Off. Needs a one-time Windows permission.",
            FullAccess::On => "On. Lumora can reach your RAM and motherboard.",
            FullAccess::NeedsUpdate => "On. A newer hardware engine is ready to install.",
            FullAccess::Unsupported => "",
        }
        .into(),
    );
    p.set_bundled(e.bundled);
    let builtin = e.mode != EngineMode::External;
    p.set_builtin(builtin);
    let conn = &c.lt.snap.connection;
    let n = c.lt.snap.devices.iter().filter(|d| !d.virtual_device).count();
    let connected = format!("{:?}", conn.status) == "Connected";
    p.set_status_text(
        if connected {
            if builtin {
                if n == 0 {
                    "The hardware engine is running and looking for devices.".to_string()
                } else {
                    format!("The hardware engine is running and controls {}.", if n == 1 { "one device".to_string() } else { format!("{n} devices") })
                }
            } else {
                format!("Connected to {}. {}.", conn.server, conn.message)
            }
        } else if builtin {
            "The hardware engine is starting.".to_string()
        } else if conn.message.is_empty() {
            "Connecting…".to_string()
        } else {
            conn.message.clone()
        }
        .into(),
    );
}

/// Theme tokens, as in the original stylesheet.
pub fn apply_theme(c: &Ctl) {
    let s = c.core.settings();
    let ui = c.ui();
    let t = ui.global::<Theme>();
    let argb = |v: u32, a: f32| slint::Color::from_argb_u8((a * 255.0) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8);
    let (bg, surface, raised, hover, line, line_soft, text, muted, faint, stage, stage_line) = match s.theme.as_str() {
        "oled" => (0x000000, 0x050507, 0x0d0d12, 0x15151c, 0x1c1c25, 0x121218, 0xecebf5, 0x8f8ca6, 0x5d5a72, 0x000000, 0x15151c),
        "midnight" => (0x0a1020, 0x0e1629, 0x152038, 0x1b2843, 0x233150, 0x19243d, 0xe7ecff, 0x8693b8, 0x56628a, 0x070c19, 0x17213a),
        "light" => (0xe9ebf2, 0xf6f7fb, 0xffffff, 0xeceef5, 0xd6d9e4, 0xe3e6ee, 0x16161f, 0x646880, 0x9a9db0, 0x15141d, 0x2a2838),
        _ => (0x0f0e17, 0x15141e, 0x1d1b29, 0x24222f, 0x2a2838, 0x211f2d, 0xecebf5, 0x8f8ca6, 0x5d5a72, 0x0b0a12, 0x1f1d2b),
    };
    t.set_bg(hex(bg));
    t.set_surface(hex(surface));
    t.set_raised(hex(raised));
    t.set_hover(hex(hover));
    t.set_line(hex(line));
    t.set_line_soft(hex(line_soft));
    t.set_text(hex(text));
    t.set_muted(hex(muted));
    t.set_faint(hex(faint));
    t.set_stage(hex(stage));
    t.set_stage_line(hex(stage_line));
    t.set_light(s.theme == "light");
    if s.theme == "frost" {
        // No blur behind a native window: a deep tinted glass instead.
        t.set_bg(hex(0x17133a));
        t.set_surface(argb(0xffffff, 0.045));
        t.set_raised(argb(0xffffff, 0.08));
        t.set_hover(argb(0xffffff, 0.1));
        t.set_line(argb(0xffffff, 0.1));
        t.set_line_soft(argb(0xffffff, 0.06));
        t.set_stage(argb(0x06060c, 0.55));
        t.set_stage_line(argb(0xffffff, 0.08));
        t.set_muted(argb(0xecebf5, 0.66));
        t.set_faint(argb(0xecebf5, 0.46));
    }
    if !s.accent_follows_lighting {
        t.set_accent(crate::lighting::rgb_color(s.accent));
    }
    // The stage background follows the theme (drawn once things settle).
    crate::ctl::post(|c| c.render_stage_bg(true));
}

/// Saves a change to the settings and applies it everywhere.
pub fn save(c: &mut Ctl, change: impl FnOnce(&mut Settings)) {
    let mut next = c.core.settings();
    change(&mut next);
    match c.core.update_settings(next) {
        Ok((before, after)) => {
            if before.hotkeys != after.hotkeys {
                let failed = crate::platform::register_hotkeys(&after.hotkeys.open, &after.hotkeys.overlay);
                if !failed.is_empty() {
                    c.toast(format!("Another app is already using {}", failed.join(" and ")));
                }
            }
            if before.tray_icon != after.tray_icon && after.tray_icon == "logo" {
                crate::platform::set_tray_icon(None);
            }
            if before.theme != after.theme || before.accent != after.accent || before.accent_follows_lighting != after.accent_follows_lighting {
                c.lt.palette = crate::render::Palette::for_theme(&after.theme);
                c.lt.drop_views();
                apply_theme(c);
                if c.page() == "lighting" {
                    c.render_stage();
                }
            }
            if before.fps != after.fps {
                c.start_timers();
            }
            if before.units != after.units {
                crate::system::units_changed(c);
            }
        }
        Err(e) => c.toast(e),
    }
    render(c);
}

pub fn accent_picked(c: &mut Ctl, col: Rgb) {
    let ui = c.ui();
    ui.global::<Theme>().set_accent(crate::lighting::rgb_color(col));
    ui.global::<Prefs>().set_accent(crate::lighting::rgb_color(col));
}

/// The custom accent is saved once the picker closes.
pub fn picker_closed(c: &mut Ctl) {
    let _ = c;
}

/// "Ctrl+Shift+L" from a key press (None while only modifiers are held).
fn combo(text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Option<String> {
    let ch = text.chars().next()?;
    let key = match ch as u32 {
        0xF704..=0xF71B => format!("F{}", ch as u32 - 0xF704 + 1),
        0xF700 => "ArrowUp".into(),
        0xF701 => "ArrowDown".into(),
        0xF702 => "ArrowLeft".into(),
        0xF703 => "ArrowRight".into(),
        0x20 => "Space".into(),
        0x10..=0x1f | 0x7f => return None,
        _ if ch.is_ascii_alphanumeric() => ch.to_ascii_uppercase().to_string(),
        _ if (0xE000..0xF8FF).contains(&(ch as u32)) => return None,
        _ => return None,
    };
    let mut parts = Vec::new();
    if ctrl {
        parts.push("Ctrl".to_string());
    }
    if alt {
        parts.push("Alt".to_string());
    }
    if shift {
        parts.push("Shift".to_string());
    }
    if meta {
        parts.push("Super".to_string());
    }
    if parts.is_empty() || (parts.len() == 1 && shift) {
        return Some(String::new());
    }
    parts.push(key);
    Some(parts.join("+"))
}

pub fn install(ui: &AppWindow) {
    let p = ui.global::<Prefs>();
    p.on_pick_theme(|id| with(|c| save(c, |s| s.theme = id.to_string())));
    p.on_pick_accent(|col| {
        with(|c| {
            save(c, |s| {
                s.accent = crate::lighting::color_rgb(col);
                s.accent_follows_lighting = false;
            })
        })
    });
    p.on_custom_accent(|x, y| {
        with(|c| {
            let s = c.core.settings();
            c.open_picker(PickerTarget::Accent, s.accent, x - 120.0, y, false);
        })
    });
    p.on_accent_follow(|on| with(|c| save(c, |s| s.accent_follows_lighting = on)));
    p.on_full_access_clicked(|| with(crate::dialogs::full_access_clicked));
    p.on_rescan(|| {
        with(|c| {
            c.core.engine.rescan();
            c.toast("Looking for devices again. This takes a few seconds.");
        })
    });
    p.on_copy_report(|| with(crate::dialogs::copy_report));
    p.on_builtin_changed(|on| with(|c| save(c, |s| s.builtin_engine = on)));
    p.on_host_changed(|t| {
        with(|c| {
            let h = t.trim().to_string();
            save(c, |s| s.host = if h.is_empty() { "127.0.0.1".into() } else { h })
        })
    });
    p.on_port_changed(|t| {
        with(|c| match t.trim().parse::<u16>() {
            Ok(port) if port > 0 => save(c, |s| s.port = port),
            _ => render(c),
        })
    });
    p.on_reconnect(|| with(|c| c.core.engine.reconnect()));
    p.on_demo_changed(|v| {
        with(|c| {
            let mode = match v.as_str() {
                "always" => DemoMode::Always,
                "never" => DemoMode::Never,
                _ => DemoMode::Auto,
            };
            save(c, |s| s.demo_devices = mode)
        })
    });
    p.on_renderer_changed(|v| {
        with(|c| {
            crate::platform::set_renderer(&v);
            render(c);
        })
    });
    p.on_restart(|| with(crate::platform::restart));
    p.on_fps_changed(|v| with(|c| save(c, |s| s.fps = v.parse().unwrap_or(30))));
    p.on_units_changed(|which, v| {
        with(|c| {
            save(c, |s| match which.as_str() {
                "temp" => s.units.temp = v.to_string(),
                "memory" => s.units.memory = v.to_string(),
                _ => s.units.network = v.to_string(),
            })
        })
    });
    p.on_tray_icon_changed(|v| with(|c| save(c, |s| s.tray_icon = v.to_string())));
    p.on_alerts_changed(|on| with(|c| save(c, |s| s.alerts.enabled = on)));
    p.on_alert_field(|key, text| {
        with(|c| {
            let f = c.core.settings().units.temp == "f";
            let n: f32 = text.trim().parse().unwrap_or(f32::NAN);
            let (temp, lo, hi) = match key.as_str() {
                "cpu_temp" | "gpu_temp" => (true, 40.0, 110.0),
                "ram" => (false, 50.0, 100.0),
                _ => (false, 1.0, 50.0),
            };
            let v = if temp && f { (n - 32.0) * 5.0 / 9.0 } else { n };
            if !v.is_finite() || v < lo || v > hi {
                let shown = |x: f32| if temp && f { (x * 9.0 / 5.0 + 32.0).round() } else { x };
                c.toast(format!("Pick a number between {} and {}", shown(lo), shown(hi)));
                render(c);
                return;
            }
            let v = (v * 10.0).round() / 10.0;
            save(c, |s| match key.as_str() {
                "cpu_temp" => s.alerts.cpu_temp = v,
                "gpu_temp" => s.alerts.gpu_temp = v,
                "ram" => s.alerts.ram = v,
                _ => s.alerts.disk_free = v,
            })
        })
    });
    p.on_overlay_changed(|on| with(|c| crate::system::toggle_overlay(c, Some(on))));
    p.on_overlay_lock_changed(|on| with(|c| crate::system::lock_overlay(c, on)));
    p.on_hotkey_key(|which, text, ctrl, alt, shift, meta| {
        with(|c| {
            let clear = text.as_str() == "\u{8}" || text.as_str() == "\u{7f}";
            let value = if clear {
                String::new()
            } else {
                match combo(&text, ctrl, alt, shift, meta) {
                    None => return,
                    Some(s) if s.is_empty() => {
                        c.toast("Hold Ctrl or Alt with the key");
                        return;
                    }
                    Some(s) => s,
                }
            };
            save(c, |s| {
                if which.as_str() == "open" {
                    s.hotkeys.open = value;
                } else {
                    s.hotkeys.overlay = value;
                }
            })
        })
    });
    p.on_check_update(|| with(crate::dialogs::check_update_clicked));
    p.on_auto_update_changed(|on| with(|c| save(c, |s| s.check_for_updates = on)));
    p.on_launch_at_login_changed(|on| {
        with(|c| {
            if let Err(e) = crate::platform::set_launch_at_login(on) {
                c.toast(e);
            }
            render(c);
        })
    });
    p.on_start_minimized_changed(|on| with(|c| save(c, |s| s.start_minimized = on)));
    p.on_close_to_tray_changed(|on| with(|c| save(c, |s| s.close_to_tray = on)));
    p.on_get_openrgb(|| crate::platform::open_url("https://openrgb.org/"));
    let _ = SharedString::default();
}

/// Saves the accent picked in the color picker.
pub fn save_accent(c: &mut Ctl) {
    let ui = c.ui();
    let col = crate::lighting::color_rgb(ui.global::<Prefs>().get_accent());
    save(c, |s| {
        s.accent = col;
        s.accent_follows_lighting = false;
    });
}
