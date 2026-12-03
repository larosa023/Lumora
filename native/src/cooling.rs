//! The cooler pages: live readings, the temperature chart, pump and fan
//! curves, the pump screen and lighting, and handing a cooler over from its
//! vendor app (NZXT CAM, iCUE) to Lumora. A port of the original's
//! cooling.js and tempchart.js.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use lumora_core::cooling::curve::{Preset, SpeedSetting};
use lumora_core::cooling::manager::{CoolerState, CoolerView, CurveView};
use lumora_core::cooling::{CoolerConfig, LightMode, LightSpeed, ScreenMode};
use lumora_core::temps::cpu::State as CpuState;
use lumora_core::{EffectConfig, Rgb};
use slint::{ComponentHandle, Color, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::ctl::{post, with, Ctl, PickerTarget};
use crate::dialogs::{self, Spec};
use crate::lighting::{colors_for, labels, rgb_color};
use crate::{
    AppWindow, Banner, ChanCard, ChartData, Cool, CurveData, CurveHandle, FaceReading, FanLight, LegendItem, NavRow,
    Readout, SegItem, Series, Swatch, Tick, TipRow, Toggle,
};

// ---- Constants (the same words and numbers as the original) ------------------------

const PRESETS: [(&str, &str); 3] = [("silent", "Silent"), ("balanced", "Balanced"), ("performance", "Performance")];
const FOLLOW: [(&str, &str); 3] = [("liquid", "Liquid"), ("gpu", "GPU"), ("cpu", "CPU")];
const LIGHT_MODES: [(&str, &str); 5] =
    [("static", "Static"), ("shift", "Color shift"), ("pulse", "Pulse"), ("blink", "Blink"), ("sync", "Match Lumora")];
const SCREEN_MODES: [(&str, &str); 5] = [
    ("temperature", "Temperature"),
    ("liquid", "NZXT built-in"),
    ("color", "Colors"),
    ("image", "Picture"),
    ("unchanged", "Leave as is"),
];
const PALETTE: [&str; 5] = ["#7c5cff", "#00d2ff", "#ff3d8b", "#ffd400", "#3ddc97"];
const FAN_EFFECTS: [&str; 6] = ["static", "breathing", "spectrum", "color_wave", "rainbow_wave", "temperature"];
const READINGS: [(&str, &str); 3] = [("liquid", "Liquid"), ("cpu", "CPU"), ("gpu", "GPU")];
/// The speed case fans are left at when Lumora isn't driving them.
const FAN_SAFE: u8 = 60;

/// The chart's series. Colors checked for color-blind separation against the
/// dark card surface (the same as the original).
const SERIES: [(&str, &str, u32); 3] = [("liquid", "Liquid", 0x8b6cff), ("cpu", "CPU", 0xc9741a), ("gpu", "GPU", 0x1fa98f)];
const SPAN: u64 = 30 * 60 * 1000;
/// Readings further apart than this leave a gap in the line.
const GAP: u64 = 16_000;

fn source_name(s: &str) -> &'static str {
    match s {
        "gpu" => "GPU",
        "cpu" => "CPU",
        _ => "Liquid",
    }
}

fn lower_name(s: &str) -> &'static str {
    match s {
        "gpu" => "GPU",
        "cpu" => "CPU",
        _ => "liquid",
    }
}

fn step_defaults(src: &str) -> (u8, u8) {
    match src {
        "gpu" => (60, 75),
        "cpu" => (65, 80),
        _ => (35, 42),
    }
}

// ---- State ------------------------------------------------------------------------

#[derive(Default)]
struct State {
    views: Vec<CoolerView>,
    /// Which followed temperature's curve is open, by "cooler/channel".
    editing: HashMap<String, String>,
    /// A save waiting to go out, and for which cooler.
    pending: Option<(String, Timer)>,
    dragging: bool,
    /// The handle being dragged: (channel, index).
    held: Option<(String, usize)>,
    // Chart
    history: Vec<lumora_core::temps::HistoryPoint>,
    fetched: Option<Instant>,
    hidden: HashSet<String>,
    hover: f32,
    // Small previews of chosen pictures, by cooler.
    pictures: HashMap<String, slint::Image>,
    // What the models show, so unchanged rows aren't redrawn.
    fp: HashMap<&'static str, String>,
    left_fp: Vec<String>,
    right_fp: Vec<String>,
    left: Option<Rc<VecModel<ChanCard>>>,
    right: Option<Rc<VecModel<ChanCard>>>,
    nav_fp: String,
    /// The cooler on screen, to scroll back up when another one opens.
    shown: String,
    /// Plot sizes in pixels (lines are drawn in pixels).
    curve_size: (f32, f32),
    chart_size: (f32, f32),
    /// Color drags on other devices send at most one change per frame.
    fan_pending: Option<(String, EffectConfig)>,
    fan_timer: Option<Timer>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State { hover: -1.0, curve_size: (500.0, 168.0), chart_size: (900.0, 158.0), ..Default::default() });
}

fn st<R>(f: impl FnOnce(&mut State) -> R) -> R {
    ST.with(|s| f(&mut s.borrow_mut()))
}

// ---- Small helpers ---------------------------------------------------------------

fn is_gpu(c: &CoolerView) -> bool {
    c.kind == "gpu"
}
fn is_fans(c: &CoolerView) -> bool {
    c.kind == "fans"
}
fn is_board(c: &CoolerView) -> bool {
    c.kind == "board"
}
/// Fan headers, one card each: a case fan controller or the motherboard.
fn headers(c: &CoolerView) -> bool {
    is_fans(c) || is_board(c)
}
/// Fan pages: a graphics card, case fan controller or motherboard.
fn fan_only(c: &CoolerView) -> bool {
    is_gpu(c) || headers(c)
}

fn reading(src: &str) -> Option<f32> {
    lumora_core::temps::all().into_iter().find(|r| r.source == src).map(|r| r.celsius)
}

fn temp_of(c: &CoolerView, src: &str) -> Option<f32> {
    if src == "liquid" {
        c.status.as_ref().and_then(|s| s.liquid_c).or_else(|| reading("liquid"))
    } else {
        reading(src)
    }
}

/// The number shown beside a cooler in the sidebar.
fn main_temp(c: &CoolerView) -> Option<f32> {
    temp_of(c, if is_gpu(c) { "gpu" } else { "liquid" })
}

fn fmt(v: Option<f32>, digits: usize) -> String {
    match v {
        Some(v) => format!("{v:.digits$}"),
        None => "\u{2013}".into(),
    }
}

fn fmt_u(v: Option<u32>) -> String {
    v.map(|v| v.to_string()).unwrap_or_else(|| "\u{2013}".into())
}

fn follow_of(ch: &lumora_core::cooling::manager::ChannelView) -> Vec<String> {
    if ch.follow.is_empty() {
        vec!["liquid".into()]
    } else {
        ch.follow.clone()
    }
}

fn seg(items: &[(&str, &str)]) -> Vec<SegItem> {
    items.iter().map(|(v, l)| SegItem { value: (*v).into(), label: (*l).into(), icon: "".into() }).collect()
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn hex_color(h: &str) -> Color {
    Rgb::from_hex(h).map(rgb_color).unwrap_or(Color::from_rgb_u8(0, 0, 0))
}

fn cooler_id(sel: &str) -> Option<&str> {
    sel.strip_prefix("cooler:")
}

fn selected(c: &Ctl) -> Option<CoolerView> {
    let id = cooler_id(&c.selected)?.to_string();
    st(|s| s.views.iter().find(|v| v.id == id).cloned())
}

/// Every channel gets its list of curves (older coolers send just one).
fn normalize(mut views: Vec<CoolerView>) -> Vec<CoolerView> {
    for v in &mut views {
        for ch in &mut v.channels {
            if ch.curves.is_empty() {
                ch.curves.push(CurveView {
                    source: "liquid".into(),
                    setting: ch.setting.clone(),
                    table: ch.table.clone(),
                    range: ch.range,
                    missing: false,
                    duty: None,
                });
            }
        }
    }
    views
}

/// The curve being edited on a channel: one per temperature it can follow.
fn edited_index(editing: &HashMap<String, String>, c: &CoolerView, ch: &lumora_core::cooling::manager::ChannelView) -> usize {
    let follow = follow_of(ch);
    let want = editing.get(&format!("{}/{}", c.id, ch.id));
    let src = match want {
        Some(w) if follow.contains(w) => w.clone(),
        _ => follow[0].clone(),
    };
    ch.curves.iter().position(|x| x.source == src).unwrap_or(0)
}

fn mode_of(s: &SpeedSetting) -> &'static str {
    match s {
        SpeedSetting::Preset { preset: Preset::Silent } => "silent",
        SpeedSetting::Preset { preset: Preset::Balanced } => "balanced",
        SpeedSetting::Preset { preset: Preset::Performance } => "performance",
        SpeedSetting::Fixed { .. } => "fixed",
        SpeedSetting::Custom { .. } => "custom",
        SpeedSetting::Auto => "auto",
        SpeedSetting::Steps { .. } => "steps",
    }
}

fn config_of(c: &CoolerView) -> CoolerConfig {
    let mut cfg = CoolerConfig {
        takeover: c.takeover,
        leave_speeds: c.leave_speeds,
        ..Default::default()
    };
    for ch in &c.channels {
        for cv in &ch.curves {
            cfg.speeds.insert(CoolerConfig::speed_key(&ch.id, &cv.source), cv.setting.clone());
        }
        cfg.follow.insert(ch.id.clone(), follow_of(ch).join(","));
    }
    if let Some(s) = &c.screen {
        cfg.screen = s.settings.clone();
    }
    if let Some(l) = &c.light {
        cfg.light = l.clone();
    }
    cfg
}

/// Same maths as the core, for instant feedback while dragging.
pub fn local_table(points: &[(u8, u8)], min: u8, (t0, t1): (u8, u8)) -> Vec<u8> {
    let mut pts: Vec<(u8, u8)> = points.iter().map(|&(t, d)| (t, d.min(100))).collect();
    pts.push((t1, 100));
    pts.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut norm: Vec<(u8, u8)> = Vec::new();
    for (t, d) in pts {
        if let Some(&(lt, ld)) = norm.last() {
            if t == lt {
                continue;
            }
            if ld >= 100 {
                break;
            }
            norm.push((t, d.max(ld)));
        } else {
            norm.push((t, d));
        }
    }
    let mut out = Vec::new();
    for t in t0..=t1 {
        let mut v = norm.last().map(|p| p.1).unwrap_or(100) as f32;
        if t <= norm[0].0 {
            v = norm[0].1 as f32;
        } else {
            for k in 0..norm.len().saturating_sub(1) {
                let (a, da) = norm[k];
                let (b, db) = norm[k + 1];
                if t >= a && t <= b {
                    v = (da as f32 + (t - a) as f32 / (b - a) as f32 * (db as f32 - da as f32)).round();
                    break;
                }
            }
        }
        out.push((v as u8).clamp(min, 100));
    }
    out
}

fn seed_points(cv: &CurveView) -> Vec<(u8, u8)> {
    let (t0, t1) = cv.range;
    let step = (t1 - t0) as f32 / 7.0;
    (1..=5)
        .map(|k| {
            let t = (t0 as f32 + step * k as f32 * 1.15).round() as u8;
            let d = cv.table.get((t - t0) as usize).copied().unwrap_or(100);
            (t, d)
        })
        .collect()
}

// ---- Events --------------------------------------------------------------------------

