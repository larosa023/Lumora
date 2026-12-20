//! The mini overlay: a small always-on-top window with the main readings and
//! the last 5 or 10 minutes of liquid, CPU and GPU temperatures. It asks the
//! monitor for readings once a second while it's open.

use std::cell::RefCell;
use std::collections::VecDeque;

use lumora_core::monitor::now_ms;
use slint::{ComponentHandle, Color, ModelRc, VecModel};

use crate::ctl::{with, Ctl};
use crate::monitor::SystemEvent;
use crate::{OverlayWindow, OvKey, OvLine};

const SERIES: [(&str, u32); 3] = [("Liq", 0x8b6cff), ("CPU", 0xc9741a), ("GPU", 0x1fa98f)];

#[derive(Default)]
struct Ov {
    win: Option<OverlayWindow>,
    points: VecDeque<(u64, [Option<f32>; 3])>,
    liquid: Option<f32>,
    minutes: u64,
    size: (f32, f32),
    last: Option<SystemEvent>,
    fahrenheit: bool,
}

thread_local! {
    static OV: RefCell<Ov> = RefCell::new(Ov { minutes: 10, size: (210.0, 92.0), ..Default::default() });
}

fn ov<R>(f: impl FnOnce(&mut Ov) -> R) -> R {
    OV.with(|o| f(&mut o.borrow_mut()))
}

fn pos_path() -> std::path::PathBuf {
    crate::core::config_dir().join("native-overlay.json")
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Saved {
    x: i32,
    y: i32,
    minutes: u64,
}

fn load_saved() -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(pos_path()).ok()?).ok()
}

fn save_pos(w: &OverlayWindow) {
    let mut p = w.window().position();
    let minutes = ov(|o| o.minutes);
    // Not where Windows parks a minimized window (far off the screen): that
    // would bring it back somewhere nobody can see it.
    if w.window().is_minimized() || !crate::platform::on_a_screen(p.x, p.y) {
        match load_saved() {
            Some(s) if crate::platform::on_a_screen(s.x, s.y) => p = slint::PhysicalPosition::new(s.x, s.y),
            _ => {
                let _ = std::fs::remove_file(pos_path());
                return;
            }
        }
    }
    let _ = std::fs::write(pos_path(), serde_json::to_vec(&Saved { x: p.x, y: p.y, minutes }).unwrap_or_default());
}

/// Debug: presses the 5/10 minute button.
pub fn press_span() {
    if let Some(w) = ov(|o| o.win.as_ref().map(|w| w.clone_strong())) {
        w.invoke_span_clicked();
    }
}

pub fn shown() -> bool {
    ov(|o| o.win.is_some())
}

/// Shows it again at start if it was open when Lumora closed.
pub fn restore(c: &mut Ctl) {
    if c.core.settings().overlay.shown && !shown() {
        toggle(c, Some(true));
    }
}

pub fn toggle(c: &mut Ctl, show: Option<bool>) {
    let show = show.unwrap_or(!shown());
    if show && !shown() {
        open(c);
    } else if !show && shown() {
        close(c);
    }
    let _ = c.core.edit_settings(|s| s.overlay.shown = show);
    let ui = c.ui();
    ui.global::<crate::Prefs>().set_overlay_shown(show);
    c.render_nav();
    crate::platform::sync_tray(c);
}