pub fn on_coolers(c: &mut Ctl, views: Vec<CoolerView>) {
    let views = normalize(views);
    let busy = st(|s| {
        if s.dragging || s.pending.is_some() {
            // Mid-edit: take the live numbers only.
            for v in &mut s.views {
                if let Some(n) = views.iter().find(|n| n.id == v.id) {
                    v.status = n.status.clone();
                    v.state = n.state;
                    for (ch, nch) in v.channels.iter_mut().zip(&n.channels) {
                        for (cv, ncv) in ch.curves.iter_mut().zip(&nch.curves) {
                            cv.missing = ncv.missing;
                            cv.duty = ncv.duty;
                        }
                    }
                }
            }
            true
        } else {
            s.views = views;
            false
        }
    });
    render_nav_if_changed(c);
    if c.page() == "cooler" && c.window_visible {
        if busy {
            render_live(c);
        } else {
            render_page(c);
            render_head(c);
        }
    }
}

fn render_nav_if_changed(c: &mut Ctl) {
    let fp = format!("{:?}", nav_rows(c));
    if st(|s| std::mem::replace(&mut s.nav_fp, fp.clone()) != fp) {
        c.render_nav();
    }
}

// ---- Sidebar -----------------------------------------------------------------------

pub fn nav_rows(c: &Ctl) -> Vec<NavRow> {
    let _ = c;
    let views = st(|s| s.views.clone());
    if views.is_empty() {
        return Vec::new();
    }
    let mut rows = vec![NavRow { kind: "group".into(), name: "Cooler control".into(), ..Default::default() }];
    for v in &views {
        let live = v.state == CoolerState::Active
            && if headers(v) { v.status.as_ref().and_then(|s| s.fan_duty).is_some() } else { main_temp(v).is_some() };
        let (badge, muted) = if live {
            if headers(v) {
                (format!("{}%", v.status.as_ref().and_then(|s| s.fan_duty).unwrap_or(0)), false)
            } else {
                (format!("{}\u{b0}", fmt(main_temp(v), if is_gpu(v) { 0 } else { 1 })), false)
            }
        } else if v.takeover && v.needs_restart {
            ("Restart".into(), true)
        } else if v.takeover && v.needs_setup {
            ("Setup".into(), true)
        } else if v.takeover {
            ("\u{2026}".into(), true)
        } else if is_gpu(v) {
            ("Driver".into(), true)
        } else if is_board(v) {
            ("BIOS".into(), true)
        } else {
            let app = v.owner_app.clone().unwrap_or_else(|| "Off".into());
            (app.trim_start_matches("NZXT ").trim_start_matches("Corsair ").to_string(), true)
        };
        let name = strip_year(&v.name);
        rows.push(NavRow {
            kind: "item".into(),
            id: format!("cooler:{}", v.id).into(),
            name: name.into(),
            icon: "cooler".into(),
            badge: badge.into(),
            badge_muted: muted,
            ..Default::default()
        });
    }
    rows
}

/// "Kraken Elite (2023)" → "Kraken Elite".
fn strip_year(name: &str) -> String {
    let b = name.as_bytes();
    if b.len() > 7 && name.ends_with(')') && &name[name.len() - 7..name.len() - 5] == " (" && b[b.len() - 5..b.len() - 1].iter().all(u8::is_ascii_digit) {
        name[..name.len() - 7].to_string()
    } else {
        name.to_string()
    }
}

// ---- Header & takeover ---------------------------------------------------------------

pub fn render_head(c: &Ctl) {
    let ui = c.ui();
    let k = ui.global::<Cool>();
    let Some(v) = selected(c) else {
        k.set_title("Cooler".into());
        k.set_sub("Looking for it\u{2026}".into());
        return;
    };
    k.set_title(v.name.clone().into());
    let mut bits = vec![v.vendor.clone()];
    if let Some(f) = &v.firmware {
        bits.push(format!("firmware {f}"));
    }
    if let Some(s) = &v.screen {
        bits.push(format!("{}\u{d7}{} screen", s.width, s.height));
    }
    k.set_sub(bits.into_iter().filter(|b| !b.is_empty()).collect::<Vec<_>>().join(", ").into());
    k.set_takeover_label(if fan_only(&v) { "Lumora controls the fans" } else { "Run by Lumora" }.into());
    k.set_takeover(v.takeover);
}

/// What Lumora takes over on this cooler, in words.
fn parts(c: &CoolerView) -> &'static str {
    if c.leave_speeds {
        return if c.screen.is_some() {
            "screen"
        } else if c.light.is_some() {
            "lighting"
        } else {
            "readings"
        };
    }
    if c.screen.is_some() {
        "pump, fans and screen"
    } else if c.light.is_some() {
        "pump, fans and lighting"
    } else {
        "pump and fans"
    }
}

fn older_helper(c: &CoolerView) -> bool {
    c.message.contains("older version")
}

/// Runs the setup (helper or access driver) from a dialog, then takes over.
fn setup_then_take(c: &mut Ctl, id: String, driver: bool, done_toast: &'static str) {
    let ui = c.ui();
    ui.global::<crate::Dlg>().set_primary("Setting up\u{2026}".into());
    dialogs::busy(c, true);
    let host = c.core.host.clone();
    std::thread::spawn(move || {
        let r = if driver { host.install_cooler_driver() } else { host.install_cpu_sensor() };
        post(move |c| {
            dialogs::busy(c, false);
            match r {
                Ok(()) => {
                    c.toast(done_toast);
                    dialogs::close(c);
                    set_takeover(c, &id, true);
                    if !driver {
                        crate::system::helper_ready(c);
                    }
                }
                Err(e) => {
                    let ui = c.ui();
                    ui.global::<crate::Dlg>().set_primary("Try again".into());
                    ui.global::<crate::Dlg>().set_text2(format!("Setup didn\u{2019}t finish: {e}").into());
                }
            }
        });
    });
}

fn set_takeover(c: &mut Ctl, id: &str, on: bool) {
    update(c, id, |v| v.takeover = on, 0);
}

/// For checking the page without clicking (screenshots).
pub fn take_over_now(c: &mut Ctl, id: &str) {
    set_takeover(c, id, true);
}

fn ask_takeover(c: &mut Ctl, v: &CoolerView) {
    let id = v.id.clone();
    let (title, text, text2, primary, setup): (String, String, String, String, Option<(bool, &'static str)>) = if is_gpu(v) {
        (
            format!("Let Lumora control the {} fans?", v.name),
            if v.needs_setup {
                "NVIDIA only lets programs with admin rights set fan speeds, so Lumora sets them through its small helper (the same one that reads the CPU temperature). One Windows permission prompt sets it up or updates it.".into()
            } else {
                "Lumora will set the fan speed from the GPU temperature, following your curve.".into()
            },
            "Close MSI Afterburner or any other fan tool first, or they will fight over the fans. Whenever Lumora closes (or you turn this off), the fans go straight back to the NVIDIA driver\u{2019}s own control.".into(),
            if v.needs_setup { "Set up and control them" } else { "Let Lumora control them" }.into(),
            v.needs_setup.then_some((false, "Helper ready. Lumora takes over the fans within a few seconds.")),
        )
    } else if is_board(v) {
        (
            "Let Lumora control your motherboard fans?".into(),
            if v.needs_setup {
                "Motherboard fan headers can only be set with admin rights, so Lumora uses its small helper (the same one that reads the CPU temperature), the way LibreHardwareMonitor does. One Windows permission prompt sets it up or updates it.".into()
            } else {
                "Every header starts on \u{201c}BIOS\u{201d}, so nothing changes until you pick a curve for one. Then Lumora sets that header live from the temperature you choose.".into()
            },
            "Turn off fan control in Armoury Crate / Fan Xpert (or any other fan tool) for the headers you give Lumora, or they\u{2019}ll fight. Whenever Lumora closes or you switch this off, every header goes straight back to its BIOS setting.".into(),
            if v.needs_setup { "Set up and continue" } else { "Let Lumora control them" }.into(),
            v.needs_setup.then_some((false, "Helper ready. Your fan headers show up within a few seconds.")),
        )
    } else if is_fans(v) {
        let app = v.owner_app.clone().unwrap_or_else(|| "NZXT CAM".into());
        (
            "Let Lumora control your case fans?".into(),
            if v.owner_running {
                format!("{app} is running right now and also sets these fans. Quit it from the system tray first (or turn off its fan control), or the two apps will keep overriding each other.")
            } else {
                "Lumora will set each fan live from the temperature you pick (the AIO liquid, CPU or GPU), following your curve.".into()
            },
            format!("The controller can\u{2019}t store curves, so the fans only follow them while Lumora runs. Whenever Lumora closes or you turn this off, they\u{2019}re left at {FAN_SAFE}% so they\u{2019}re never stuck slow. The lighting isn\u{2019}t affected."),
            "Let Lumora control them".into(),
            None,
        )
    } else {
        let app = v.owner_app.clone().unwrap_or_else(|| "its own app".into());
        let running = format!("{app} is running right now. Quit it from the system tray first (and turn off its \u{201c}start with Windows\u{201d} option), or the two apps will keep overriding each other.");
        if v.needs_setup {
            (
                format!("Set up {} {}?", v.vendor, v.name),
                format!("Lumora needs the small UsbDk access driver and its own helper (which uses UsbDk with admin rights) to reach this cooler. One Windows permission prompt installs both, and neither replaces the cooler\u{2019}s own driver, so {app} still works whenever Lumora isn\u{2019}t running the cooler."),
                if v.owner_running { running } else { format!("Then Lumora runs the {}. You can hand it back any time.", parts(v)) },
                "Set up and run it".into(),
                Some((true, "Access driver installed. If the cooler doesn\u{2019}t connect within a minute, restart your PC once.")),
            )
        } else {
            (
                format!("Let Lumora run {}?", v.name),
                if v.owner_running { running } else { format!("Lumora will run the {}. {app} isn\u{2019}t running, so nothing will get in the way.", parts(v)) },
                "Your cooler stores its fan curves, so it keeps following them even when Lumora is closed. You can hand it back any time.".into(),
                "Let Lumora run it".into(),
                None,
            )
        }
    };
    dialogs::show(
        c,
        Spec { kind: "confirm", title, text, text2, steps: Vec::new(), primary, secondary: "Cancel".into() },
        move |c| match setup {
            Some((driver, toast)) => setup_then_take(c, id.clone(), driver, toast),
            None => {
                dialogs::close(c);
                set_takeover(c, &id, true);
            }
        },
        |c| {
            dialogs::close(c);
            render_head(c);
        },
    );
}

fn takeover_switch(c: &mut Ctl, on: bool) {
    let Some(v) = selected(c) else { return };
    if on {
        ask_takeover(c, &v);
    } else {
        set_takeover(c, &v.id, false);
        c.toast(if is_gpu(&v) {
            format!("The NVIDIA driver runs the {} fans again", v.name)
        } else {
            format!("{} is back with {}", v.name, v.owner_app.clone().unwrap_or_else(|| "its own app".into()))
        });
    }
}

// ---- Saving -----------------------------------------------------------------------

/// Applies a change locally right away and saves it `wait` ms later (0: now).
fn update(c: &mut Ctl, id: &str, mutate: impl FnOnce(&mut CoolerView), wait: u64) {
    // A save for another cooler goes out first.
    let other = st(|s| s.pending.as_ref().map(|(p, _)| p.clone()).filter(|p| p != id));
    if let Some(p) = other {
        save(c, &p);
    }
    st(|s| {
        if let Some(v) = s.views.iter_mut().find(|v| v.id == id) {
            mutate(v);
        }
    });
    if wait == 0 {
        save(c, id);
    } else {
        let t = Timer::default();
        let key = id.to_string();
        t.start(TimerMode::SingleShot, Duration::from_millis(wait), move || {
            let key = key.clone();
            with(move |c| save(c, &key));
        });
        st(|s| s.pending = Some((id.to_string(), t)));
    }
}

fn save(c: &mut Ctl, id: &str) {
    st(|s| s.pending = None);
    let Some(cfg) = st(|s| s.views.iter().find(|v| v.id == id).map(config_of)) else { return };
    match c.core.set_cooler_config(id, cfg) {
        Ok(views) => {
            let views = normalize(views);
            st(|s| {
                if !s.dragging {
                    s.views = views;
                }
            });
        }
        Err(e) => c.toast(e),
    }
    render_nav_if_changed(c);
    if c.page() == "cooler" {
        render_page(c);
        render_head(c);
    }
}

// ---- The page ------------------------------------------------------------------------

fn notice(c: &Ctl, title: &str, text: &str, button: &str, extra: bool) {
    let ui = c.ui();
    let k = ui.global::<Cool>();
    k.set_mode("notice".into());
    k.set_notice_title(title.into());
    k.set_notice_text(text.into());
    k.set_notice_button(button.into());
    k.set_notice_extra(extra);
}

pub fn render_page(c: &mut Ctl) {
    if st(|s| s.views.is_empty()) {
        let views = normalize(c.core.cooling.views());
        st(|s| s.views = views);
    }
    let Some(v) = selected(c) else {
        notice(c, "Looking for this cooler\u{2026}", "It shows up here as soon as Lumora finds it again.", "", false);
        return;
    };
    if st(|s| std::mem::replace(&mut s.shown, v.id.clone()) != v.id) {
        c.ui().global::<Cool>().set_scroll_y(0.0);
    }
    let app = v.owner_app.clone().unwrap_or_else(|| "its own app".into());
    if !v.takeover {
        if is_gpu(&v) {
            return notice(c, "The NVIDIA driver runs these fans", "Lumora isn\u{2019}t touching them, so they work exactly as they always have. Let Lumora control them to set your own fan curve on the GPU temperature. It\u{2019}s optional, and you can hand them back any time.", "Let Lumora control the fans", false);
        }
        if is_board(&v) {
            return notice(c, "Your BIOS runs these fan headers", "Lumora isn\u{2019}t touching them, so they follow your BIOS fan settings exactly as before. Let Lumora control them to give any header its own curve on the CPU, GPU or AIO liquid temperature (the way LibreHardwareMonitor does). Every header starts on \u{201c}BIOS\u{201d}, so nothing changes until you pick a curve, and they all go back to the BIOS whenever Lumora closes.", "Let Lumora control the fans", false);
        }
        if is_fans(&v) {
            let a = v.owner_app.clone().unwrap_or_else(|| "NZXT CAM".into());
            return notice(c, "Lumora isn\u{2019}t controlling these fans", &format!("Their speed is left to {a} (or whatever it was last set to). Let Lumora control them to give each fan its own curve on the AIO liquid, CPU or GPU temperature. It\u{2019}s optional, the lighting isn\u{2019}t affected, and you can switch it off any time."), "Let Lumora control the fans", false);
        }
        return notice(c, &format!("{app} runs this cooler"), &format!("Lumora isn\u{2019}t touching it, so {app} keeps the {} exactly as you set them. Let Lumora run it to see live temperatures and set your own curves here.", parts(&v)), "Let Lumora run this cooler", false);
    }
    if v.needs_setup {
        if is_gpu(&v) || is_board(&v) {
            let msg = if v.message.is_empty() { "Setting fan speeds needs Lumora\u{2019}s helper with admin rights.".to_string() } else { v.message.clone() };
            let who = if is_board(&v) { "your BIOS" } else { "the NVIDIA driver" };
            return notice(
                c,
                if older_helper(&v) { "Update Lumora\u{2019}s helper" } else { "One-time setup needed" },
                &format!("{msg} Until then {who} keeps running the fans."),
                if older_helper(&v) { "Update the helper" } else { "Set up" },
                false,
            );
        }
        if older_helper(&v) {
            return notice(c, "Update Lumora\u{2019}s helper", &v.message, "Update the helper", false);
        }
        return notice(c, "One-time setup needed", &format!("Lumora needs two small pieces to reach this cooler: the UsbDk access driver and Lumora\u{2019}s helper, which uses it with admin rights (UsbDk only answers admin programs). One Windows permission prompt installs both. Neither replaces the cooler\u{2019}s own driver, so {app} still works whenever Lumora isn\u{2019}t running it."), "Set up", false);
    }
    if v.needs_restart && !v.message.is_empty() && !v.message.starts_with("Setup is done") {
        return notice(c, "Lumora can\u{2019}t reach this cooler yet", &v.message, "", true);
    }
    if v.needs_restart {
        let tail = v.owner_app.as_ref().map(|a| format!(", and {a} keeps working whenever Lumora isn\u{2019}t running it")).unwrap_or_default();
        return notice(c, "One restart to finish", &format!("The access driver is installed. Windows connects it to the cooler at the next start, so restart your PC once. After that Lumora finds the cooler on its own{tail}."), "", false);
    }
    c.ui().global::<Cool>().set_mode("page".into());
    render_full(c, &v);
}

/// Just the live numbers (while something is being dragged).
fn render_live(c: &mut Ctl) {
    let Some(v) = selected(c) else { return };
    if c.ui().global::<Cool>().get_mode() != "page" {
        return;
    }
    render_readouts(c, &v);
    render_chart(c, false);
}

fn render_full(c: &mut Ctl, v: &CoolerView) {
    let ui = c.ui();
    let k = ui.global::<Cool>();
    // Banners
    let mut banners = Vec::new();
    let owner = v.owner_running.then(|| {
        format!("{} is running and will keep overriding Lumora. Quit it fully: right-click its icon in the system tray and choose Exit.", v.owner_app.clone().unwrap_or_default())
    });
    if v.state == CoolerState::Error {
        banners.push(Banner { text: v.message.clone().into(), error: true });
        if let Some(o) = &owner {
            banners.push(Banner { text: o.clone().into(), error: false });
        }
    } else if let Some(o) = &owner {
        banners.push(Banner { text: o.clone().into(), error: false });
    } else if v.state == CoolerState::Connecting {
        banners.push(Banner { text: "Connecting to the cooler\u{2026}".into(), error: false });
    }
    if !v.notice.is_empty() {
        banners.push(Banner { text: v.notice.clone().into(), error: false });
    }
    if changed("banners", format!("{banners:?}")) {
        k.set_banners(model(banners));
    }
    render_readouts(c, v);
    render_chart(c, false);

    // Speed cards
    k.set_even(headers(v));
    let show_speeds = !v.channels.is_empty() && !fan_only(v);
    k.set_show_speeds(show_speeds);
    k.set_speeds_on(!v.leave_speeds);
    let what = if v.screen.is_some() { "lighting and screen" } else { "lighting" };
    k.set_speeds_hint(
        if !v.leave_speeds {
            format!("Turn this off and Lumora only runs the {what}. It won\u{2019}t touch the pump or fan speeds.")
        } else {
            "Lumora is leaving the pump and fans alone. They keep the speeds already set on the cooler (the last curve it was given, or its own defaults). Readings still show above.".to_string()
        }
        .into(),
    );
    let editing = st(|s| s.editing.clone());
    let cards: Vec<(ChanCard, String)> = if v.leave_speeds && !fan_only(v) {
        Vec::new()
    } else {
        let plugged = v.status.as_ref().map(|s| s.fans_connected.clone()).unwrap_or_default();
        let known = plugged.iter().any(|p| *p);
        v.channels
            .iter()
            .enumerate()
            .filter(|(i, _)| !headers(v) || !known || plugged.get(*i).copied().unwrap_or(true))
            .map(|(_, ch)| channel_card(v, ch, &editing))
            .collect()
    };
    let (left, right): (Vec<_>, Vec<_>) = if headers(v) {
        let mut l = Vec::new();
        let mut r = Vec::new();
        for (i, card) in cards.into_iter().enumerate() {
            if i % 2 == 0 { l.push(card) } else { r.push(card) }
        }
        (l, r)
    } else {
        (cards, Vec::new())
    };
    st(|s| {
        sync_cards(s.left.as_ref().unwrap(), &mut s.left_fp, left);
        sync_cards(s.right.as_ref().unwrap(), &mut s.right_fp, right);
    });
    render_screen(c, v);
    render_light(c, v);
    render_fans(c, v);
}

fn changed(key: &'static str, fp: String) -> bool {
    st(|s| s.fp.get(key) != Some(&fp) && {
        s.fp.insert(key, fp);
        true
    })
}

fn sync_cards(m: &Rc<VecModel<ChanCard>>, fps: &mut Vec<String>, items: Vec<(ChanCard, String)>) {
    for (i, (card, fp)) in items.iter().enumerate() {
        if i < m.row_count() {
            if fps.get(i) != Some(fp) {
                m.set_row_data(i, card.clone());
            }
        } else {
            m.push(card.clone());
        }
    }
    while m.row_count() > items.len() {
        m.remove(m.row_count() - 1);
    }
    *fps = items.into_iter().map(|(_, f)| f).collect();
}

fn render_readouts(c: &Ctl, v: &CoolerView) {
    let s = v.status.clone().unwrap_or_default();
    let tile = |key: &str, label: &str, value: String, unit: &str, sub: String, big: bool| Readout {
        key: key.into(),
        label: label.into(),
        value: value.into(),
        unit: unit.into(),
        sub: sub.into(),
        big,
    };
    let list: Vec<Readout> = if is_gpu(v) {
        vec![
            tile("gpu", "GPU", fmt(temp_of(v, "gpu"), 0), "\u{b0}C", "The temperature these fans follow.".into(), true),
            tile(
                "fan",
                "Fans",
                fmt(s.fan_duty.map(|d| d as f32), 0),
                "%",
                if v.leave_speeds { "Set by the NVIDIA driver" } else { "Set by Lumora" }.into(),
                false,
            ),
        ]
    } else if headers(v) {
        let known = s.fans_connected.iter().any(|p| *p);
        v.channels
            .iter()
            .enumerate()
            .filter(|(i, _)| !(is_board(v) && known && !s.fans_connected[*i]))
            .map(|(i, ch)| {
                let plugged = s.fans_connected.get(i).copied();
                tile(
                    &ch.id,
                    &ch.name,
                    if plugged == Some(false) { "\u{2013}".into() } else { fmt_u(s.fan_rpms.get(i).copied()) },
                    "rpm",
                    if plugged == Some(false) {
                        "Nothing plugged in".into()
                    } else {
                        s.fan_duties.get(i).map(|d| format!("{d}% duty")).unwrap_or_default()
                    },
                    false,
                )
            })
            .collect()
    } else {
        let pump_sub = match s.pump_duty {
            Some(d) => format!("{d}% duty"),
            None => match s.pump_mode.as_deref() {
                Some("quiet") => "Silent mode".into(),
                Some("balanced") => "Balanced mode".into(),
                Some("performance") => "Performance mode".into(),
                _ => String::new(),
            },
        };
        let fan_sub = match s.fan_duty {
            Some(d) => format!("{d}% duty"),
            None if s.fan_rpms.len() > 1 => s.fan_rpms.iter().enumerate().map(|(i, r)| format!("Fan {}: {r}", i + 1)).collect::<Vec<_>>().join(" \u{b7} "),
            None => String::new(),
        };
        let mut l = vec![
            tile(
                "liquid",
                "Liquid",
                fmt(s.liquid_c, 1),
                "\u{b0}C",
                if s.fault { "The cooler reports a fault. Check its SATA power cable." } else { "Your CPU heats the liquid; the radiator cools it." }.into(),
                true,
            ),
            tile("pump", "Pump", fmt_u(s.pump_rpm), "rpm", pump_sub, false),
        ];
        if v.channels.iter().any(|ch| ch.id == "fan") {
            l.push(tile("fan", "Radiator fans", fmt_u(s.fan_rpm), "rpm", fan_sub, false));
        }
        l
    };
    if changed("readouts", format!("{list:?}")) {
        c.ui().global::<Cool>().set_readouts(model(list));
    }
}

fn channel_card(
    v: &CoolerView,
    ch: &lumora_core::cooling::manager::ChannelView,
    editing: &HashMap<String, String>,
) -> (ChanCard, String) {
    let cv = &ch.curves[edited_index(editing, v, ch)];
    let mode = mode_of(&cv.setting);
    let follow = follow_of(ch);
    let src = cv.source.clone();
    let info = |s: &str| ch.curves.iter().find(|x| x.source == s);
    let duty_of = |s: &str| info(s).and_then(|x| x.duty);
    let missing = |s: &str| info(s).map(|x| x.missing).unwrap_or(false);
    let label = |s: &str| if s == "liquid" { "AIO liquid".to_string() } else { lower_name(s).to_string() };
    let modes = matches!(ch.kind, lumora_core::cooling::family::ChannelKind::Modes);
    let mut card = ChanCard { id: ch.id.clone().into(), name: ch.name.clone().into(), active: mode.into(), ..Default::default() };
    let mut seg_items: Vec<(&str, &str)> = Vec::new();
    if is_board(v) && !modes {
        seg_items.push(("auto", "BIOS"));
    }
    seg_items.extend(PRESETS);
    if modes {
        seg_items.push(("steps", "By temp"));
    } else {
        seg_items.push(("fixed", "Fixed"));
        seg_items.push(("custom", "Custom"));
    }
    let follow_toggles: Vec<Toggle> =
        FOLLOW.iter().map(|(val, l)| Toggle { value: (*val).into(), label: (*l).into(), on: follow.iter().any(|f| f == val) }).collect();
    let tabs: Vec<SegItem> = follow
        .iter()
        .map(|s| {
            let d = if modes { None } else { duty_of(s) };
            SegItem {
                value: s.clone().into(),
                label: match d {
                    Some(d) => format!("{} \u{b7} {d}%", source_name(s)),
                    None => source_name(s).to_string(),
                }
                .into(),
                icon: "".into(),
            }
        })
        .collect();
    let hint: String;
    if modes {
        if mode != "steps" {
            hint = "This pump has three built-in speeds, and the cooler fine-tunes within each one by itself. Choose \u{201c}By temp\u{201d} to have Lumora switch between them as things warm up.".into();
        } else {
            let (lo, hi) = cv.range;
            let (balanced, performance) = match cv.setting {
                SpeedSetting::Steps { balanced, performance } => (balanced, performance),
                _ => step_defaults(&src),
            };
            card.show_follow = true;
            card.show_tabs = follow.len() > 1;
            card.tabs_label = "Editing".into();
            card.steps = true;
            card.balanced = balanced as f32;
            card.bal_min = (lo + 1) as f32;
            card.bal_max = (hi - 2) as f32;
            card.performance = performance as f32;
            card.perf_min = (lo + 2) as f32;
            card.perf_max = (hi - 1) as f32;
            card.show_curve = true;
            let mode_name = |d: u8| if d >= 80 { "Performance" } else if d >= 50 { "Balanced" } else { "Silent" };
            let asks: Vec<u8> = follow.iter().filter_map(|s| duty_of(s)).collect();
            let now = asks.iter().max().map(|d| mode_name(*d));
            hint = if follow.iter().all(|s| missing(s)) {
                format!("There\u{2019}s no {} reading right now, so the pump stays on Balanced until one arrives.", follow.iter().map(|s| lower_name(s)).collect::<Vec<_>>().join(" or "))
            } else {
                format!(
                    "Silent below {balanced} \u{b0}C, Balanced from {balanced} \u{b0}C, Performance from {performance} \u{b0}C{}. {}It only drops back a mode once the temperature is a full degree below the switch point. Lumora switches the modes, so this works while Lumora runs; when it closes the pump stays on Balanced.",
                    if follow.len() > 1 { " (on whichever temperature asks for more)".to_string() } else { format!(" {}", lower_name(&src)) },
                    now.map(|n| format!("Right now: {n}. ")).unwrap_or_default()
                )
            };
        }
    } else {
        let full = cv.range.1;
        let live = follow.iter().any(|s| s != "liquid");
        let miss: Vec<&String> = follow.iter().filter(|s| *s != "liquid" && missing(s)).collect();
        let mut h = if is_board(v) {
            let gone: Vec<&String> = follow.iter().filter(|s| missing(s)).collect();
            if mode == "auto" {
                "Your BIOS runs this header (its Q-Fan / Smart Fan setting), exactly as before. Pick a curve above to have Lumora set it instead.".to_string()
            } else if gone.len() == follow.len() {
                format!(
                    "There\u{2019}s no {} reading right now{}, so the BIOS runs this header until one arrives.",
                    gone.iter().map(|s| label(s)).collect::<Vec<_>>().join(" or "),
                    if gone.iter().any(|s| *s == "cpu") {
                        " (CPU temperature needs its one-time setup)"
                    } else if gone.iter().any(|s| *s == "liquid") {
                        " (the liquid comes from an AIO cooler Lumora runs)"
                    } else {
                        ""
                    }
                )
            } else {
                format!(
                    "Lumora sets this header live from the {} temperature{}. Never below {}%. When Lumora closes, it goes straight back to your BIOS setting.",
                    follow.iter().map(|s| label(s)).collect::<Vec<_>>().join(" and "),
                    if follow.len() > 1 { "s, whichever curve asks for more" } else { "" },
                    ch.min_duty
                )
            }
        } else if is_fans(v) {
            let gone: Vec<&String> = follow.iter().filter(|s| missing(s)).collect();
            if gone.len() == follow.len() {
                format!(
                    "There\u{2019}s no {} reading right now{}, so this fan is held at {FAN_SAFE}%.",
                    gone.iter().map(|s| label(s)).collect::<Vec<_>>().join(" or "),
                    if gone.iter().any(|s| *s == "liquid") { " (the liquid comes from an AIO cooler Lumora runs)" } else { "" }
                )
            } else {
                format!(
                    "Lumora sets this fan live from the {} temperature{}. Never below {}%. When Lumora closes, it stays at {FAN_SAFE}%.",
                    follow.iter().map(|s| label(s)).collect::<Vec<_>>().join(" and "),
                    if follow.len() > 1 { "s, whichever curve asks for more" } else { "" },
                    ch.min_duty
                )
            }
        } else if is_gpu(v) {
            format!("Follows the GPU temperature. Never below {}% (the card\u{2019}s own minimum), full speed from {full} \u{b0}C. If Lumora closes, the NVIDIA driver takes the fans back.", ch.min_duty)
        } else if follow.len() > 1 {
            let asks: Vec<(&String, u8)> = follow.iter().filter_map(|s| duty_of(s).map(|d| (s, d))).collect();
            let top = asks.iter().max_by_key(|(_, d)| *d);
            let mut h = format!(
                "Runs at whichever curve asks for more{}. Each temperature has its own curve; pick which one to edit above. It follows live only while Lumora runs; when Lumora closes, the cooler goes back to its liquid curve.",
                match top {
                    Some((t, _)) => format!(
                        ". Right now: {}, so {} wins",
                        asks.iter().map(|(s, d)| format!("{} {d}%", source_name(s))).collect::<Vec<_>>().join(", "),
                        source_name(t)
                    ),
                    None => String::new(),
                }
            );
            if miss.len() == follow.iter().filter(|s| *s != "liquid").count() {
                h = format!(
                    "There\u{2019}s no {} reading right now, so the cooler is on its liquid curve until one arrives.",
                    miss.iter().map(|s| lower_name(s)).collect::<Vec<_>>().join(" or ")
                );
            }
            h
        } else if live {
            if !miss.is_empty() {
                format!(
                    "There\u{2019}s no {} reading right now{}, so the cooler is on its liquid curve until one arrives.",
                    lower_name(&src),
                    if src == "cpu" { " (CPU temperature needs its one-time setup)" } else { "" }
                )
            } else {
                format!("Lumora sets this live from the {} temperature, full speed from {full} \u{b0}C. It only follows while Lumora is running; when Lumora closes, the cooler goes back to its liquid curve.", lower_name(&src))
            }
        } else if mode == "custom" {
            "The cooler follows this curve on its own, even with Lumora closed.".into()
        } else if ch.id == "pump" {
            format!("Never below {}%, so the pump can\u{2019}t stall. 100% from 59 \u{b0}C, always.", ch.min_duty)
        } else {
            "Full speed from 59 \u{b0}C, always.".into()
        };
        if mode == "custom" {
            h = format!("Drag the points. {h}");
        }
        hint = h;
        card.show_follow = !is_gpu(v) && mode != "auto";
        card.show_tabs = follow.len() > 1;
        card.tabs_label = "Editing curve".into();
        if let SpeedSetting::Fixed { duty } = cv.setting {
            card.fixed = true;
            card.duty = duty as f32;
            card.min_duty = ch.min_duty as f32;
        }
        card.show_curve = mode != "auto";
    }
    let curve = if card.show_curve { Some(curve_data(v, cv)) } else { None };
    let fp = format!("{seg_items:?}|{mode}|{follow_toggles:?}|{tabs:?}|{src}|{:?}|{:?}|{curve:?}|{hint}|{}|{}", cv.setting, card.show_follow, card.fixed, card.steps);
    card.seg = model(seg(&seg_items));
    card.follow = model(follow_toggles);
    card.tabs = model(tabs);
    card.tab = src.into();
    card.hint = hint.into();
    if let Some(cd) = curve {
        card.curve = cd.into_slint();
    }
    (card, fp)
}

/// A curve in plain Rust (so it can be compared), turned into the window's.
#[derive(Debug, PartialEq)]
struct Curve {
    line: String,
    area: String,
    xticks: Vec<(f32, String)>,
    yticks: Vec<(f32, String)>,
    handles: Vec<(f32, f32)>,
    now: Option<(f32, f32)>,
}

impl Curve {
    fn into_slint(self) -> CurveData {
        CurveData {
            line: self.line.into(),
            area: self.area.into(),
            xticks: model(self.xticks.into_iter().map(|(f, l)| Tick { frac: f, label: l.into() }).collect()),
            yticks: model(self.yticks.into_iter().map(|(f, l)| Tick { frac: f, label: l.into() }).collect()),
            handles: model(
                self.handles
                    .into_iter()
                    .enumerate()
                    .map(|(i, (x, y))| CurveHandle { i: i as i32, x, y, label: format!("{}%", ((1.0 - y) * 100.0).round() as i32).into() })
                    .collect(),
            ),
            has_now: self.now.is_some(),
            now_x: self.now.map(|n| n.0).unwrap_or(0.0),
            now_y: self.now.map(|n| n.1).unwrap_or(0.0),
        }
    }
}

fn curve_data(v: &CoolerView, cv: &CurveView) -> Curve {
    let (w, h) = st(|s| s.curve_size);
    let (t0, t1) = cv.range;
    let tmax = t1 as f32 + 1.0;
    let x = |t: f32| (t - t0 as f32) / (tmax - t0 as f32);
    let y = |d: f32| 1.0 - d / 100.0;
    let mut pts: Vec<(f32, f32)> = cv.table.iter().enumerate().map(|(i, d)| (x(t0 as f32 + i as f32), y(*d as f32))).collect();
    pts.push((x(tmax), y(100.0)));
    let line: String = pts.iter().enumerate().map(|(i, (px, py))| format!("{}{:.1} {:.1} ", if i == 0 { "M" } else { "L" }, px * w, py * h)).collect();
    let area = format!("{line}L{:.1} {h:.1} L0 {h:.1} Z", x(tmax) * w);
    let mut xticks = Vec::new();
    let mut t = ((t0 as f32) / 10.0).ceil() * 10.0;
    while t <= tmax {
        xticks.push((x(t), format!("{}\u{b0}", t as i32)));
        t += 10.0;
    }
    let yticks = (0..=4).map(|k| (y(k as f32 * 25.0), (k * 25).to_string())).collect();
    let handles = match &cv.setting {
        SpeedSetting::Custom { points } => points.iter().map(|(t, d)| (x(*t as f32), y(*d as f32))).collect(),
        _ => Vec::new(),
    };
    let now = if v.state == CoolerState::Active {
        temp_of(v, &cv.source).map(|r| {
            let t = r.clamp(t0 as f32, tmax);
            let i = ((t.round() as i32 - t0 as i32).max(0) as usize).min(cv.table.len().saturating_sub(1));
            (x(t), y(cv.table.get(i).copied().unwrap_or(0) as f32))
        })
    } else {
        None
    };
    Curve { line, area, xticks, yticks, handles, now }
}

// ---- The temperature chart ---------------------------------------------------------------

fn render_chart(c: &Ctl, force: bool) {
    let stale = st(|s| force || s.fetched.map(|f| f.elapsed() > Duration::from_secs(5)).unwrap_or(true));
    if stale {
        let since = lumora_core::monitor::now_ms().saturating_sub(SPAN);
        let pts: Vec<lumora_core::temps::HistoryPoint> = c
            .core
            .monitor
            .history
            .lock()
            .unwrap()
            .range(since, 400)
            .into_iter()
            .map(|p| lumora_core::temps::HistoryPoint {
                at: p.at,
                values: ["liquid", "cpu", "gpu"].into_iter().filter_map(|k| p.get(k).map(|v| (k.to_string(), v))).collect(),
            })
            .collect();
        st(|s| {
            s.history = pts;
            s.fetched = Some(Instant::now());
        });
    }
    let (data, legend) = st(|s| chart(&s.history, &s.hidden, s.hover, s.chart_size));
    let ui = c.ui();
    let k = ui.global::<Cool>();
    if changed("legend", format!("{legend:?}")) {
        k.set_legend(model(legend));
    }
    k.set_chart(data);
}

fn chart(points: &[lumora_core::temps::HistoryPoint], hidden: &HashSet<String>, hover: f32, (w, h): (f32, f32)) -> (ChartData, Vec<LegendItem>) {
    let latest = |key: &str| points.iter().rev().find_map(|p| p.values.get(key).copied());
    let present: Vec<_> = SERIES.iter().filter(|(k, _, _)| points.iter().any(|p| p.values.contains_key(*k))).collect();
    let color = |c: u32| Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8);
    let legend: Vec<LegendItem> = present
        .iter()
        .map(|(k, n, c)| LegendItem {
            key: (*k).into(),
            name: (*n).into(),
            color: color(*c),
            value: latest(k).map(|v| format!("{}\u{b0}", v.round() as i32)).unwrap_or_else(|| "\u{2013}".into()).into(),
            off: hidden.contains(*k),
        })
        .collect();
    let shown: Vec<_> = present.iter().filter(|(k, _, _)| !hidden.contains(*k)).collect();
    let mut data = ChartData { tip_x: -1.0, ..Default::default() };
    if points.is_empty() || shown.is_empty() {
        data.empty = "Collecting readings\u{2026} The chart fills in as Lumora runs.".into();
        return (data, legend);
    }
    let now = points.last().unwrap().at;
    let t0 = now.saturating_sub(SPAN);
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for p in points {
        for (k, _, _) in &shown {
            if let Some(v) = p.values.get(*k) {
                lo = lo.min(*v);
                hi = hi.max(*v);
            }
        }
    }
    lo = ((lo - 3.0) / 5.0).floor() * 5.0;
    hi = ((hi + 3.0) / 5.0).ceil() * 5.0;
    if hi - lo < 15.0 {
        hi = lo + 15.0;
    }
    let x = |t: u64| (t.saturating_sub(t0)) as f32 / SPAN as f32;
    let y = |v: f32| 1.0 - (v - lo) / (hi - lo);
    let step = if hi - lo > 40.0 { 20.0 } else { 10.0 };
    let mut yt = Vec::new();
    let mut v = (lo / step).ceil() * step;
    while v <= hi {
        yt.push(Tick { frac: y(v), label: format!("{}\u{b0}", v as i32).into() });
        v += step;
    }
    let xt: Vec<Tick> = [30u64, 20, 10, 0]
        .iter()
        .map(|m| Tick {
            frac: x(now.saturating_sub(m * 60_000)),
            label: if *m == 0 { "now".to_string() } else { format!("{m} min ago") }.into(),
        })
        .collect();
    // Labels at the right edge, nudged apart so they never overlap.
    let mut ends: Vec<(usize, f32)> = shown.iter().enumerate().filter_map(|(i, (k, _, _))| latest(k).map(|v| (i, y(v)))).collect();
    ends.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    for i in 1..ends.len() {
        ends[i].1 = ends[i].1.max(ends[i - 1].1 + 0.085);
    }
    let series: Vec<Series> = shown
        .iter()
        .enumerate()
        .map(|(i, (k, n, c))| {
            let mut d = String::new();
            let mut prev: Option<u64> = None;
            for p in points {
                match p.values.get(*k) {
                    Some(v) if p.at >= t0 => {
                        let m = if prev.map(|q| p.at - q > GAP).unwrap_or(true) { "M" } else { "L" };
                        d.push_str(&format!("{m}{:.1} {:.1} ", x(p.at) * w, y(*v) * h));
                        prev = Some(p.at);
                    }
                    _ => prev = None,
                }
            }
            Series {
                name: (*n).into(),
                color: color(*c),
                commands: d.into(),
                area: "".into(),
                value: latest(k).map(|v| format!("{}\u{b0}", v.round() as i32)).unwrap_or_default().into(),
                end: ends.iter().find(|e| e.0 == i).map(|e| e.1).unwrap_or(0.0),
                hidden: false,
            }
        })
        .collect();
    if hover >= 0.0 {
        let t = t0 + (hover.clamp(0.0, 1.0) * SPAN as f32) as u64;
        if let Some(best) = points.iter().min_by_key(|p| p.at.abs_diff(t)) {
            if best.at.abs_diff(t) < GAP {
                let ago = ((now - best.at) as f32 / 60_000.0).round() as u64;
                data.tip_x = x(best.at);
                data.tip_title = if ago == 0 { "Now".to_string() } else { format!("{ago} min ago") }.into();
                data.tip_rows = model(
                    shown
                        .iter()
                        .filter_map(|(k, n, c)| {
                            best.values.get(*k).map(|v| TipRow { name: (*n).into(), color: color(*c), value: format!("{v:.1}\u{b0}C").into(), y: y(*v) })
                        })
                        .collect(),
                );
            }
        }
    }
    data.series = model(series);
    data.yticks = model(yt);
    data.xticks = model(xt);
    (data, legend)
}