fn open(c: &mut Ctl) {
    let Ok(w) = OverlayWindow::new() else { return };
    let locked = c.core.settings().overlay.locked;
    w.set_locked(locked);
    let saved = load_saved();
    if let Some(s) = &saved {
        ov(|o| o.minutes = if s.minutes == 5 { 5 } else { 10 });
    }
    // Where it was, if that's still on a screen; otherwise the top right
    // corner of the main screen.
    match saved.filter(|s| crate::platform::on_a_screen(s.x, s.y)) {
        Some(s) => w.window().set_position(slint::PhysicalPosition::new(s.x, s.y)),
        None => {
            let k = c.ui().window().scale_factor();
            if let Some((_, t, r, _)) = crate::platform::work_area(0, 0) {
                let x = r - (236.0 * k) as i32 - (24.0 * k) as i32;
                w.window().set_position(slint::PhysicalPosition::new(x, t + (24.0 * k) as i32));
            }
        }
    }
    w.on_drag(|| {
        ov(|o| {
            if let Some(w) = &o.win {
                use slint::winit_030::WinitWindowAccessor;
                w.window().with_winit_window(|ww| {
                    let _ = ww.drag_window();
                });
            }
        })
    });
    w.on_lock(|| with(|c| lock(c, true)));
    w.on_close_clicked(|| with(|c| toggle(c, Some(false))));
    w.on_span_clicked(|| {
        ov(|o| o.minutes = if o.minutes == 10 { 5 } else { 10 });
        draw();
        // Saved after letting go of the overlay's state (saving reads it
        // too; doing that inside closed the app).
        if let Some(w) = ov(|o| o.win.as_ref().map(|w| w.clone_strong())) {
            save_pos(&w);
        }
    });
    w.on_chart_size(|wd, h| {
        let differs = OV.with(|o| {
            let Ok(mut o) = o.try_borrow_mut() else { return false };
            let d = (o.size.0 - wd).abs() > 0.5 || (o.size.1 - h).abs() > 0.5;
            o.size = (wd, h);
            d
        });
        if differs {
            crate::ctl::post(|_| draw());
        }
    });
    let _ = w.show();
    // Out of the taskbar; clicks pass through while locked.
    {
        use slint::winit_030::WinitWindowAccessor;
        w.window().with_winit_window(|ww| {
            #[cfg(windows)]
            {
                use slint::winit_030::winit::platform::windows::WindowExtWindows;
                ww.set_skip_taskbar(true);
            }
            let _ = ww.set_cursor_hittest(!locked);
        });
        // It has no title bar to bring it back with, so it doesn't stay
        // minimized (Win+D or "show desktop" can minimize it).
        w.window().on_winit_window_event(|_, ev| {
            if let slint::winit_030::winit::event::WindowEvent::Resized(s) = ev {
                if s.width == 0 || s.height == 0 {
                    slint::Timer::single_shot(std::time::Duration::from_millis(300), || {
                        if let Some(w) = ov(|o| o.win.as_ref().map(|w| w.clone_strong())) {
                            w.window().set_minimized(false);
                        }
                    });
                }
            }
            slint::winit_030::EventResult::Propagate
        });
    }
    // Fill the chart from the history.
    let hist = c.core.monitor.history.lock().unwrap().range(now_ms().saturating_sub(10 * 60_000), 720);
    let f = f_unit(c);
    ov(|o| {
        o.fahrenheit = f;
        o.points = hist.iter().map(|p| (p.at, [p.get("liquid"), p.get("cpu"), p.get("gpu")])).collect();
        o.liquid = hist.iter().rev().find_map(|p| p.get("liquid"));
        o.win = Some(w);
    });
    c.core.monitor.watch("overlay", true);
    if let Some(sample) = c.core.monitor.latest() {
        show_sample(c, &SystemEvent { sample, sensors: c.core.monitor.sensors() });
    }
    draw();
}

fn close(c: &mut Ctl) {
    if let Some(w) = ov(|o| o.win.take()) {
        save_pos(&w);
        let _ = w.hide();
    }
    c.core.monitor.watch("overlay", false);
}

/// Lumora is quitting.
pub fn close_all() {
    if let Some(w) = ov(|o| o.win.take()) {
        save_pos(&w);
        let _ = w.hide();
    }
}

pub fn lock(c: &mut Ctl, on: bool) {
    let _ = c.core.edit_settings(|s| s.overlay.locked = on);
    c.ui().global::<crate::Prefs>().set_overlay_locked(on);
    ov(|o| {
        if let Some(w) = &o.win {
            w.set_locked(on);
            use slint::winit_030::WinitWindowAccessor;
            w.window().with_winit_window(|ww| {
                let _ = ww.set_cursor_hittest(!on);
            });
        }
    });
    if on {
        c.toast("The overlay is locked: clicks go through it. Unlock it in Settings.");
    }
}

pub fn units_changed(c: &mut Ctl) {
    let f = f_unit(c);
    ov(|o| o.fahrenheit = f);
    if let Some(e) = ov(|o| o.last.clone()) {
        show_sample(c, &e);
    }
    draw();
}

pub fn on_sample(c: &mut Ctl, e: &SystemEvent) {
    if !shown() {
        return;
    }
    if let Some(l) = e.sensors.iter().find(|x| x.name == "Liquid") {
        ov(|o| o.liquid = Some(l.value));
    }
    ov(|o| {
        let liquid = o.liquid;
        o.points.push_back((e.sample.at, [liquid, e.sample.cpu.temp, e.sample.gpu.as_ref().and_then(|g| g.temp)]));
        let keep = now_ms().saturating_sub(10 * 60_000 + 15_000);
        while o.points.front().map(|p| p.0 < keep).unwrap_or(false) {
            o.points.pop_front();
        }
        o.last = Some(e.clone());
    });
    show_sample(c, e);
    draw();
}

fn f_unit(c: &Ctl) -> bool {
    c.core.settings().units.temp == "f"
}

fn temp(f: bool, c: Option<f32>) -> String {
    match c {
        None => "\u{2013}".into(),
        Some(c) => format!("{}\u{b0}", (if f { c * 9.0 / 5.0 + 32.0 } else { c }).round() as i32),
    }
}

fn level(c: Option<f32>, warm: f32, hot: f32) -> &'static str {
    match c {
        Some(c) if c >= hot => "hot",
        Some(c) if c >= warm => "warn",
        _ => "",
    }
}