// ---- Screen --------------------------------------------------------------------------------

fn cpu_hint() -> String {
    let s = lumora_core::temps::cpu::status();
    match s.state {
        CpuState::Error => format!("CPU temperature isn\u{2019}t working: {}.", s.message),
        CpuState::Unsupported => {
            if s.message.is_empty() { "CPU temperature isn\u{2019}t available on this system.".into() } else { s.message }
        }
        _ => "CPU temperature needs a one-time setup (one Windows permission prompt).".into(),
    }
}

fn render_screen(c: &mut Ctl, v: &CoolerView) {
    let ui = c.ui();
    let k = ui.global::<Cool>();
    let Some(scr) = &v.screen else {
        k.set_has_screen(false);
        return;
    };
    k.set_has_screen(true);
    let s = &scr.settings;
    let mode = match s.mode {
        ScreenMode::Temperature => "temperature",
        ScreenMode::Liquid => "liquid",
        ScreenMode::Color => "color",
        ScreenMode::Image => "image",
        ScreenMode::Unchanged => "unchanged",
    };
    if changed("screen-modes", String::new()) {
        k.set_screen_modes(model(seg(&SCREEN_MODES)));
    }
    k.set_screen_mode(mode.into());
    let sources = s.sources();
    let face_of = |list: &[String]| -> Vec<FaceReading> {
        list.iter()
            .take(2)
            .map(|src| {
                let t = if src == "liquid" { v.status.as_ref().and_then(|x| x.liquid_c) } else { reading(src) };
                FaceReading {
                    num: t.map(|t| (t.round() as i32).to_string()).unwrap_or_else(|| "--".into()).into(),
                    name: match src.as_str() {
                        "cpu" => "CPU",
                        "gpu" => "GPU",
                        _ => "LIQUID",
                    }
                    .into(),
                }
            })
            .collect()
    };
    let blend = |cols: &[String], fallback: &str| -> Vec<Rgb> {
        let l: Vec<Rgb> = cols.iter().take(3).filter_map(|h| Rgb::from_hex(h)).collect();
        if l.is_empty() { vec![Rgb::from_hex(fallback).unwrap()] } else { l }
    };
    let mut face = Vec::new();
    let mut empty = "";
    let image: Option<(String, Vec<Rgb>)>;
    let mut picture = None;
    k.set_screen_builtin(false);
    k.set_face_color(hex_color(if s.text_color.is_empty() { "#ffffff" } else { &s.text_color }));
    match s.mode {
        ScreenMode::Temperature => {
            face = face_of(&sources);
            image = Some(("bg".into(), blend(&s.background, "#000000")));
        }
        ScreenMode::Color => {
            if s.overlay {
                face = face_of(&sources);
            }
            image = Some(("colors".into(), blend(&s.colors, "#7c5cff")));
        }
        ScreenMode::Image => {
            if s.overlay {
                face = face_of(&sources);
            }
            image = None;
            picture = preview_of(&v.id, s.image.as_deref());
            if picture.is_none() && face.is_empty() {
                empty = "Your picture";
            }
        }
        ScreenMode::Liquid => {
            k.set_screen_builtin(true);
            k.set_face_color(Color::from_rgb_u8(255, 255, 255));
            let t = v.status.as_ref().and_then(|x| x.liquid_c);
            face = vec![FaceReading { num: t.map(|t| (t.round() as i32).to_string()).unwrap_or_else(|| "--".into()).into(), name: "".into() }];
            image = None;
        }
        ScreenMode::Unchanged => {
            empty = "Unchanged";
            image = None;
        }
    }
    let img_fp = format!("{image:?}|{}", picture.is_some());
    if changed("screen-image", img_fp) {
        k.set_screen_image(match (&image, picture) {
            (Some((_, cols)), _) => gradient(cols, 104),
            (None, Some(p)) => p,
            _ => slint::Image::default(),
        });
    }
    k.set_screen_empty(empty.into());
    if changed("face", format!("{face:?}")) {
        k.set_face(model(face));
    }
    let show_readings = s.mode == ScreenMode::Temperature || (s.overlay && matches!(s.mode, ScreenMode::Color | ScreenMode::Image));
    k.set_show_readings(show_readings);
    let toggles: Vec<Toggle> =
        READINGS.iter().map(|(val, l)| Toggle { value: (*val).into(), label: (*l).into(), on: sources.iter().any(|x| x == val) }).collect();
    if changed("readings", format!("{toggles:?}")) {
        k.set_readings(model(toggles));
    }
    let cpu = lumora_core::temps::cpu::status();
    if sources.iter().any(|x| x == "cpu") && cpu.state != CpuState::Ok {
        k.set_cpu_banner(cpu_hint().into());
        k.set_cpu_action(match cpu.state {
            CpuState::Unsupported => "",
            CpuState::Error => "Try the setup again",
            _ => "Turn it on",
        }
        .into());
    } else {
        k.set_cpu_banner("".into());
        k.set_cpu_action("".into());
    }
    k.set_text_color(hex_color(if s.text_color.is_empty() { "#ffffff" } else { &s.text_color }));
    let sw = |cols: &[String]| -> Vec<Swatch> {
        let n = cols.len().min(3);
        cols.iter().take(3).map(|h| Swatch { color: hex_color(h), removable: n > 1 }).collect()
    };
    let bg = if s.background.is_empty() { vec!["#000000".to_string()] } else { s.background.clone() };
    k.set_show_bg(s.mode == ScreenMode::Temperature);
    let bgs = sw(&bg);
    if changed("bg", format!("{bgs:?}")) {
        k.set_bg(model(bgs));
    }
    k.set_bg_can_add(bg.len() < 3);
    k.set_show_colors(s.mode == ScreenMode::Color);
    let cs = sw(&s.colors);
    if changed("colors", format!("{cs:?}")) {
        k.set_colors(model(cs));
    }
    k.set_colors_can_add(s.colors.len() < 3);
    k.set_show_overlay(matches!(s.mode, ScreenMode::Color | ScreenMode::Image));
    k.set_overlay(s.overlay);
    k.set_show_pick(s.mode == ScreenMode::Image);
    k.set_pick_label(if s.image.is_some() { "Choose another picture\u{2026}" } else { "Choose a picture\u{2026}" }.into());
    k.set_brightness(s.brightness as f32);
    k.set_brightness_enabled(s.mode != ScreenMode::Unchanged);
    k.set_rotation(s.rotation.to_string().into());
    k.set_screen_note(
        match s.mode {
            ScreenMode::Temperature => "Lumora draws this in your colors and redraws it when a number changes (at most every 5 seconds). When Lumora closes, the screen goes back to the built-in display.",
            ScreenMode::Image | ScreenMode::Color if s.overlay => "Lumora redraws it when a number changes (at most every 5 seconds). When Lumora closes, the screen goes back to the built-in display.",
            ScreenMode::Image | ScreenMode::Color => "It stays on the screen even with Lumora closed. Still pictures for now; animated GIFs are coming.",
            ScreenMode::Liquid => "The cooler draws this itself, live, even with Lumora closed. Its text can\u{2019}t be recolored; every other option can.",
            ScreenMode::Unchanged => "Lumora leaves the screen showing whatever is on it.",
        }
        .into(),
    );
}

/// A diagonal blend of up to three colors.
fn gradient(cols: &[Rgb], n: u32) -> slint::Image {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(n, n);
    for (i, p) in buf.make_mut_slice().iter_mut().enumerate() {
        let x = (i as u32 % n) as f32;
        let y = (i as u32 / n) as f32;
        let t = (x + y) / (2.0 * (n - 1) as f32);
        let c = if cols.len() == 1 {
            cols[0]
        } else {
            let seg = t * (cols.len() - 1) as f32;
            let k = (seg.floor() as usize).min(cols.len() - 2);
            let f = seg - k as f32;
            let (a, b) = (cols[k], cols[k + 1]);
            let mix = |p: u8, q: u8| (p as f32 + (q as f32 - p as f32) * f).round() as u8;
            Rgb { r: mix(a.r, b.r), g: mix(a.g, b.g), b: mix(a.b, b.b) }
        };
        *p = slint::Rgba8Pixel { r: c.r, g: c.g, b: c.b, a: 255 };
    }
    slint::Image::from_rgba8(buf)
}

/// The picture on a cooler's screen, small, from its saved file.
fn preview_of(id: &str, file: Option<&str>) -> Option<slint::Image> {
    if let Some(p) = st(|s| s.pictures.get(id).cloned()) {
        return Some(p);
    }
    let bytes = std::fs::read(file?).ok()?;
    let side = ((bytes.len() / 4) as f64).sqrt() as usize;
    if side == 0 || side * side * 4 != bytes.len() {
        return None;
    }
    let img = thumbnail(&bytes, side, 104);
    st(|s| s.pictures.insert(id.to_string(), img.clone()));
    Some(img)
}