fn show_sample(c: &Ctl, e: &SystemEvent) {
    let units = c.core.settings().units;
    let f = units.temp == "f";
    ov(|o| o.fahrenheit = f);
    let s = &e.sample;
    let pct = |v: Option<f32>| v.map(|v| format!("{}%", v.round() as i32)).unwrap_or_else(|| "\u{2013}".into());
    let rate = |b: f64| {
        let b = b.max(0.0) + 0.0;
        if units.network == "mbs" {
            if b < 1048576.0 { format!("{} KB/s", (b / 1024.0).round()) } else { format!("{:.1} MB/s", b / 1048576.0) }
        } else {
            let bits = b * 8.0;
            if bits < 1e6 { format!("{} Kb", (bits / 1e3).round()) } else { format!("{:.*} Mb", if bits < 1e8 { 1 } else { 0 }, bits / 1e6) }
        }
    };
    let gb = |b: u64| if units.memory == "mb" { format!("{} MB", (b as f64 / 1048576.0).round()) } else { format!("{:.1} GB", b as f64 / 1073741824.0) };
    let down: f64 = s.net.iter().map(|n| n.down).sum();
    let up: f64 = s.net.iter().map(|n| n.up).sum();
    ov(|o| {
        let Some(w) = &o.win else { return };
        w.set_cpu_t(temp(f, s.cpu.temp).into());
        w.set_cpu_t_tone(level(s.cpu.temp, 80.0, 90.0).into());
        w.set_cpu_u(pct(Some(s.cpu.usage)).into());
        let gt = s.gpu.as_ref().and_then(|g| g.temp);
        w.set_gpu_t(temp(f, gt).into());
        w.set_gpu_t_tone(level(gt, 75.0, 85.0).into());
        w.set_gpu_u(pct(s.gpu.as_ref().and_then(|g| g.usage)).into());
        w.set_ram_u(pct(Some(s.memory.percent)).into());
        w.set_ram_u_tone(level(Some(s.memory.percent), 85.0, 95.0).into());
        w.set_ram_g(gb(s.memory.used).into());
        w.set_down(format!("\u{2193}{}", rate(down)).into());
        w.set_up(format!("\u{2191}{}", rate(up)).into());
    });
}

fn draw() {
    ov(|o| {
        let f = o.fahrenheit;
        let Some(w) = &o.win else { return };
        let (cw, ch) = o.size;
        let now = now_ms();
        let span = o.minutes * 60_000;
        let t0 = now.saturating_sub(span);
        let shown: Vec<&(u64, [Option<f32>; 3])> = o.points.iter().filter(|p| p.0 + 10_000 >= t0).collect();
        let present: Vec<usize> = (0..3).filter(|i| shown.iter().any(|p| p.1[*i].is_some())).collect();
        let (mut lo, mut hi) = (f32::MAX, f32::MIN);
        for p in &shown {
            for i in &present {
                if let Some(v) = p.1[*i] {
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
        }
        if lo == f32::MAX {
            lo = 20.0;
            hi = 80.0;
        }
        lo = ((lo - 2.0) / 5.0).floor() * 5.0;
        hi = (lo + 15.0).max(((hi + 2.0) / 5.0).ceil() * 5.0);
        let x = |t: u64| (t as f64 - t0 as f64) as f32 / span as f32 * cw;
        let y = |v: f32| 3.0 / 92.0 * ch + (1.0 - (v - lo) / (hi - lo)) * (86.0 / 92.0 * ch);
        let lines: Vec<OvLine> = present
            .iter()
            .map(|i| {
                let mut d = String::new();
                let mut prev: Option<u64> = None;
                for p in &shown {
                    match p.1[*i] {
                        Some(v) => {
                            let m = if prev.map(|q| p.0 - q > 20_000).unwrap_or(true) { "M" } else { "L" };
                            d.push_str(&format!("{m}{:.1} {:.1} ", x(p.0), y(v)));
                            prev = Some(p.0);
                        }
                        None => prev = None,
                    }
                }
                let c = SERIES[*i].1;
                OvLine { color: Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8), commands: d.into() }
            })
            .collect();
        let keys: Vec<OvKey> = present
            .iter()
            .map(|i| {
                let last = shown.iter().rev().find_map(|p| p.1[*i]);
                let c = SERIES[*i].1;
                OvKey { name: SERIES[*i].0.into(), color: Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8), value: temp(f, last).into() }
            })
            .collect();
        w.set_lines(ModelRc::new(VecModel::from(lines)));
        w.set_keys(ModelRc::new(VecModel::from(keys)));
        w.set_range(format!("{}\u{2013}{}", temp(f, Some(lo)), temp(f, Some(hi))).into());
        w.set_ago(format!("{} min ago", o.minutes).into());
        w.set_span(format!("{}m", o.minutes).into());
    });
}