fn thumbnail(rgba: &[u8], side: usize, n: usize) -> slint::Image {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(n as u32, n as u32);
    for (i, p) in buf.make_mut_slice().iter_mut().enumerate() {
        let sx = (i % n) * side / n;
        let sy = (i / n) * side / n;
        let o = (sy * side + sx) * 4;
        *p = slint::Rgba8Pixel { r: rgba[o], g: rgba[o + 1], b: rgba[o + 2], a: 255 };
    }
    slint::Image::from_rgba8(buf)
}

fn screen_mode_picked(c: &mut Ctl, mode: &str) {
    let Some(v) = selected(c) else { return };
    let Some(scr) = &v.screen else { return };
    // A picture mode needs a picture first.
    if mode == "image" && scr.settings.image.is_none() {
        return pick_picture(c);
    }
    let m = match mode {
        "temperature" => ScreenMode::Temperature,
        "color" => ScreenMode::Color,
        "image" => ScreenMode::Image,
        "unchanged" => ScreenMode::Unchanged,
        _ => ScreenMode::Liquid,
    };
    update(c, &v.id, |x| {
        if let Some(s) = &mut x.screen {
            s.settings.mode = m;
            if m == ScreenMode::Color && s.settings.colors.is_empty() {
                s.settings.colors = PALETTE[..2].iter().map(|s| s.to_string()).collect();
            }
        }
    }, 0);
}

fn edit_screen(c: &mut Ctl, wait: u64, f: impl FnOnce(&mut lumora_core::cooling::ScreenSettings)) {
    let Some(v) = selected(c) else { return };
    update(c, &v.id, |x| {
        if let Some(s) = &mut x.screen {
            f(&mut s.settings);
        }
    }, wait);
    if wait > 0 {
        render_page(c);
    }
}

fn toggle_reading(c: &mut Ctl, r: &str) {
    let r = r.to_string();
    edit_screen(c, 0, move |s| {
        let mut list = s.sources();
        if list.contains(&r) {
            if list.len() > 1 {
                list.retain(|x| *x != r);
            }
        } else {
            list.push(r);
            if list.len() > 2 {
                list.remove(0);
            }
        }
        s.readings = list;
    });
}

/// Asks for a picture, fits it to the screen (filling it, centered), saves
/// it and shows it.
fn pick_picture(c: &mut Ctl) {
    let Some(v) = selected(c) else { return };
    let Some(scr) = &v.screen else { return };
    let size = scr.width as u32;
    let id = v.id.clone();
    let dir = crate::core::config_dir().join("screens");
    std::thread::spawn(move || {
        let Some(path) = crate::platform::pick_image() else { return };
        let r = fit_picture(&path, size).and_then(|rgba| save_picture(&dir, &id, &rgba).map(|f| (f, rgba)));
        post(move |c| match r {
            Ok((file, rgba)) => {
                let thumb = thumbnail(&rgba, size as usize, 104);
                st(|s| s.pictures.insert(id.clone(), thumb));
                update(c, &id, |x| {
                    if let Some(s) = &mut x.screen {
                        s.settings.mode = ScreenMode::Image;
                        s.settings.image = Some(file);
                    }
                }, 0);
                c.toast("Sending the picture to the screen\u{2026}");
            }
            Err(e) => c.toast(format!("Couldn\u{2019}t use that picture: {e}")),
        });
    });
}

fn fit_picture(path: &std::path::Path, size: u32) -> Result<Vec<u8>, String> {
    let img = image::open(path).map_err(|e| e.to_string())?.to_rgba8();
    let (w, h) = img.dimensions();
    let k = (size as f32 / w as f32).max(size as f32 / h as f32);
    let (nw, nh) = (((w as f32 * k).round() as u32).max(size), ((h as f32 * k).round() as u32).max(size));
    let scaled = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle);
    let (ox, oy) = ((nw - size) / 2, (nh - size) / 2);
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = scaled.get_pixel(x + ox, y + oy).0;
            // On black, like the original's canvas.
            let a = p[3] as u32;
            out.extend_from_slice(&[(p[0] as u32 * a / 255) as u8, (p[1] as u32 * a / 255) as u8, (p[2] as u32 * a / 255) as u8, 255]);
        }
    }
    Ok(out)
}

/// Saves a picture for a cooler's screen and returns its file. Each pick gets
/// a new file so the change is noticed; older picks for that cooler go.
fn save_picture(dir: &std::path::Path, id: &str, rgba: &[u8]) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stem: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(&format!("{stem}_")) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let path = dir.join(format!("{stem}_{stamp}.rgba"));
    std::fs::write(&path, rgba).map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}

// ---- Pump lighting --------------------------------------------------------------------

fn render_light(c: &Ctl, v: &CoolerView) {
    let ui = c.ui();
    let k = ui.global::<Cool>();
    let Some(l) = &v.light else {
        k.set_has_light(false);
        return;
    };
    k.set_has_light(true);
    if changed("light-modes", String::new()) {
        k.set_light_modes(model(seg(&LIGHT_MODES)));
    }
    let mode = match l.mode {
        LightMode::Static => "static",
        LightMode::Shift => "shift",
        LightMode::Pulse => "pulse",
        LightMode::Blink => "blink",
        LightMode::Sync => "sync",
    };
    k.set_light_mode(mode.into());
    let max = if l.mode == LightMode::Static { 1 } else { 4 };
    let sync = l.mode == LightMode::Sync;
    k.set_light_show_colors(!sync);
    k.set_light_colors_label(if max > 1 { "Colors" } else { "Color" }.into());
    k.set_light_colors_note(if max > 1 { "up to 4" } else { "" }.into());
    let list: Vec<Swatch> = l.colors.iter().take(max).map(|h| Swatch { color: hex_color(h), removable: l.colors.len().min(max) > 1 }).collect();
    if changed("light-colors", format!("{list:?}")) {
        k.set_light_colors(model(list));
    }
    k.set_light_can_add(l.colors.len() < max);
    k.set_light_show_speed(!(l.mode == LightMode::Static || sync));
    k.set_light_speed(
        match l.speed {
            LightSpeed::Slower => "slower",
            LightSpeed::Normal => "normal",
            LightSpeed::Faster => "faster",
        }
        .into(),
    );
    k.set_light_hint(
        if sync { "Takes the color of your main effect, updated about once a second." } else { "The cooler runs this effect by itself, so it costs no CPU." }.into(),
    );
}

fn edit_light(c: &mut Ctl, wait: u64, f: impl FnOnce(&mut lumora_core::cooling::LightSettings)) {
    let Some(v) = selected(c) else { return };
    update(c, &v.id, |x| {
        if let Some(l) = &mut x.light {
            f(l);
        }
    }, wait);
    if wait > 0 {
        render_page(c);
    }
}

// ---- Fan lighting (the vendor's other devices) ---------------------------------------------

fn fan_devices(c: &Ctl, v: &CoolerView) -> Vec<lumora_core::DeviceInfo> {
    let vendor = v.vendor.to_lowercase();
    if vendor.is_empty() {
        return Vec::new();
    }
    c.lt.snap.devices.iter().filter(|d| d.vendor.to_lowercase().contains(&vendor) && d.led_count > 0).cloned().collect()
}

fn render_fans(c: &Ctl, v: &CoolerView) {
    let list = fan_devices(c, v);
    let names = labels(&c.lt.snap.devices);
    let rows: Vec<(FanLight, String)> = list
        .iter()
        .map(|d| {
            let name = names.get(&d.id).cloned().unwrap_or_else(|| d.name.clone());
            if !d.managed {
                let fl = FanLight {
                    dev: d.id.clone().into(),
                    name: name.clone().into(),
                    managed: false,
                    owner: v.owner_app.clone().unwrap_or_else(|| "its own app".into()).into(),
                    ..Default::default()
                };
                return (fl, format!("off|{}|{name}", d.id));
            }
            let cfg = c.lt.config(&d.id);
            let fx = c.lt.effects.iter().find(|e| e.id == cfg.effect).cloned();
            let mut quick: Vec<_> = FAN_EFFECTS.iter().filter_map(|id| c.lt.effects.iter().find(|e| e.id == *id).cloned()).collect();
            if let Some(f) = &fx {
                if !quick.iter().any(|q| q.id == f.id) {
                    quick.push(f.clone());
                }
            }
            let max = fx.as_ref().map(|f| f.max_colors as usize).unwrap_or(0);
            let chips: Vec<(String, String)> = quick.iter().map(|e| (e.id.to_string(), e.name.to_string())).collect();
            let colors: Vec<Rgb> = cfg.colors.iter().take(max).copied().collect();
            let fp = format!("on|{}|{name}|{chips:?}|{}|{colors:?}|{max}", d.id, cfg.effect);
            (
                FanLight {
                    dev: d.id.clone().into(),
                    name: name.into(),
                    managed: true,
                    owner: "".into(),
                    chips: model(chips.into_iter().map(|(v, l)| SegItem { value: v.into(), label: l.into(), icon: "".into() }).collect()),
                    effect: cfg.effect.clone().into(),
                    colors: model(colors.iter().map(|c| rgb_color(*c)).collect()),
                    can_add: max > 0 && cfg.colors.len() < max,
                },
                fp,
            )
        })
        .collect();
    let fp = rows.iter().map(|r| r.1.clone()).collect::<Vec<_>>().join("\n");
    let ui = c.ui();
    let k = ui.global::<Cool>();
    if changed("fans", fp) {
        k.set_fans(model(rows.into_iter().map(|r| r.0).collect()));
    }
    k.set_fans_hint(
        format!(
            "Your radiator fans light up through {}. Changes here are the same as on the device\u{2019}s own page.",
            if list.len() > 1 { "these" } else { "this" }
        )
        .into(),
    );
}

fn set_device_effect(c: &mut Ctl, dev: &str, cfg: EffectConfig) {
    c.lt.snap.overrides.insert(dev.to_string(), cfg.clone());
    c.core.set_effect(Some(dev), cfg);
    c.mark_modified();
}

/// Color drags on another device send at most one change per frame.
fn queue_fan(dev: &str, cfg: EffectConfig) {
    let start = st(|s| {
        let start = s.fan_pending.is_none();
        s.fan_pending = Some((dev.to_string(), cfg));
        start
    });
    if start {
        let t = Timer::default();
        t.start(TimerMode::SingleShot, Duration::from_millis(16), || {
            with(|c| {
                if let Some((d, cfg)) = st(|s| s.fan_pending.take()) {
                    set_device_effect(c, &d, cfg);
                }
            });
        });
        st(|s| s.fan_timer = Some(t));
    }
}

fn next_color(have: &[String]) -> String {
    PALETTE.iter().find(|p| !have.iter().any(|h| h.eq_ignore_ascii_case(p))).unwrap_or(&"#ffffff").to_string()
}

// ---- Colors (through the shared picker) -----------------------------------------------------

fn current_hex(v: &CoolerView, what: &str) -> Option<String> {
    let (kind, idx) = what.split_once(':').map(|(k, i)| (k, i.parse::<usize>().ok())).unwrap_or((what, None));
    let s = v.screen.as_ref().map(|s| &s.settings);
    match kind {
        "text" => s.map(|s| if s.text_color.is_empty() { "#ffffff".into() } else { s.text_color.clone() }),
        "screen-bg" => s.and_then(|s| s.background.get(idx?).cloned()).or(Some("#000000".into())),
        "screen" => s.and_then(|s| s.colors.get(idx?).cloned()),
        "light" => v.light.as_ref().and_then(|l| l.colors.get(idx?).cloned()),
        _ => None,
    }
}

pub fn color_picked(c: &mut Ctl, what: &str, col: Rgb) {
    let hex = col.to_hex();
    if let Some(rest) = what.strip_prefix("fan:") {
        let Some((dev, i)) = rest.rsplit_once(':') else { return };
        let i: usize = i.parse().unwrap_or(0);
        let mut cfg = c.lt.config(dev);
        if i < cfg.colors.len() {
            cfg.colors[i] = col;
        } else {
            cfg.colors.push(col);
        }
        c.lt.snap.overrides.insert(dev.to_string(), cfg.clone());
        queue_fan(dev, cfg);
        if let Some(v) = selected(c) {
            render_fans(c, &v);
        }
        return;
    }
    let (kind, idx) = what.split_once(':').map(|(k, i)| (k, i.parse::<usize>().unwrap_or(0))).unwrap_or((what, 0));
    match kind {
        "text" => edit_screen(c, 900, |s| s.text_color = hex),
        "screen-bg" => edit_screen(c, 900, |s| {
            if s.background.is_empty() {
                s.background.push("#000000".into());
            }
            if idx < s.background.len() {
                s.background[idx] = hex;
            }
        }),
        "screen" => edit_screen(c, 900, |s| {
            if idx < s.colors.len() {
                s.colors[idx] = hex;
            }
        }),
        "light" => edit_light(c, 350, |l| {
            if idx < l.colors.len() {
                l.colors[idx] = hex;
            }
        }),
        _ => {}
    }
}

pub fn picker_closed(c: &mut Ctl, _what: &str) {
    // Send what's waiting right away.
    if let Some(id) = st(|s| s.pending.as_ref().map(|p| p.0.clone())) {
        save(c, &id);
    }
}

fn swatch_clicked(c: &mut Ctl, kind: &str, i: i32, x: f32, y: f32) {
    let Some(v) = selected(c) else { return };
    let what = if kind == "text" { "text".to_string() } else { format!("{kind}:{i}") };
    let Some(hex) = current_hex(&v, &what) else { return };
    let col = Rgb::from_hex(&hex).unwrap_or(Rgb { r: 255, g: 255, b: 255 });
    c.picker = Some(PickerTarget::Cooler(what));
    c.open_picker(PickerTarget::Cooler(if kind == "text" { "text".into() } else { format!("{kind}:{i}") }), col, x, y, false);
}

fn swatch_remove(c: &mut Ctl, kind: &str, i: usize) {
    match kind {
        "screen-bg" => edit_screen(c, 0, |s| {
            if i < s.background.len() && s.background.len() > 1 {
                s.background.remove(i);
            }
        }),
        "screen" => edit_screen(c, 0, |s| {
            if i < s.colors.len() && s.colors.len() > 1 {
                s.colors.remove(i);
            }
        }),
        "light" => edit_light(c, 0, |l| {
            if i < l.colors.len() && l.colors.len() > 1 {
                l.colors.remove(i);
            }
        }),
        _ => {}
    }
}

fn swatch_add(c: &mut Ctl, kind: &str) {
    match kind {
        "screen-bg" => edit_screen(c, 0, |s| {
            if s.background.is_empty() {
                s.background.push("#000000".into());
            }
            let next = ["#1a1040", "#0b2a3a", "#2a0a1a"].iter().find(|p| !s.background.iter().any(|b| b == *p)).unwrap_or(&"#202020").to_string();
            s.background.push(next);
        }),
        "screen" => edit_screen(c, 0, |s| {
            let n = next_color(&s.colors);
            s.colors.push(n);
        }),
        "light" => edit_light(c, 0, |l| {
            let n = next_color(&l.colors);
            l.colors.push(n);
        }),
        _ => {}
    }
}

// ---- Speeds --------------------------------------------------------------------------------

fn with_curve(c: &mut Ctl, ch_id: &str, wait: u64, f: impl FnOnce(&mut CurveView, &lumora_core::cooling::manager::ChannelView)) {
    let Some(v) = selected(c) else { return };
    let editing = st(|s| s.editing.clone());
    let ch_id = ch_id.to_string();
    update(c, &v.id, move |x| {
        let x2 = x.clone();
        if let Some(ch) = x.channels.iter_mut().find(|ch| ch.id == ch_id) {
            let i = edited_index(&editing, &x2, ch);
            let snapshot = ch.clone();
            f(&mut ch.curves[i], &snapshot);
            if matches!(ch.kind, lumora_core::cooling::family::ChannelKind::Modes) {
                ch.setting = ch.curves[i].setting.clone();
            }
        }
    }, wait);
}

fn speed_picked(c: &mut Ctl, ch_id: &str, val: &str) {
    let val = val.to_string();
    with_curve(c, ch_id, 0, move |cv, ch| {
        cv.setting = match val.as_str() {
            "fixed" => SpeedSetting::Fixed { duty: ch.min_duty.max(cv.table.get(15).copied().unwrap_or(50)) },
            "custom" => SpeedSetting::Custom { points: seed_points(cv) },
            "auto" => SpeedSetting::Auto,
            "steps" => {
                let (b, p) = step_defaults(&cv.source);
                SpeedSetting::Steps { balanced: b, performance: p }
            }
            "silent" => SpeedSetting::Preset { preset: Preset::Silent },
            "performance" => SpeedSetting::Preset { preset: Preset::Performance },
            _ => SpeedSetting::Preset { preset: Preset::Balanced },
        };
    });
}

fn follow_picked(c: &mut Ctl, ch_id: &str, val: &str) {
    let Some(v) = selected(c) else { return };
    let Some(ch) = v.channels.iter().find(|x| x.id == ch_id).cloned() else { return };
    let now = follow_of(&ch);
    let on = now.iter().any(|x| x == val);
    // At least one temperature stays picked.
    if on && now.len() == 1 {
        return c.toast("A curve needs at least one temperature to follow.");
    }
    let editing = st(|s| s.editing.clone());
    let before = ch.curves[edited_index(&editing, &v, &ch)].setting.clone();
    let val_s = val.to_string();
    let ch_s = ch_id.to_string();
    update(c, &v.id, move |x| {
        if let Some(ch) = x.channels.iter_mut().find(|y| y.id == ch_s) {
            ch.follow = ["liquid", "gpu", "cpu"]
                .iter()
                .filter(|s| if **s == val_s { !on } else { now.iter().any(|n| n == *s) })
                .map(|s| s.to_string())
                .collect();
            let modes = matches!(ch.kind, lumora_core::cooling::family::ChannelKind::Modes);
            if !on && modes && matches!(before, SpeedSetting::Steps { .. }) {
                if let Some(added) = ch.curves.iter_mut().find(|cv| cv.source == val_s) {
                    if !matches!(added.setting, SpeedSetting::Steps { .. }) {
                        let (b, p) = step_defaults(&val_s);
                        added.setting = SpeedSetting::Steps { balanced: b, performance: p };
                    }
                }
            }
        }
    }, 0);
    if !on {
        st(|s| s.editing.insert(format!("{}/{}", v.id, ch_id), val.to_string()));
        if val == "cpu" && lumora_core::temps::cpu::status().state != CpuState::Ok {
            c.toast(cpu_hint());
        }
        render_page(c);
    }
}

fn edit_curve(c: &mut Ctl, ch_id: &str, val: &str) {
    let Some(v) = selected(c) else { return };
    st(|s| s.editing.insert(format!("{}/{}", v.id, ch_id), val.to_string()));
    render_page(c);
}

fn fixed_moved(c: &mut Ctl, ch_id: &str, val: f32, done: bool) {
    st(|s| s.dragging = !done);
    let duty = val.round().clamp(0.0, 100.0) as u8;
    with_curve(c, ch_id, if done { 1 } else { 350 }, move |cv, ch| {
        cv.setting = SpeedSetting::Fixed { duty: duty.max(ch.min_duty) };
    });
}

fn steps_moved(c: &mut Ctl, ch_id: &str, which: &str, val: f32, done: bool) {
    st(|s| s.dragging = !done);
    let val = val.round() as u8;
    let which = which.to_string();
    with_curve(c, ch_id, if done { 1 } else { 500 }, move |cv, _| {
        let (mut b, mut p) = match cv.setting {
            SpeedSetting::Steps { balanced, performance } => (balanced, performance),
            _ => step_defaults(&cv.source),
        };
        if which == "balanced" {
            b = val;
            if p <= b {
                p = b + 1;
            }
        } else {
            p = val;
            if b >= p {
                b = p - 1;
            }
        }
        cv.setting = SpeedSetting::Steps { balanced: b, performance: p };
    });
    // Keep the other slider and the staircase in step while dragging.
    if let Some(v) = selected(c) {
        let editing = st(|s| s.editing.clone());
        if let Some(ch) = v.channels.iter().find(|x| x.id == ch_id) {
            let card = channel_card(&v, ch, &editing);
            st(|s| {
                for (m, fps) in [(s.left.clone(), &mut s.left_fp), (s.right.clone(), &mut s.right_fp)] {
                    let m = m.unwrap();
                    if let Some(i) = (0..m.row_count()).find(|i| m.row_data(*i).map(|r| r.id == ch_id).unwrap_or(false)) {
                        m.set_row_data(i, card.0.clone());
                        fps[i] = card.1.clone();
                    }
                }
            });
        }
    }
}

fn curve_press(c: &mut Ctl, ch_id: &str, fx: f32, fy: f32, w: f32, h: f32) -> i32 {
    let Some(v) = selected(c) else { return -1 };
    let Some(ch) = v.channels.iter().find(|x| x.id == ch_id) else { return -1 };
    let editing = st(|s| s.editing.clone());
    let cv = &ch.curves[edited_index(&editing, &v, ch)];
    let SpeedSetting::Custom { points } = &cv.setting else { return -1 };
    let (t0, t1) = cv.range;
    let tmax = t1 as f32 + 1.0;
    let mut best = (-1, 16.0f32);
    for (i, (t, d)) in points.iter().enumerate() {
        let px = (*t as f32 - t0 as f32) / (tmax - t0 as f32) * w;
        let py = (1.0 - *d as f32 / 100.0) * h;
        let dist = ((px - fx * w).powi(2) + (py - fy * h).powi(2)).sqrt();
        if dist < best.1 {
            best = (i as i32, dist);
        }
    }
    if std::env::var_os("LUMORA_NATIVE_DEBUG").is_some() {
        eprintln!("curve press {fx:.3},{fy:.3} in {w}x{h}: handle {}", best.0);
    }
    if best.0 >= 0 {
        st(|s| {
            s.dragging = true;
            s.held = Some((ch_id.to_string(), best.0 as usize));
        });
    }
    best.0
}

fn curve_drag(c: &mut Ctl, ch_id: &str, i: i32, fx: f32, fy: f32, done: bool) {
    let Some(v) = selected(c) else { return };
    let editing = st(|s| s.editing.clone());
    let i = i.max(0) as usize;
    let mut changed = None;
    st(|s| {
        let Some(view) = s.views.iter_mut().find(|x| x.id == v.id) else { return };
        let snapshot = view.clone();
        let Some(ch) = view.channels.iter_mut().find(|x| x.id == ch_id) else { return };
        let k = edited_index(&editing, &snapshot, ch);
        let min = ch.min_duty;
        let cv = &mut ch.curves[k];
        let (t0, t1) = cv.range;
        let tmax = t1 as f32 + 1.0;
        if let SpeedSetting::Custom { points } = &mut cv.setting {
            if i >= points.len() {
                return;
            }
            let lo = if i > 0 { points[i - 1].0 + 1 } else { t0 };
            let hi = if i + 1 < points.len() { points[i + 1].0 - 1 } else { t1 };
            let t = (t0 as f32 + fx * (tmax - t0 as f32)).round().clamp(lo as f32, hi.max(lo) as f32) as u8;
            let d = ((1.0 - fy) * 100.0).round().clamp(min as f32, 100.0) as u8;
            points[i] = (t, d);
            // Duty never drops as temperature rises: drag neighbours along.
            for k in i + 1..points.len() {
                points[k].1 = points[k].1.max(d);
            }
            for k in (0..i).rev() {
                points[k].1 = points[k].1.min(d);
            }
            let pts = points.clone();
            cv.table = local_table(&pts, min, cv.range);
        }
        let ch2 = ch.clone();
        let view2 = view.clone();
        changed = Some((view2, ch2));
        s.dragging = !done;
        if done {
            s.held = None;
        }
    });
    // The card is built after letting go of the state: building it reads
    // the state too (doing that inside closed the app).
    let card = changed.map(|(view, ch)| channel_card(&view, &ch, &editing));
    if let Some((card, fp)) = card {
        st(|s| {
            for (m, fps) in [(s.left.clone(), &mut s.left_fp), (s.right.clone(), &mut s.right_fp)] {
                let m = m.unwrap();
                if let Some(r) = (0..m.row_count()).find(|r| m.row_data(*r).map(|x| x.id == ch_id).unwrap_or(false)) {
                    // Only the curve changes while dragging, so the rest of
                    // the card (and the drag) stays put.
                    let mut row = m.row_data(r).unwrap();
                    row.curve = card.curve.clone();
                    row.hint = card.hint.clone();
                    m.set_row_data(r, row);
                    fps[r] = fp.clone();
                }
            }
        });
    }
    if done {
        update(c, &v.id, |_| {}, 350);
    }
}

// ---- Wiring -------------------------------------------------------------------------------

pub fn install(ui: &AppWindow) {
    let k = ui.global::<Cool>();
    let left = Rc::new(VecModel::<ChanCard>::default());
    let right = Rc::new(VecModel::<ChanCard>::default());
    k.set_left(ModelRc::from(left.clone()));
    k.set_right(ModelRc::from(right.clone()));
    st(|s| {
        s.left = Some(left);
        s.right = Some(right);
    });

    k.on_takeover_switch(|on| with(|c| takeover_switch(c, on)));
    k.on_notice_clicked(|| {
        with(|c| {
            if let Some(v) = selected(c) {
                ask_takeover(c, &v);
            }
        })
    });
    k.on_rerun_setup(|| {
        with(|c| {
            let Some(v) = selected(c) else { return };
            c.toast("Waiting for Windows permission\u{2026}");
            let host = c.core.host.clone();
            let driver = !(is_gpu(&v) || is_board(&v));
            std::thread::spawn(move || {
                let r = if driver { host.install_cooler_driver() } else { host.install_cpu_sensor() };
                post(move |c| match r {
                    Ok(()) => c.toast("Setup finished. Lumora looks for the cooler again within a few seconds."),
                    Err(e) => c.toast(format!("Setup didn\u{2019}t finish: {e}")),
                });
            });
        })
    });
    k.on_copy_report(|| with(dialogs::copy_report));
    k.on_chart_hover(|f| {
        with(|c| {
            st(|s| s.hover = f);
            render_chart(c, false);
        })
    });
    k.on_plot_size(|which, w, h| {
        let size = (w, h);
        let chart = which == "chart";
        let redraw = ST.with(|s| {
            let Ok(mut s) = s.try_borrow_mut() else { return false };
            let slot = if chart { &mut s.chart_size } else { &mut s.curve_size };
            let differs = (slot.0 - size.0).abs() > 0.5 || (slot.1 - size.1).abs() > 0.5;
            *slot = size;
            differs
        });
        if redraw {
            post(move |c| {
                if c.page() != "cooler" {
                    return;
                }
                if chart {
                    render_chart(c, false);
                } else if !st(|s| s.dragging) {
                    st(|s| s.left_fp.clear());
                    st(|s| s.right_fp.clear());
                    render_page(c);
                }
            });
        }
    });
    k.on_chart_toggle(|key| {
        with(|c| {
            let key = key.to_string();
            st(|s| {
                if s.hidden.contains(&key) {
                    s.hidden.remove(&key);
                } else {
                    let present = SERIES.iter().filter(|(k, _, _)| s.history.iter().any(|p| p.values.contains_key(*k))).count();
                    if present - s.hidden.len() > 1 {
                        s.hidden.insert(key);
                    }
                }
            });
            render_chart(c, false);
        })
    });
    k.on_speeds_switch(|on| {
        with(|c| {
            let Some(v) = selected(c) else { return };
            update(c, &v.id, |x| x.leave_speeds = !on, 0);
            c.toast(if on {
                format!("Lumora controls {}\u{2019}s pump and fans again", v.name)
            } else {
                format!("Lumora won\u{2019}t touch {}\u{2019}s pump or fan speeds", v.name)
            });
        })
    });
    k.on_speed(|ch, v| with(|c| speed_picked(c, &ch, &v)));
    k.on_follow(|ch, v| with(|c| follow_picked(c, &ch, &v)));
    k.on_edit_curve(|ch, v| with(|c| edit_curve(c, &ch, &v)));
    k.on_fixed(|ch, v, done| with(|c| fixed_moved(c, &ch, v, done)));
    k.on_steps(|ch, which, v, done| with(|c| steps_moved(c, &ch, &which, v, done)));
    k.on_curve_press(|ch, x, y, w, h| {
        let mut r = -1;
        with(|c| r = curve_press(c, &ch, x, y, w, h));
        r
    });
    k.on_curve_drag(|ch, i, x, y, done| with(|c| curve_drag(c, &ch, i, x, y, done)));

    k.on_screen_mode_picked(|m| with(|c| screen_mode_picked(c, &m)));
    k.on_reading(|r| with(|c| toggle_reading(c, &r)));
    k.on_cpu_setup(|| with(dialogs::setup_helper));
    k.on_overlay_switch(|on| with(|c| edit_screen(c, 0, |s| s.overlay = on)));
    k.on_pick_picture(|| with(pick_picture));
    k.on_brightness_moved(|v, done| {
        with(|c| {
            st(|s| s.dragging = !done);
            edit_screen(c, if done { 1 } else { 350 }, |s| s.brightness = v.round().clamp(0.0, 100.0) as u8);
        })
    });
    k.on_rotate(|r| with(|c| edit_screen(c, 0, |s| s.rotation = r.parse().unwrap_or(0))));

    k.on_light_mode_picked(|m| {
        with(|c| {
            let mode = match m.as_str() {
                "shift" => LightMode::Shift,
                "pulse" => LightMode::Pulse,
                "blink" => LightMode::Blink,
                "sync" => LightMode::Sync,
                _ => LightMode::Static,
            };
            edit_light(c, 0, |l| {
                l.mode = mode;
                if mode != LightMode::Static && l.colors.len() < 2 {
                    l.colors.push("#00d2ff".into());
                }
            });
        })
    });
    k.on_light_speed_picked(|v| {
        with(|c| {
            let sp = match v.as_str() {
                "slower" => LightSpeed::Slower,
                "faster" => LightSpeed::Faster,
                _ => LightSpeed::Normal,
            };
            edit_light(c, 0, |l| l.speed = sp);
        })
    });

    k.on_fan_effect(|dev, fx| {
        with(|c| {
            let e = c.lt.effect(&fx);
            let cfg = c.lt.config(&dev);
            let from = if cfg.colors.is_empty() { e.default_colors.clone() } else { cfg.colors.clone() };
            let next = EffectConfig { effect: e.id.to_string(), colors: colors_for(&e, &from), ..cfg };
            set_device_effect(c, &dev, next);
            if let Some(v) = selected(c) {
                render_fans(c, &v);
            }
        })
    });
    k.on_fan_add(|dev| {
        with(|c| {
            let mut cfg = c.lt.config(&dev);
            let have: Vec<String> = cfg.colors.iter().map(|x| x.to_hex()).collect();
            if let Some(col) = Rgb::from_hex(&next_color(&have)) {
                cfg.colors.push(col);
            }
            set_device_effect(c, &dev, cfg);
            if let Some(v) = selected(c) {
                render_fans(c, &v);
            }
        })
    });
    k.on_fan_color(|dev, i, x, y| {
        with(|c| {
            let cfg = c.lt.config(&dev);
            let col = cfg.colors.get(i as usize).copied().unwrap_or(Rgb { r: 255, g: 255, b: 255 });
            let what = format!("fan:{dev}:{i}");
            c.picker = Some(PickerTarget::Cooler(what.clone()));
            c.open_picker(PickerTarget::Cooler(what), col, x, y, false);
        })
    });
    k.on_fan_open(|dev| with(|c| c.select(&dev, false)));
    k.on_fan_control(|dev| {
        with(|c| {
            if let Some(d) = c.lt.device(&dev).cloned() {
                dialogs::set_control(c, &d, true);
            }
        })
    });

    k.on_swatch_clicked(|kind, i, x, y| with(|c| swatch_clicked(c, &kind, i, x, y)));
    k.on_swatch_remove(|kind, i| with(|c| swatch_remove(c, &kind, i.max(0) as usize)));
    k.on_swatch_add(|kind| with(|c| swatch_add(c, &kind)));
    let _ = SharedString::default();
}
