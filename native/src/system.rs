//! The System pages (a port of the original's system.js and syschart.js),
//! the monitor that feeds them, and the mini overlay.
//!
//! Readings are only taken while a page needs them: opening a page tells the
//! monitor what to watch, and leaving it (or hiding the window) stops that.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use lumora_core::monitor::history::Point;
use lumora_core::monitor::processes::ProcessRow;
use lumora_core::monitor::{self, now_ms, Sample};
use slint::{ComponentHandle, Color, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::core::Core;
use crate::ctl::{post, with, Ctl};
use crate::monitor::Sensor;
use crate::{
    AppWindow, Bar, Cell, ChartCard, ChartData, Col, Gauge, LegendItem, MenuItem, NavRow, Row, SegItem, Series, StartItem,
    Stat, StatRow, Sys, TableCard, Tick, TipRow, Vol, KV,
};

pub mod overlay;

const PAGES: [(&str, &str, &str); 11] = [
    ("overview", "Overview", "gauge"),
    ("cpu", "CPU", "cpu"),
    ("gpu", "GPU", "gpu"),
    ("memory", "Memory", "ram"),
    ("processes", "Processes", "list"),
    ("startup", "Startup apps", "rocket"),
    ("services", "Services", "cog"),
    ("storage", "Drives & network", "storage"),
    ("sensors", "Sensors", "thermo"),
    ("history", "History", "clock"),
    ("specs", "PC specs", "info"),
];

/// What each page asks the monitor to sample.
fn watch_for(page: &str) -> &'static [&'static str] {
    match page {
        "overview" => &["overview", "processes"],
        "cpu" | "gpu" | "memory" => &["detail"],
        "processes" => &["processes"],
        "storage" => &["storage"],
        "sensors" => &["sensors"],
        _ => &[],
    }
}

const LIVE_KEEP: u64 = 2 * 60 * 1000 + 5000;
const CPU: u32 = 0xc9741a;
const GPU: u32 = 0x1fa98f;
const THIRD: u32 = 0x8b6cff;

fn rgb(c: u32) -> Color {
    Color::from_rgb_u8((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

// ---- State --------------------------------------------------------------------------

struct Storage {
    volumes: Vec<monitor::storage::Volume>,
    disks: Vec<monitor::storage::DiskHealth>,
    health_error: Option<String>,
}

struct Specs {
    specs: monitor::specs::Specs,
    text: String,
}

#[derive(Default)]
struct State {
    page: Option<String>,
    sample: Option<Sample>,
    sensors: Vec<Sensor>,
    procs: Option<Vec<ProcessRow>>,
    /// (at, [cpu, gpu, ram, down, up]) for the live charts.
    live: VecDeque<(u64, [Option<f32>; 5])>,
    watching: HashSet<String>,
    sort: (String, i32),
    search: String,
    open: HashSet<String>,
    picked: Option<String>,
    startup: Option<Vec<monitor::startup::StartupItem>>,
    services: Option<Vec<monitor::services::Service>>,
    svc_filter: String,
    svc_search: String,
    storage: Option<Storage>,
    specs: Option<Specs>,
    plans: Option<Vec<monitor::power::PowerPlan>>,
    freed: String,
    freeing: bool,
    minutes: u64,
    history: Vec<Point>,
    history_timer: Option<Timer>,
    minmax: HashMap<String, (f32, f32)>,
    error: HashMap<&'static str, String>,
    loading: HashSet<&'static str>,
    icons: HashMap<String, Option<slint::Image>>,
    want_icons: HashSet<String>,
    hover: HashMap<String, f32>,
    sizes: HashMap<String, (f32, f32)>,
    hidden: HashSet<String>,
    procs_model: Option<Rc<VecModel<Row>>>,
    procs_fp: Vec<String>,
    /// What the open menu is for: ("proc", key) or ("svc", name).
    menu: Option<(String, String)>,
    fp: HashMap<&'static str, String>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State {
        sort: ("cpu".into(), -1),
        svc_filter: "all".into(),
        minutes: 60,
        ..Default::default()
    });
}

fn st<R>(f: impl FnOnce(&mut State) -> R) -> R {
    ST.with(|s| f(&mut s.borrow_mut()))
}

fn changed(key: &'static str, fp: String) -> bool {
    st(|s| {
        if s.fp.get(key) == Some(&fp) {
            false
        } else {
            s.fp.insert(key, fp);
            true
        }
    })
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn page_of(sel: &str) -> Option<&str> {
    sel.strip_prefix("sys:")
}

// ---- Units ------------------------------------------------------------------------

#[derive(Clone)]
struct Units {
    f: bool,
    mb: bool,
    bytes: bool,
}

fn units(c: &Ctl) -> Units {
    let u = c.core.settings().units;
    Units { f: u.temp == "f", mb: u.memory == "mb", bytes: u.network == "mbs" }
}

impl Units {
    fn temp(&self, c: Option<f32>, with_unit: bool) -> String {
        match c {
            None => "\u{2013}".into(),
            Some(c) => {
                let v = if self.f { c * 9.0 / 5.0 + 32.0 } else { c };
                format!("{}{}", v.round() as i32, if with_unit { if self.f { "\u{b0}F" } else { "\u{b0}C" } } else { "\u{b0}" })
            }
        }
    }
    fn mem(&self, bytes: Option<u64>, digits: usize) -> String {
        match bytes {
            None => "\u{2013}".into(),
            Some(b) if self.mb => format!("{} MB", group_digits((b as f64 / 1048576.0).round() as u64)),
            Some(b) => format!("{:.*} GB", digits, b as f64 / 1073741824.0),
        }
    }
    /// Process memory: MB under a gigabyte reads better either way.
    fn proc_mem(&self, b: u64) -> String {
        if !self.mb && b >= 1073741824 {
            format!("{:.1} GB", b as f64 / 1073741824.0)
        } else {
            format!("{:.1} MB", b as f64 / 1048576.0)
        }
    }
    fn rate(&self, bps: f64) -> String {
        let bps = bps.max(0.0) + 0.0;
        if self.bytes {
            if bps < 1048576.0 {
                return format!("{:.*} KB/s", if bps < 10240.0 { 1 } else { 0 }, bps / 1024.0);
            }
            return format!("{:.1} MB/s", bps / 1048576.0);
        }
        let bits = bps * 8.0;
        if bits < 1e6 {
            format!("{:.*} Kbps", if bits < 1e4 { 1 } else { 0 }, bits / 1e3)
        } else {
            format!("{:.*} Mbps", if bits < 1e8 { 1 } else { 0 }, bits / 1e6)
        }
    }
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn disk_rate(b: f64) -> String {
    if b < 1048576.0 {
        format!("{:.0} KB/s", b / 1024.0)
    } else {
        format!("{:.1} MB/s", b / 1048576.0)
    }
}
fn gib(b: u64) -> String {
    format!("{} GB", (b as f64 / 1073741824.0).round() as u64)
}
fn size(b: u64) -> String {
    if b as f64 >= 1e12 {
        format!("{:.2} TB", b as f64 / 1e12)
    } else {
        format!("{} GB", (b as f64 / 1e9).round() as u64)
    }
}
fn pct(v: Option<f32>, d: usize) -> String {
    v.map(|v| format!("{v:.d$}%")).unwrap_or_else(|| "\u{2013}".into())
}
fn mhz(v: Option<u32>) -> String {
    match v {
        None => "\u{2013}".into(),
        Some(v) if v >= 1000 => format!("{:.2} GHz", v as f32 / 1000.0),
        Some(v) => format!("{v} MHz"),
    }
}
fn watts(v: Option<f32>) -> String {
    v.map(|v| format!("{} W", v.round() as i32)).unwrap_or_else(|| "\u{2013}".into())
}
fn uptime(s: u64) -> String {
    let (d, h, m) = (s / 86400, (s % 86400) / 3600, (s % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}
/// A temperature warms its text past a limit.
fn hot(c: Option<f32>, warm: f32, high: f32) -> &'static str {
    match c {
        Some(c) if c >= high => "danger",
        Some(c) if c >= warm => "warn",
        _ => "",
    }
}
fn short(name: &str) -> String {
    let mut s = name.to_string();
    for w in ["(R)", "(TM)", "(r)", "(tm)", "NVIDIA ", "GeForce ", "AMD ", " Processor"] {
        s = s.replace(w, "");
    }
    if let Some(i) = s.find("-Core") {
        // "… 16-Core Processor": drop the core count and what follows.
        if let Some(sp) = s[..i].rfind(' ') {
            s.truncate(sp);
        }
    }
    s.trim().to_string()
}
/// "12 s ago", "3 min ago", "2 h 5 min ago".
fn ago(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        if s < 2 { "Now".into() } else { format!("{s} s ago") }
    } else if s < 3600 {
        format!("{} min ago", s / 60)
    } else {
        format!("{} h {} min ago", s / 3600, (s % 3600) / 60)
    }
}

/// Something that needs Lumora's helper, said plainly.
fn helper_error(e: String) -> String {
    match e.as_str() {
        "helper" | "Lumora's helper isn't set up" => "needs-helper".into(),
        "helper-old" => "helper-old".into(),
        _ => e,
    }
}

// ---- Charts (syschart.js) -------------------------------------------------------------

struct ChartOpts<'a> {
    key: &'a str,
    series: Vec<(&'a str, String, Color)>,
    /// (at, values in series order)
    points: Vec<(u64, Vec<Option<f32>>)>,
    span: u64,
    now: u64,
    min: Option<f32>,
    max: Option<f32>,
    zero: bool,
    min_range: f32,
    fmt: &'a dyn Fn(f32) -> String,
    axis: &'a dyn Fn(f32) -> String,
    tip: &'a dyn Fn(f32) -> String,
    gap: u64,
    ticks: Vec<(u64, String)>,
    area: bool,
}

fn magnitude(v: f32) -> f32 {
    let a = if v.abs() > 0.0 { v.abs() } else { 1.0 };
    let m = 10f32.powf(a.log10().floor());
    if a / m >= 5.0 { m } else { m / 2.0 }
}
fn nice_floor(v: f32) -> f32 {
    let s = magnitude(v);
    (v / s).floor() * s
}
fn nice_ceil(v: f32) -> f32 {
    let s = magnitude(v);
    (v / s).ceil() * s
}

fn draw_chart(o: ChartOpts) -> ChartData {
    let (w, h) = st(|s| s.sizes.get(o.key).copied().unwrap_or((800.0, 150.0)));
    let hover = st(|s| s.hover.get(o.key).copied().unwrap_or(-1.0));
    let t0 = o.now.saturating_sub(o.span);
    let (mut lo, mut hi) = (o.min, o.max);
    if lo.is_none() || hi.is_none() {
        let (mut a, mut b) = (f32::MAX, f32::MIN);
        for (at, vs) in &o.points {
            if *at < t0 {
                continue;
            }
            for v in vs.iter().flatten() {
                a = a.min(*v);
                b = b.max(*v);
            }
        }
        if a == f32::MAX {
            a = 0.0;
            b = 1.0;
        }
        if lo.is_none() {
            lo = Some(if o.zero { 0.0 } else { nice_floor(a - (b - a) * 0.1) });
        }
        if hi.is_none() {
            let v = b + (b - a) * 0.1;
            hi = Some(nice_ceil(if v != 0.0 { v } else { 1.0 }));
        }
        if hi.unwrap() - lo.unwrap() < o.min_range {
            hi = Some(lo.unwrap() + o.min_range);
        }
    }
    let (lo, hi) = (lo.unwrap(), hi.unwrap());
    let fx = |t: u64| (t as f64 - t0 as f64) as f32 / o.span as f32;
    let fy = |v: f32| 1.0 - (v.clamp(lo, hi) - lo) / (hi - lo);
    let yticks: Vec<Tick> = (0..=3)
        .map(|i| {
            let v = lo + (hi - lo) * i as f32 / 3.0;
            Tick { frac: fy(v), label: (o.axis)(v).into() }
        })
        .collect();
    let xticks: Vec<Tick> = o.ticks.iter().map(|(ms, l)| Tick { frac: fx(o.now.saturating_sub(*ms)), label: l.clone().into() }).collect();
    let latest = |i: usize| o.points.iter().rev().find_map(|(_, v)| v[i]);
    let mut ends: Vec<(usize, f32)> = (0..o.series.len()).filter_map(|i| latest(i).map(|v| (i, fy(v)))).collect();
    ends.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    for i in 1..ends.len() {
        ends[i].1 = ends[i].1.max(ends[i - 1].1 + 13.0 / h.max(1.0));
    }
    let series: Vec<Series> = o
        .series
        .iter()
        .enumerate()
        .map(|(i, (_, name, color))| {
            let mut d = String::new();
            let mut prev: Option<u64> = None;
            let mut first_x = None;
            let mut last_x = 0.0;
            for (at, vs) in &o.points {
                match vs[i] {
                    Some(v) if *at + o.gap >= t0 => {
                        let m = if prev.map(|p| at - p > o.gap).unwrap_or(true) { "M" } else { "L" };
                        let x = fx(*at) * w;
                        d.push_str(&format!("{m}{x:.1} {:.1} ", fy(v) * h));
                        first_x.get_or_insert(x);
                        last_x = x;
                        prev = Some(*at);
                    }
                    _ => prev = None,
                }
            }
            let area = if o.area && o.series.len() == 1 && !d.is_empty() {
                format!("{d}L{last_x:.1} {h:.1} L{:.1} {h:.1} Z", first_x.unwrap_or(0.0).max(0.0))
            } else {
                String::new()
            };
            Series {
                name: name.clone().into(),
                color: *color,
                commands: d.into(),
                area: area.into(),
                value: latest(i).map(|v| (o.fmt)(v)).unwrap_or_default().into(),
                end: ends.iter().find(|e| e.0 == i).map(|e| e.1).unwrap_or(0.0),
                hidden: false,
            }
        })
        .collect();
    let mut data = ChartData { tip_x: -1.0, ..Default::default() };
    if hover >= 0.0 && !o.points.is_empty() {
        let t = t0 + (hover.clamp(0.0, 1.0) as f64 * o.span as f64) as u64;
        if let Some((at, vs)) = o.points.iter().min_by_key(|(at, _)| at.abs_diff(t)) {
            if at.abs_diff(t) < o.gap {
                data.tip_x = fx(*at);
                data.tip_title = ago(o.now.saturating_sub(*at)).into();
                data.tip_rows = model(
                    o.series
                        .iter()
                        .enumerate()
                        .filter_map(|(i, (_, n, c))| vs[i].map(|v| TipRow { name: n.clone().into(), color: *c, value: (o.tip)(v).into(), y: fy(v) }))
                        .collect(),
                );
            }
        }
    }
    data.series = model(series);
    data.yticks = model(yticks);
    data.xticks = model(xticks);
    data
}

/// A tiny no-axis sparkline over the last minute (for the gauges).
fn spark(live: &VecDeque<(u64, [Option<f32>; 5])>, idx: usize, now: u64, (w, h): (f32, f32)) -> String {
    let span = 60_000u64;
    let t0 = now.saturating_sub(span);
    let mut d = String::new();
    let mut prev: Option<u64> = None;
    for (at, v) in live {
        match v[idx] {
            Some(v) if *at + 6000 >= t0 => {
                let px = (*at as f64 - t0 as f64) as f32 / span as f32 * w;
                let py = h - 1.0 - (v.clamp(0.0, 100.0) / 100.0) * (h - 2.0);
                let m = if prev.map(|p| at - p > 12000).unwrap_or(true) { "M" } else { "L" };
                d.push_str(&format!("{m}{px:.1} {py:.1} "));
                prev = Some(*at);
            }
            _ => prev = None,
        }
    }
    d
}

// ---- Monitor -------------------------------------------------------------------------

pub fn start_monitor(_ui: &AppWindow, core: Arc<Core>) {
    let c1 = core.clone();
    let c2 = core.clone();
    core.monitor.start(crate::monitor::Hooks {
        settings: Box::new(move || Some(c1.settings())),
        coolers: Box::new(move || c2.cooling.views()),
        notify: Box::new(|t, b| crate::platform::notify(t, b)),
        tray_icon: Box::new(|x| crate::platform::set_tray_icon(x)),
        system: Box::new(|e| post(move |c| on_sample(c, e))),
        processes: Box::new(|rows| post(move |c| on_processes(c, rows))),
    });
}

fn on_sample(c: &mut Ctl, e: crate::monitor::SystemEvent) {
    let s = &e.sample;
    let down: f64 = s.net.iter().map(|n| n.down).sum();
    let up: f64 = s.net.iter().map(|n| n.up).sum();
    st(|st| {
        st.live.push_back((s.at, [Some(s.cpu.usage), s.gpu.as_ref().and_then(|g| g.usage), Some(s.memory.percent), Some(down as f32), Some(up as f32)]));
        while st.live.front().map(|f| f.0 + LIVE_KEEP < s.at).unwrap_or(false) {
            st.live.pop_front();
        }
    });
    overlay::on_sample(c, &e);
    st(|st| {
        st.sample = Some(e.sample);
        st.sensors = e.sensors;
    });
    if c.page() == "system" && c.window_visible {
        update(c);
    }
}

fn on_processes(c: &mut Ctl, rows: Vec<ProcessRow>) {
    st(|s| s.procs = Some(rows));
    if !c.window_visible {
        return;
    }
    match st(|s| s.page.clone()).as_deref() {
        Some("processes") => update_processes(c),
        Some("overview") => update_overview(c),
        _ => {}
    }
}

fn sync_watch(c: &Ctl) {
    let page = st(|s| s.page.clone());
    let want: HashSet<String> = match page {
        Some(p) if c.window_visible => watch_for(&p).iter().map(|s| s.to_string()).collect(),
        _ => HashSet::new(),
    };
    let have = st(|s| std::mem::replace(&mut s.watching, want.clone()));
    for w in have.difference(&want) {
        c.core.monitor.watch(w, false);
    }
    for w in want.difference(&have) {
        c.core.monitor.watch(w, true);
    }
}

/// Fills the live charts from the history when a page opens.
fn seed_live(c: &Ctl) {
    if st(|s| s.live.len() > 20) {
        return;
    }
    let pts = c.core.monitor.history.lock().unwrap().range(now_ms().saturating_sub(3 * 60_000), 720);
    st(|s| {
        let since = s.live.front().map(|f| f.0).unwrap_or(u64::MAX);
        let mut seeded: VecDeque<_> = pts
            .iter()
            .filter(|p| p.at < since)
            .map(|p| (p.at, [p.get("cpu_usage"), p.get("gpu_usage"), p.get("ram"), p.get("net_down"), p.get("net_up")]))
            .collect();
        seeded.extend(s.live.drain(..));
        s.live = seeded;
    });
}

// ---- Sidebar --------------------------------------------------------------------------

pub fn nav_rows(c: &Ctl) -> Vec<NavRow> {
    let on_system = c.selected.starts_with("sys:");
    let folded = c.folded.contains("system") && !on_system;
    let mut rows = vec![NavRow { kind: "group".into(), id: "system".into(), name: "System".into(), foldable: true, folded, ..Default::default() }];
    if !folded {
        for (id, name, icon) in PAGES {
            rows.push(NavRow { kind: "item".into(), id: format!("sys:{id}").into(), name: name.into(), icon: icon.into(), ..Default::default() });
        }
    }
    rows.push(NavRow { kind: "overlay".into(), id: "overlay".into(), name: "Mini overlay".into(), checked: overlay::shown(), ..Default::default() });
    rows
}

// ---- Page frame -----------------------------------------------------------------------

pub fn render_head(c: &Ctl) {
    let ui = c.ui();
    let k = ui.global::<Sys>();
    let page = page_of(&c.selected).unwrap_or("overview").to_string();
    let name = PAGES.iter().find(|p| p.0 == page).map(|p| p.1).unwrap_or("System");
    k.set_title(name.into());
    let u = units(c);
    let s = st(|s| s.sample.clone());
    let sub = match page.as_str() {
        "overview" => "Live usage and temperatures for your whole PC.".to_string(),
        "cpu" => s.as_ref().map(|s| s.cpu.name.clone()).unwrap_or_else(|| "Processor".into()),
        "gpu" => s.as_ref().and_then(|s| s.gpu.as_ref().map(|g| g.name.clone())).unwrap_or_else(|| "Graphics card".into()),
        "memory" => s.as_ref().map(|s| format!("{} installed", u.mem(Some(s.memory.total), 0))).unwrap_or_else(|| "Memory".into()),
        "processes" => "Everything running right now. Right-click a process for more.".into(),
        "startup" => "Apps that open when you sign in. Switching one off works exactly like Task Manager.".into(),
        "services" => "Background services Windows runs.".into(),
        "storage" => "Your drives, their health, and network traffic.".into(),
        "sensors" => "Every reading Lumora has, with the lowest and highest since it started.".into(),
        "history" => "Readings kept for the last 24 hours, with a log saved each day.".into(),
        "specs" => "What\u{2019}s inside this PC.".into(),
        _ => String::new(),
    };
    k.set_sub(sub.into());
    let (action, icon) = match page.as_str() {
        "specs" => ("Copy specs", "copy"),
        "history" => ("Export CSV", "download"),
        "sensors" => ("Reset min/max", "reset"),
        "services" | "startup" | "storage" => ("Refresh", "reset"),
        _ => ("", ""),
    };
    k.set_action(action.into());
    k.set_action_icon(icon.into());
}

pub fn render_page(c: &mut Ctl) {
    let page = page_of(&c.selected).unwrap_or("overview").to_string();
    let changed_page = st(|s| s.page.as_deref() != Some(&page));
    st(|s| s.page = Some(page.clone()));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    if changed_page {
        k.set_menu_open(false);
        k.set_scroll_y(0.0);
        st(|s| {
            s.history_timer = None;
            s.fp.clear();
        });
    }
    k.set_page(page.clone().into());
    sync_watch(c);
    if st(|s| s.sample.is_none()) {
        if let Some(sample) = c.core.monitor.latest() {
            let sensors = c.core.monitor.sensors();
            st(|s| {
                s.sample = Some(sample);
                s.sensors = sensors;
            });
        }
    }
    if ["overview", "cpu", "gpu", "memory"].contains(&page.as_str()) {
        seed_live(c);
    }
    load(c, &page, false);
    if page == "history" {
        load_history(c);
        let t = Timer::default();
        t.start(TimerMode::Repeated, Duration::from_secs(15), || with(load_history));
        st(|s| s.history_timer = Some(t));
    }
    update(c);
}

/// Called when another (non-System) page opens, or the window hides.
pub fn leave(c: &mut Ctl) {
    if st(|s| s.page.is_none()) {
        return;
    }
    st(|s| {
        s.page = None;
        s.history_timer = None;
    });
    c.ui().global::<Sys>().set_menu_open(false);
    sync_watch(c);
}

/// Data a page fetches once when it opens (lists, specs, plans…).
fn load(c: &Ctl, page: &str, fresh: bool) {
    fn get<T: Send + 'static>(
        c: &Ctl,
        key: &'static str,
        fresh: bool,
        have: impl Fn(&State) -> bool,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        put: impl FnOnce(&mut State, T) + Send + 'static,
    ) {
        let _ = c;
        if (!fresh && st(|s| have(s))) || st(|s| s.loading.contains(key)) {
            return;
        }
        st(|s| s.loading.insert(key));
        std::thread::spawn(move || {
            let r = work();
            post(move |c| {
                st(|s| {
                    s.loading.remove(key);
                    match r {
                        Ok(v) => {
                            s.error.remove(key);
                            put(s, v);
                        }
                        Err(e) => {
                            s.error.insert(key, e);
                        }
                    }
                });
                if c.page() == "system" {
                    update(c);
                }
            });
        });
    }
    let host = c.core.monitor.clone();
    match page {
        "overview" => get(c, "plans", fresh, |s| s.plans.is_some(), || Ok(monitor::power::plans()), |s, v| s.plans = Some(v)),
        "memory" | "specs" => get(
            c,
            "specs",
            fresh,
            |s| s.specs.is_some(),
            || {
                let specs = monitor::specs::gather();
                let text = monitor::specs::as_text(&specs);
                Ok(Specs { specs, text })
            },
            |s, v| s.specs = Some(v),
        ),
        "startup" => get(c, "startup", fresh, |s| s.startup.is_some(), || Ok(monitor::startup::list()), |s, v| s.startup = Some(v)),
        "services" => get(c, "services", fresh, |s| s.services.is_some(), || Ok(monitor::services::list()), |s, v| s.services = Some(v)),
        "storage" => get(
            c,
            "storage",
            fresh,
            |s| s.storage.is_some(),
            move || {
                let volumes = monitor::storage::volumes();
                let (disks, health_error) = match host.disk_health(fresh) {
                    Ok(d) => (d, None),
                    Err(e) => (Vec::new(), Some(helper_error(e))),
                };
                Ok(Storage { volumes, disks, health_error })
            },
            |s, v| s.storage = Some(v),
        ),
        _ => {}
    }
}

/// Redraws the open page's live parts.
fn update(c: &mut Ctl) {
    let Some(page) = st(|s| s.page.clone()) else { return };
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_empty("".into());
    k.set_helper_text("".into());
    k.set_helper_button("".into());
    k.set_freed(st(|s| s.freed.clone()).into());
    k.set_freeing(st(|s| s.freeing));
    match page.as_str() {
        "overview" => update_overview(c),
        "cpu" => update_cpu(c),
        "gpu" => update_gpu(c),
        "memory" => update_memory(c),
        "processes" => update_processes(c),
        "startup" => update_startup(c),
        "services" => update_services(c),
        "storage" => update_storage(c),
        "sensors" => update_sensors(c),
        "history" => draw_history(c),
        "specs" => update_specs(c),
        _ => {}
    }
    if ["cpu", "gpu", "memory"].contains(&page.as_str()) {
        render_head(c);
    }
}

fn helper_note(c: &Ctl, err: Option<&str>, what: &str) {
    let ui = c.ui();
    let k = ui.global::<Sys>();
    match err {
        None => {}
        Some(e @ ("needs-helper" | "helper-old")) => {
            let old = e == "helper-old";
            k.set_helper_text(
                format!(
                    "{} to {what}. It\u{2019}s the same one-time setup as CPU temperature: Windows asks once.",
                    if old { "Lumora\u{2019}s helper needs a quick update" } else { "This needs Lumora\u{2019}s helper" }
                )
                .into(),
            );
            k.set_helper_button(if old { "Update the helper" } else { "Set it up" }.into());
            k.set_helper_error(false);
        }
        Some(e) => {
            k.set_helper_text(e.into());
            k.set_helper_error(true);
        }
    }
}

// ---- Overview ---------------------------------------------------------------------------

fn kv(k: &str, v: String, tone: &str) -> KV {
    KV { k: k.into(), v: v.into(), tone: tone.into() }
}

fn update_overview(c: &mut Ctl) {
    let u = units(c);
    let ui = c.ui();
    let k = ui.global::<Sys>();
    let (s, live, sz) = st(|s| (s.sample.clone(), s.live.clone(), s.sizes.get("spark").copied().unwrap_or((260.0, 36.0))));
    let now = s.as_ref().map(|s| s.at).unwrap_or_else(now_ms);
    let gauges: Vec<Gauge> = ["cpu", "gpu", "memory"]
        .iter()
        .map(|g| {
            let mut x = Gauge { key: (*g).into(), ..Default::default() };
            let Some(s) = &s else {
                x.title = match *g {
                    "cpu" => "CPU",
                    "gpu" => "GPU",
                    _ => "Memory",
                }
                .into();
                x.empty = "Reading\u{2026}".into();
                return x;
            };
            match *g {
                "cpu" => {
                    x.title = "CPU".into();
                    x.hint = short(&s.cpu.name).into();
                    x.value = s.cpu.usage;
                    x.has_value = true;
                    x.color = rgb(CPU);
                    x.label = "usage".into();
                    x.rows = model(vec![
                        kv("Temperature", u.temp(s.cpu.temp, true), hot(s.cpu.temp, 80.0, 90.0)),
                        kv("Speed", mhz(s.cpu.clock_mhz), ""),
                        kv("Power", watts(s.cpu.power), ""),
                    ]);
                    x.spark = spark(&live, 0, now, sz).into();
                }
                "gpu" => {
                    x.title = "GPU".into();
                    match &s.gpu {
                        Some(gpu) => {
                            x.hint = short(&gpu.name).into();
                            x.value = gpu.usage.unwrap_or(0.0);
                            x.has_value = gpu.usage.is_some();
                            x.color = rgb(GPU);
                            x.label = "usage".into();
                            x.rows = model(vec![
                                kv("Temperature", u.temp(gpu.temp, true), hot(gpu.temp, 75.0, 85.0)),
                                kv("Clock", mhz(gpu.core_mhz), ""),
                                kv("Power", watts(gpu.power), ""),
                                kv(
                                    "Video memory",
                                    match gpu.vram_used {
                                        Some(used) => format!("{} of {}", u.mem(Some(used), 1), u.mem(gpu.vram_total, 0)),
                                        None => "\u{2013}".into(),
                                    },
                                    "",
                                ),
                            ]);
                            x.spark = spark(&live, 1, now, sz).into();
                        }
                        None => x.empty = "Lumora reads NVIDIA graphics cards. None was found.".into(),
                    }
                }
                _ => {
                    let m = &s.memory;
                    x.title = "Memory".into();
                    x.hint = u.mem(Some(m.total), 0).into();
                    x.value = m.percent;
                    x.has_value = true;
                    x.color = rgb(THIRD);
                    x.label = "in use".into();
                    x.rows = model(vec![
                        kv("In use", u.mem(Some(m.used), 1), ""),
                        kv("Available", u.mem(Some(m.available), 1), ""),
                        kv("Cached", u.mem(Some(m.cached), 1), ""),
                    ]);
                    x.spark = spark(&live, 2, now, sz).into();
                }
            }
            x
        })
        .collect();
    k.set_gauges(model(gauges));
    if let Some(s) = &s {
        let down: f64 = s.net.iter().map(|n| n.down).sum();
        let up: f64 = s.net.iter().map(|n| n.up).sum();
        let net = vec![kv("Download", u.rate(down), ""), kv("Upload", u.rate(up), "")];
        if changed("net", format!("{net:?}")) {
            k.set_net(model(net));
        }
    }
    // The five busiest apps, from the process list.
    match st(|s| s.procs.clone()) {
        None => {
            k.set_top(model(Vec::new()));
            k.set_top_empty("Reading\u{2026}".into());
        }
        Some(rows) => {
            let mut list = entries(&rows);
            list.sort_by(|a, b| b.cpu.partial_cmp(&a.cpu).unwrap().then(b.memory.cmp(&a.memory)));
            list.truncate(5);
            let rows: Vec<Row> = list
                .iter()
                .map(|e| {
                    let mut r = entry_row(e, &u, false, false);
                    r.cells = model(vec![
                        cell(&e.label, ""),
                        num_cell(pct(Some(e.cpu), 1), 0.0),
                        num_cell(u.proc_mem(e.memory), 0.0),
                    ]);
                    r.chev = "-".into();
                    r
                })
                .collect();
            k.set_top(model(rows));
            k.set_top_empty("".into());
        }
    }
    let (plans, err) = st(|s| (s.plans.clone(), s.error.get("plans").cloned()));
    match (err, plans) {
        (Some(e), _) => {
            k.set_plans(model(Vec::new()));
            k.set_plans_note(e.into());
        }
        (None, None) => k.set_plans_note("".into()),
        (None, Some(p)) if p.is_empty() => {
            k.set_plans(model(Vec::new()));
            k.set_plans_note("Windows didn\u{2019}t list any power plans.".into());
        }
        (None, Some(p)) => {
            let items: Vec<SegItem> = p.iter().map(|x| SegItem { value: x.id.clone().into(), label: x.name.clone().into(), icon: "".into() }).collect();
            if changed("plans", format!("{items:?}")) {
                k.set_plans(model(items));
            }
            k.set_plan(p.iter().find(|x| x.active).map(|x| x.id.clone()).unwrap_or_default().into());
            k.set_plans_note("".into());
        }
    }
}

// ---- Details ----------------------------------------------------------------------------

fn stat(label: &str, value: String, sub: String, tone: &str) -> Stat {
    Stat { label: label.into(), value: value.into(), sub: sub.into(), tone: tone.into() }
}

fn set_stats(c: &Ctl, stats: Vec<Stat>) {
    let rows: Vec<StatRow> = stats.chunks(3).map(|ch| StatRow { items: model(ch.to_vec()) }).collect();
    if changed("stats", format!("{stats:?}")) {
        c.ui().global::<Sys>().set_stat_rows(model(rows));
    }
}

fn detail_chart(c: &Ctl, idx: usize, color: u32, name: &str) {
    let (live, now) = st(|s| (s.live.clone(), s.sample.as_ref().map(|s| s.at).unwrap_or_else(now_ms)));
    let fmt = |v: f32| format!("{}%", v.round() as i32);
    let tip = |v: f32| format!("{v:.1}%");
    let data = draw_chart(ChartOpts {
        key: "detail",
        series: vec![("v", name.to_string(), rgb(color))],
        points: live.iter().map(|(at, v)| (*at, vec![v[idx]])).collect(),
        span: 120_000,
        now,
        min: Some(0.0),
        max: Some(100.0),
        zero: false,
        min_range: 1.0,
        fmt: &fmt,
        axis: &fmt,
        tip: &tip,
        gap: 12_000,
        ticks: vec![(120_000, "2 min ago".into()), (60_000, "1 min".into()), (0, "now".into())],
        area: true,
    });
    c.ui().global::<Sys>().set_detail(data);
}

fn update_cpu(c: &mut Ctl) {
    let Some(s) = st(|s| s.sample.clone()) else { return };
    let u = units(c);
    let cpu = &s.cpu;
    set_stats(
        c,
        vec![
            stat("Usage", pct(Some(cpu.usage), 0), String::new(), ""),
            stat("Speed", mhz(cpu.clock_mhz), cpu.base_mhz.map(|b| format!("Base {}", mhz(Some(b)))).unwrap_or_default(), ""),
            stat(
                "Temperature",
                u.temp(cpu.temp, true),
                if cpu.temp.is_none() { "Turn on CPU temperature on a cooler page".into() } else { String::new() },
                hot(cpu.temp, 80.0, 90.0),
            ),
            stat("Power", watts(cpu.power), if cpu.power.is_none() { "Needs Lumora\u{2019}s helper".into() } else { "Package".into() }, ""),
            stat(
                "Processes",
                group_digits(cpu.processes as u64),
                format!("{} threads \u{b7} {} handles", group_digits(cpu.threads as u64), group_digits(cpu.handles as u64)),
                "",
            ),
            stat("Up time", uptime(cpu.uptime_s), String::new(), ""),
        ],
    );
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_chart_title("Usage".into());
    detail_chart(c, 0, CPU, "CPU usage");
    k.set_cores(model(cpu.cores.clone()));
    k.set_cores_note(format!("{} logical processors", cpu.cores.len()).into());
}

fn update_gpu(c: &mut Ctl) {
    let Some(s) = st(|s| s.sample.clone()) else { return };
    let u = units(c);
    let ui = c.ui();
    let k = ui.global::<Sys>();
    let Some(g) = &s.gpu else {
        set_stats(c, Vec::new());
        k.set_empty("Lumora reads NVIDIA graphics cards. None was found on this PC.".into());
        k.set_show_vram(false);
        return;
    };
    set_stats(
        c,
        vec![
            stat("Usage", pct(g.usage, 0), String::new(), ""),
            stat("Temperature", u.temp(g.temp, true), String::new(), hot(g.temp, 75.0, 85.0)),
            stat("Core clock", mhz(g.core_mhz), g.mem_mhz.map(|m| format!("Memory {}", mhz(Some(m)))).unwrap_or_default(), ""),
            stat("Power", watts(g.power), String::new(), ""),
            stat("Fan", g.fan.map(|f| format!("{f}%")).unwrap_or_else(|| "\u{2013}".into()), String::new(), ""),
            stat("Driver", g.driver.clone().unwrap_or_else(|| "\u{2013}".into()), String::new(), ""),
        ],
    );
    k.set_chart_title("Usage".into());
    detail_chart(c, 1, GPU, "GPU usage");
    match (g.vram_used, g.vram_total) {
        (Some(used), Some(total)) if total > 0 => {
            k.set_show_vram(true);
            k.set_vram(used as f32 / total as f32);
            k.set_vram_note(format!("{} of {}", u.mem(Some(used), 1), u.mem(Some(total), 0)).into());
        }
        _ => k.set_show_vram(false),
    }
}

fn sticks_table(sticks: &[monitor::specs::RamStick], rated: bool) -> TableCard {
    TableCard {
        title: "Memory sticks".into(),
        note: "".into(),
        cols: model(cols(&[("slot", "Slot", false, 1.0), ("size", "Size", false, 0.8), ("kind", "Type", false, 0.8), ("speed", "Speed", false, 1.4), ("maker", "Maker", false, 1.2), ("part", "Part", false, 1.6)])),
        rows: model(
            sticks
                .iter()
                .map(|r| {
                    let speed = if r.configured > 0 { r.configured } else { r.speed };
                    plain_row(
                        &r.slot,
                        vec![
                            cell(&r.slot, ""),
                            cell(&gib(r.size), ""),
                            cell(&r.kind, ""),
                            cell(
                                &format!(
                                    "{speed} MT/s{}",
                                    if rated && r.speed > 0 && r.configured > 0 && r.speed != r.configured { format!(" (rated {})", r.speed) } else { String::new() }
                                ),
                                "",
                            ),
                            cell(&r.maker, ""),
                            cell(&r.part, ""),
                        ],
                    )
                })
                .collect(),
        ),
    }
}

fn update_memory(c: &mut Ctl) {
    let Some(s) = st(|s| s.sample.clone()) else { return };
    let u = units(c);
    let m = &s.memory;
    set_stats(
        c,
        vec![
            stat("In use", u.mem(Some(m.used), 1), format!("{} of {}", pct(Some(m.percent), 0), u.mem(Some(m.total), 0)), ""),
            stat("Available", u.mem(Some(m.available), 1), String::new(), ""),
            stat("Cached", u.mem(Some(m.cached), 1), String::new(), ""),
            stat("Committed", u.mem(Some(m.committed), 1), format!("of {}", u.mem(Some(m.commit_limit), 1)), ""),
        ],
    );
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_chart_title("Memory in use".into());
    detail_chart(c, 2, THIRD, "Memory in use");
    let used = m.used;
    let cached = m.cached.min(m.total.saturating_sub(used));
    let total = m.total.max(1) as f32;
    k.set_show_mem_use(true);
    k.set_mem_bars(model(vec![
        Bar { frac: used as f32 / total, color: rgb(THIRD) },
        Bar { frac: cached as f32 / total, color: Color::from_argb_u8(0x80, 0x8b, 0x6c, 0xff) },
    ]));
    let legend = vec![
        LegendItem { key: "used".into(), name: "In use".into(), color: rgb(THIRD), value: u.mem(Some(used), 1).into(), off: false },
        LegendItem { key: "cached".into(), name: "Cached".into(), color: Color::from_argb_u8(0x80, 0x8b, 0x6c, 0xff), value: u.mem(Some(m.cached), 1).into(), off: false },
        LegendItem {
            key: "free".into(),
            name: "Free".into(),
            color: Color::from_argb_u8(0x26, 0xff, 0xff, 0xff),
            value: u.mem(Some(m.total.saturating_sub(used + cached)), 1).into(),
            off: false,
        },
    ];
    k.set_mem_legend(model(legend));
    let tables = st(|s| s.specs.as_ref().map(|sp| sp.specs.ram.clone())).filter(|r| !r.is_empty()).map(|r| vec![sticks_table(&r, true)]).unwrap_or_default();
    if changed("tables", format!("mem{}", tables.len())) {
        k.set_tables(model(tables));
    }
}

// ---- Processes ----------------------------------------------------------------------------

struct Entry {
    key: String,
    group: &'static str,
    name: String,
    label: String,
    path: Option<String>,
    rows: Vec<ProcessRow>,
    cpu: f32,
    memory: u64,
    disk: f64,
    gpu: f32,
}

/// Processes grouped by program: "Chrome (14)" like Task Manager.
fn entries(rows: &[ProcessRow]) -> Vec<Entry> {
    let apps: HashSet<String> = rows.iter().filter(|r| r.group == "app").map(|r| r.name.to_lowercase()).collect();
    let mut order: Vec<String> = Vec::new();
    let mut by: HashMap<String, Entry> = HashMap::new();
    for r in rows {
        let group = if apps.contains(&r.name.to_lowercase()) { "app" } else { r.group };
        let key = format!("{group}|{}", r.name.to_lowercase());
        let e = by.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Entry {
                key: key.clone(),
                group,
                name: r.name.clone(),
                label: if r.description.is_empty() { r.name.clone() } else { r.description.clone() },
                path: r.path.clone(),
                rows: Vec::new(),
                cpu: 0.0,
                memory: 0,
                disk: 0.0,
                gpu: 0.0,
            }
        });
        e.rows.push(r.clone());
        e.cpu += r.cpu;
        e.memory += r.memory;
        e.disk += r.disk;
        e.gpu = e.gpu.max(r.gpu);
        if r.group == "app" && !r.description.is_empty() {
            e.label = r.description.clone();
        }
        if e.path.is_none() && r.path.is_some() {
            e.path = r.path.clone();
        }
    }
    order.into_iter().filter_map(|k| by.remove(&k)).collect()
}

fn status_of(e: &Entry) -> &'static str {
    if e.rows.iter().all(|r| r.status == "suspended") {
        "Suspended"
    } else if e.rows.iter().any(|r| r.status == "efficiency") {
        "Efficiency mode"
    } else {
        ""
    }
}

/// A program's icon, asked for once per file (the letter until it arrives).
fn icon_for(path: Option<&str>) -> Option<slint::Image> {
    let p = path?;
    let found = st(|s| s.icons.get(p).cloned());
    match found {
        Some(i) => i,
        None => {
            let first = st(|s| {
                let first = s.want_icons.is_empty();
                s.want_icons.insert(p.to_string());
                first
            });
            if first {
                let t = Timer::default();
                t.start(TimerMode::SingleShot, Duration::from_millis(30), fetch_icons);
                std::mem::forget(t);
            }
            None
        }
    }
}

fn fetch_icons() {
    let paths: Vec<String> = st(|s| {
        let v: Vec<String> = s.want_icons.drain().take(400).collect();
        for p in &v {
            s.icons.insert(p.clone(), None);
        }
        v
    });
    if paths.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let found: Vec<(String, Option<Vec<u8>>)> = paths.into_iter().map(|p| (p.clone(), monitor::icons::icon_png(&p))).collect();
        post(move |c| {
            st(|s| {
                for (p, png) in found {
                    let img = png.and_then(|b| image::load_from_memory(&b).ok()).map(|i| {
                        let i = i.to_rgba8();
                        let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(i.as_raw(), i.width(), i.height());
                        slint::Image::from_rgba8(buf)
                    });
                    s.icons.insert(p, img);
                }
                s.procs_fp.clear();
                s.fp.remove("startup");
            });
            if c.page() == "system" {
                update(c);
            }
        });
    });
}

fn letter_hue(name: &str, label: &str) -> (String, f32) {
    let letter = label.trim().chars().next().or_else(|| name.chars().next()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into());
    let mut h: u32 = 0;
    for ch in name.chars() {
        h = (h * 31 + ch as u32) % 360;
    }
    (letter, h as f32)
}

fn cell(text: &str, sub: &str) -> Cell {
    Cell { text: text.into(), sub: sub.into(), ..Default::default() }
}
fn num_cell(text: String, heat: f32) -> Cell {
    Cell { text: text.into(), heat, ..Default::default() }
}
fn plain_row(key: &str, cells: Vec<Cell>) -> Row {
    Row { key: key.into(), kind: "row".into(), cells: model(cells), chev: "-".into(), ..Default::default() }
}
fn cols(list: &[(&str, &str, bool, f32)]) -> Vec<Col> {
    list.iter().map(|(k, t, num, w)| Col { key: (*k).into(), title: (*t).into(), num: *num, w: *w, sort: "".into() }).collect()
}

fn entry_row(e: &Entry, u: &Units, open: bool, picked: bool) -> Row {
    let icon = icon_for(e.path.as_deref());
    let (letter, hue) = letter_hue(&e.name, &e.label);
    let many = e.rows.len() > 1;
    let heat = |v: f32, full: f32| if v > 0.05 { (v / full).min(1.0) } else { 0.0 };
    Row {
        key: e.key.clone().into(),
        kind: "row".into(),
        cells: model(vec![
            Cell { text: e.label.clone().into(), ..Default::default() },
            cell(status_of(e), ""),
            num_cell(pct(Some(e.cpu), 1), heat(e.cpu, 25.0)),
            num_cell(u.proc_mem(e.memory), heat(e.memory as f32, 2147483648.0)),
            num_cell(disk_rate(e.disk), heat(e.disk as f32, 20971520.0)),
            num_cell(pct(Some(e.gpu), 0), heat(e.gpu, 50.0)),
        ]),
        chev: if many { if open { "\u{25be}" } else { "\u{25b8}" } } else { "" }.into(),
        has_icon: icon.is_some(),
        icon: icon.unwrap_or_default(),
        letter: letter.into(),
        hue,
        count: if many { format!("({})", e.rows.len()) } else { String::new() }.into(),
        picked,
        actions: ModelRc::default(),
    }
}

fn update_processes(c: &mut Ctl) {
    let Some(rows) = st(|s| s.procs.clone()) else {
        c.ui().global::<Sys>().set_empty("Reading the process list\u{2026}".into());
        return;
    };
    let u = units(c);
    let (q, sort, open, picked) = st(|s| (s.search.trim().to_lowercase(), s.sort.clone(), s.open.clone(), s.picked.clone()));
    let all = entries(&rows);
    let list: Vec<&Entry> = all
        .iter()
        .filter(|e| q.is_empty() || e.label.to_lowercase().contains(&q) || e.name.to_lowercase().contains(&q) || e.rows.iter().any(|r| r.pid.to_string() == q))
        .collect();
    let total_cpu: f32 = rows.iter().map(|r| r.cpu).sum();
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_pcount(format!("{} processes \u{b7} CPU {}", rows.len(), pct(Some(total_cpu.min(100.0)), 0)).into());
    let col = |key: &str, title: &str, num: bool, w: f32| Col {
        key: key.into(),
        title: title.into(),
        num,
        w,
        sort: if sort.0 == key { if sort.1 < 0 { "desc" } else { "asc" } } else { "" }.into(),
    };
    let pcols = vec![col("name", "Name", false, 4.0), col("status", "Status", false, 1.4), col("cpu", "CPU", true, 1.0), col("memory", "Memory", true, 1.1), col("disk", "Disk", true, 1.1), col("gpu", "GPU", true, 0.8)];
    if changed("pcols", format!("{pcols:?}")) {
        k.set_pcols(model(pcols));
    }
    let dir = sort.1 as f32;
    let cmp = |a: &&Entry, b: &&Entry| -> std::cmp::Ordering {
        let o = match sort.0.as_str() {
            "name" => a.label.to_lowercase().cmp(&b.label.to_lowercase()),
            "status" => status_of(a).cmp(status_of(b)),
            "memory" => a.memory.cmp(&b.memory),
            "disk" => a.disk.partial_cmp(&b.disk).unwrap_or(std::cmp::Ordering::Equal),
            "gpu" => a.gpu.partial_cmp(&b.gpu).unwrap_or(std::cmp::Ordering::Equal),
            _ => a.cpu.partial_cmp(&b.cpu).unwrap_or(std::cmp::Ordering::Equal),
        };
        let o = if dir < 0.0 { o.reverse() } else { o };
        o.then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    };
    let mut out: Vec<(Row, String)> = Vec::new();
    for (g, title) in [("app", "Apps"), ("background", "Background processes"), ("windows", "Windows processes")] {
        let mut items: Vec<&Entry> = list.iter().copied().filter(|e| e.group == g).collect();
        if items.is_empty() {
            continue;
        }
        items.sort_by(cmp);
        out.push((
            Row { key: format!("group:{g}").into(), kind: "group".into(), cells: model(vec![cell(title, "")]), count: format!("({})", items.len()).into(), ..Default::default() },
            format!("group|{g}|{}", items.len()),
        ));
        for e in items {
            let many = e.rows.len() > 1;
            let is_open = many && (open.contains(&e.key) || (!q.is_empty() && e.rows.len() < 6));
            let is_picked = picked.as_deref() == Some(&e.key);
            let row = entry_row(e, &u, is_open, is_picked);
            let fp = format!(
                "{}|{}|{:.1}|{}|{:.0}|{:.0}|{is_open}|{is_picked}|{}|{}|{}",
                e.key,
                e.label,
                e.cpu,
                e.memory / 100_000,
                e.disk / 1024.0,
                e.gpu,
                e.rows.len(),
                row.has_icon,
                status_of(e)
            );
            out.push((row, fp));
            if is_open {
                let mut kids = e.rows.clone();
                kids.sort_by(|a, b| b.cpu.partial_cmp(&a.cpu).unwrap().then(b.memory.cmp(&a.memory)));
                for r in kids {
                    let key = format!("pid:{}", r.pid);
                    let pk = picked.as_deref() == Some(&key);
                    let status = match r.status {
                        "running" => "",
                        "efficiency" => "Efficiency mode",
                        _ => "Suspended",
                    };
                    let fp = format!("{key}|{:.1}|{}|{:.0}|{:.0}|{pk}|{status}", r.cpu, r.memory / 100_000, r.disk / 1024.0, r.gpu);
                    out.push((
                        Row {
                            key: key.clone().into(),
                            kind: "child".into(),
                            cells: model(vec![
                                Cell { text: format!("{}  {}", r.name, r.pid).into(), ..Default::default() },
                                cell(status, ""),
                                num_cell(pct(Some(r.cpu), 1), 0.0),
                                num_cell(u.proc_mem(r.memory), 0.0),
                                num_cell(disk_rate(r.disk), 0.0),
                                num_cell(pct(Some(r.gpu), 0), 0.0),
                            ]),
                            chev: "-".into(),
                            picked: pk,
                            ..Default::default()
                        },
                        fp,
                    ));
                }
            }
        }
    }
    if out.is_empty() {
        k.set_empty(if q.is_empty() { "No processes." } else { "Nothing matches that search." }.into());
    }
    st(|s| {
        let m = s.procs_model.clone().unwrap();
        for (i, (row, fp)) in out.iter().enumerate() {
            if i < m.row_count() {
                if s.procs_fp.get(i) != Some(fp) {
                    m.set_row_data(i, row.clone());
                }
            } else {
                m.push(row.clone());
            }
        }
        while m.row_count() > out.len() {
            m.remove(m.row_count() - 1);
        }
        s.procs_fp = out.into_iter().map(|(_, f)| f).collect();
    });
    k.set_can_end(picked_proc(None).is_some());
}

/// The picked entry or process.
struct Picked {
    pids: Vec<u32>,
    main: ProcessRow,
    name: String,
    label: String,
    group: &'static str,
}

fn picked_proc(key: Option<&str>) -> Option<Picked> {
    st(|s| {
        let key = key.map(str::to_string).or_else(|| s.picked.clone())?;
        let rows = s.procs.as_ref()?;
        if let Some(pid) = key.strip_prefix("pid:") {
            let r = rows.iter().find(|r| r.pid.to_string() == pid)?;
            return Some(Picked {
                pids: vec![r.pid],
                main: r.clone(),
                name: r.name.clone(),
                label: if r.description.is_empty() { r.name.clone() } else { r.description.clone() },
                group: r.group,
            });
        }
        let e = entries(rows).into_iter().find(|e| e.key == key)?;
        let main = e.rows.iter().find(|r| r.group == "app").cloned().unwrap_or_else(|| e.rows.iter().min_by_key(|r| r.pid).cloned().unwrap());
        Some(Picked { pids: e.rows.iter().map(|r| r.pid).collect(), main, name: e.name, label: e.label, group: e.group })
    })
}

fn process_action(c: &mut Ctl, p: Picked, action: &str, value: Option<String>) {
    let host = c.core.monitor.clone();
    let action = action.to_string();
    if action == "search" {
        crate::platform::open_url(&format!("https://www.bing.com/search?q={}", url_encode(&p.name)));
        return;
    }
    std::thread::spawn(move || {
        let end = |pid: u32| {
            monitor::processes::end(pid).or_else(|_| {
                monitor::admin::ask(host.relay_key(), &format!("kill {pid}")).map(|_| ()).map_err(|e| match e.as_str() {
                    "helper" | "helper-old" | "Lumora's helper isn't set up" => "Windows didn't allow ending it".to_string(),
                    _ => e,
                })
            })
        };
        let r: Result<(), String> = match action.as_str() {
            "end" => p.pids.iter().map(|pid| end(*pid)).find(|r| r.is_err()).unwrap_or(Ok(())),
            "tree" => {
                let pairs = host.process_pairs();
                let mut first_err = None;
                for root in &p.pids {
                    // Children first, so nothing respawns from a parent.
                    for pid in monitor::processes::tree(&pairs, *root).into_iter().rev() {
                        if let Err(e) = end(pid) {
                            first_err.get_or_insert(e);
                        }
                    }
                }
                first_err.map_or(Ok(()), Err)
            }
            "priority" => monitor::processes::set_priority(p.main.pid, value.as_deref().unwrap_or("normal")),
            "efficiency" => monitor::processes::set_efficiency(p.main.pid, value.as_deref() == Some("on")),
            "location" => p.main.path.as_deref().ok_or_else(|| "unknown file".to_string()).and_then(monitor::processes::open_location),
            "properties" => p.main.path.as_deref().ok_or_else(|| "unknown file".to_string()).and_then(monitor::processes::properties),
            _ => Err("unknown action".into()),
        };
        post(move |c| match r {
            Ok(()) => match action.as_str() {
                "end" | "tree" => {
                    c.toast(format!("Ended {}", p.label));
                    st(|s| s.picked = None);
                }
                "priority" => {
                    let names = [("idle", "Low"), ("below", "Below normal"), ("normal", "Normal"), ("above", "Above normal"), ("high", "High")];
                    let v = value.unwrap_or_default();
                    let name = names.iter().find(|n| n.0 == v).map(|n| n.1).unwrap_or("Normal");
                    c.toast(format!("{}: {name} priority", p.label));
                }
                "efficiency" => c.toast(format!("Efficiency mode {} for {}", if value.as_deref() == Some("on") { "on" } else { "off" }, p.label)),
                _ => {}
            },
            Err(e) => c.toast(e),
        });
    });
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn menu_item(id: &str, value: &str, label: &str, enabled: bool, indent: bool) -> MenuItem {
    MenuItem { kind: "item".into(), id: id.into(), value: value.into(), label: label.into(), enabled, indent }
}
fn menu_other(kind: &str, label: &str) -> MenuItem {
    MenuItem { kind: kind.into(), label: label.into(), ..Default::default() }
}

fn open_menu(c: &mut Ctl, key: &str, x: f32, y: f32) {
    let Some(p) = picked_proc(Some(key)) else { return };
    let risky = p.group == "windows";
    let eff = p.main.status == "efficiency";
    let has_path = p.main.path.is_some();
    let mut items = vec![menu_other("label", &p.label)];
    if risky {
        items.push(menu_other("note", "A Windows process: ending it can make Windows unstable."));
    }
    items.push(menu_item("end", "", if risky { "End task anyway" } else { "End task" }, true, false));
    items.push(menu_item("tree", "", "End process tree", true, false));
    items.push(menu_other("sep", ""));
    items.push(menu_other("label", "Priority"));
    for (v, t) in [("idle", "Low"), ("below", "Below normal"), ("normal", "Normal"), ("above", "Above normal"), ("high", "High")] {
        items.push(menu_item("priority", v, t, true, true));
    }
    items.push(menu_item("efficiency", if eff { "off" } else { "on" }, if eff { "Turn off efficiency mode" } else { "Efficiency mode" }, true, false));
    items.push(menu_other("sep", ""));
    items.push(menu_item("location", "", "Open file location", has_path, false));
    items.push(menu_item("properties", "", "Properties", has_path, false));
    items.push(menu_item("search", "", "Search online", true, false));
    st(|s| s.menu = Some(("proc".into(), key.to_string())));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_menu(model(items));
    k.set_menu_x(x);
    k.set_menu_y(y);
    k.set_menu_open(true);
}

fn menu_picked(c: &mut Ctl, id: &str, value: &str) {
    let Some((kind, key)) = st(|s| s.menu.take()) else { return };
    if kind == "svc" {
        return service_start_type(c, &key, value);
    }
    if let Some(p) = picked_proc(Some(&key)) {
        process_action(c, p, id, (!value.is_empty()).then(|| value.to_string()));
    }
}

// ---- Startup apps ------------------------------------------------------------------------

fn update_startup(c: &mut Ctl) {
    let (list, err, set_err) = st(|s| (s.startup.clone(), s.error.get("startup").cloned(), s.error.get("startupSet").cloned()));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    let Some(list) = list else {
        if err.is_some() {
            helper_note(c, err.as_deref(), "read startup apps");
        } else {
            k.set_empty("Reading startup apps\u{2026}".into());
        }
        return;
    };
    helper_note(c, set_err.as_deref(), "switch apps that start for every user");
    let on = list.iter().filter(|i| i.enabled).count();
    k.set_startup_note(format!("{on} of {} start with Windows. Switching one off doesn\u{2019}t uninstall it; it just won\u{2019}t open on its own.", list.len()).into());
    if list.is_empty() {
        k.set_empty("Nothing starts with Windows.".into());
    }
    let items: Vec<StartItem> = list
        .iter()
        .map(|i| {
            let label = if i.description.is_empty() { i.name.clone() } else { i.description.clone() };
            let icon = icon_for(i.path.as_deref());
            let (letter, hue) = letter_hue(&i.name, &label);
            StartItem {
                id: i.id.clone().into(),
                title: label.into(),
                sub: i.path.clone().unwrap_or_else(|| i.command.clone()).into(),
                badge: i.location.clone().into(),
                on: i.enabled,
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
                letter: letter.into(),
                hue,
            }
        })
        .collect();
    let fp = items.iter().map(|i| format!("{}{}{}", i.id, i.on, i.has_icon)).collect::<Vec<_>>().join("|");
    if changed("startup", fp) {
        k.set_startup(model(items));
    }
}

fn startup_switch(c: &mut Ctl, id: &str, on: bool) {
    let host = c.core.monitor.clone();
    let id = id.to_string();
    std::thread::spawn(move || {
        let r = match monitor::startup::set_enabled(&id, on) {
            Err(e) if e == "admin" => monitor::admin::ask(host.relay_key(), &format!("startup {} {id}", on as u8)).map(|_| ()).map_err(helper_error),
            r => r,
        };
        post(move |c| {
            match r {
                Ok(()) => st(|s| {
                    s.error.remove("startupSet");
                    if let Some(item) = s.startup.as_mut().and_then(|l| l.iter_mut().find(|i| i.id == id)) {
                        item.enabled = on;
                    }
                }),
                Err(e) => {
                    if !e.contains("helper") {
                        c.toast(e.clone());
                    }
                    st(|s| s.error.insert("startupSet", e));
                }
            }
            st(|s| s.fp.remove("startup"));
            update(c);
        });
    });
}

// ---- Services ----------------------------------------------------------------------------

fn start_name(s: &str) -> &'static str {
    match s {
        "auto" => "Automatic",
        "delayed" => "Automatic (delayed)",
        "manual" => "Manual",
        "disabled" => "Disabled",
        "boot" => "Boot",
        "system" => "System",
        _ => "",
    }
}

fn update_services(c: &mut Ctl) {
    let (list, err, act_err, q, filter) = st(|s| (s.services.clone(), s.error.get("services").cloned(), s.error.get("svcAction").cloned(), s.svc_search.trim().to_lowercase(), s.svc_filter.clone()));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    helper_note(c, act_err.as_deref(), "start, stop and change services");
    if changed("scols", String::new()) {
        k.set_scols(model(cols(&[("name", "Service", false, 4.0), ("state", "Status", false, 1.0), ("start", "Starts", false, 1.6), ("act", "", true, 1.6)])));
    }
    let Some(list) = list else {
        k.set_empty(err.unwrap_or_else(|| "Reading services\u{2026}".into()).into());
        return;
    };
    let shown: Vec<_> = list
        .iter()
        .filter(|s| filter == "all" || (filter == "running") == (s.state == "running"))
        .filter(|s| q.is_empty() || s.display.to_lowercase().contains(&q) || s.name.to_lowercase().contains(&q))
        .collect();
    k.set_scount(format!("{} of {}", shown.len(), list.len()).into());
    if shown.is_empty() {
        k.set_empty("Nothing matches.".into());
    }
    let rows: Vec<Row> = shown
        .iter()
        .map(|s| {
            let running = s.state == "running";
            let busy = s.state == "starting" || s.state == "stopping";
            let fixed = s.start == "boot" || s.start == "system";
            let mut state = s.state.to_string();
            if let Some(f) = state.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            let sub = if s.description.is_empty() { s.name.clone() } else { format!("{} \u{b7} {}", s.name, s.description) };
            let actions: Vec<SegItem> = if busy {
                Vec::new()
            } else if running {
                if s.can_stop {
                    vec![SegItem { value: "stop".into(), label: "Stop".into(), icon: "".into() }, SegItem { value: "restart".into(), label: "Restart".into(), icon: "".into() }]
                } else {
                    Vec::new()
                }
            } else {
                vec![SegItem { value: "start".into(), label: "Start".into(), icon: if s.start == "disabled" { "disabled" } else { "" }.into() }]
            };
            Row {
                key: s.name.clone().into(),
                kind: "row".into(),
                cells: model(vec![
                    Cell { text: s.display.clone().into(), sub: sub.into(), bold: true, ..Default::default() },
                    Cell { text: state.into(), pill: s.state.into(), ..Default::default() },
                    Cell { text: start_name(s.start).into(), choice: !fixed, ..Default::default() },
                ]),
                chev: "-".into(),
                actions: model(actions),
                ..Default::default()
            }
        })
        .collect();
    let fp = shown.iter().map(|s| format!("{}{}{}", s.name, s.state, s.start)).collect::<Vec<_>>().join("|");
    if changed("services", fp) {
        k.set_services(model(rows));
    }
}

fn service_action(c: &mut Ctl, name: &str, action: &str) {
    let host = c.core.monitor.clone();
    let (name, action) = (name.to_string(), action.to_string());
    std::thread::spawn(move || {
        let r = monitor::admin::ask(host.relay_key(), &format!("svc {action} {name}")).map(|_| ()).map_err(helper_error);
        post(move |c| {
            match r {
                Ok(()) => {
                    st(|s| s.error.remove("svcAction"));
                    c.toast(format!(
                        "{} {name}",
                        match action.as_str() {
                            "stop" => "Stopped",
                            "start" => "Started",
                            _ => "Restarted",
                        }
                    ));
                }
                Err(e) => {
                    if !e.contains("helper") {
                        c.toast(e.clone());
                    }
                    st(|s| s.error.insert("svcAction", e));
                }
            }
            load(c, "services", true);
            update(c);
        });
    });
}

fn service_choice(c: &mut Ctl, name: &str, x: f32, y: f32) {
    let current = st(|s| s.services.as_ref().and_then(|l| l.iter().find(|x| x.name == name).map(|x| x.start)));
    let items: Vec<MenuItem> = ["auto", "delayed", "manual", "disabled"]
        .iter()
        .map(|v| menu_item("start", v, &format!("{}{}", if current == Some(*v) { "\u{2713} " } else { "" }, start_name(v)), true, false))
        .collect();
    st(|s| s.menu = Some(("svc".into(), name.to_string())));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_menu(model(items));
    k.set_menu_x(x);
    k.set_menu_y(y);
    k.set_menu_open(true);
}

fn service_start_type(c: &mut Ctl, name: &str, start: &str) {
    let host = c.core.monitor.clone();
    let (name, start) = (name.to_string(), start.to_string());
    std::thread::spawn(move || {
        let r = monitor::admin::ask(host.relay_key(), &format!("svcstart {name} {start}")).map(|_| ()).map_err(helper_error);
        post(move |c| {
            match r {
                Ok(()) => {
                    st(|s| s.error.remove("svcAction"));
                    c.toast("Startup type changed");
                }
                Err(e) => {
                    if !e.contains("helper") {
                        c.toast(e.clone());
                    }
                    st(|s| s.error.insert("svcAction", e));
                }
            }
            load(c, "services", true);
            update(c);
        });
    });
}

// ---- Drives & network ------------------------------------------------------------------------

fn update_storage(c: &mut Ctl) {
    let u = units(c);
    let (stg, s) = st(|s| (s.storage.as_ref().map(|x| (x.volumes.clone(), x.disks.clone(), x.health_error.clone())), s.sample.clone()));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    let mut tables = Vec::new();
    if let Some((volumes, disks, health_error)) = &stg {
        let vols: Vec<Vol> = volumes
            .iter()
            .map(|v| {
                let used = v.total.saturating_sub(v.free);
                let full = if v.total > 0 { used as f32 / v.total as f32 } else { 0.0 };
                let label = if !v.label.is_empty() { v.label.clone() } else if v.kind == "removable" { "USB drive".into() } else { "Local disk".into() };
                Vol {
                    title: format!("{label} ({})", v.letter).into(),
                    hint: format!("{}{}", v.filesystem, if v.kind == "network" { " \u{b7} network" } else { "" }).into(),
                    frac: full,
                    danger: full > 0.9,
                    free: format!("{} free of {}", size(v.free), size(v.total)).into(),
                }
            })
            .collect();
        if vols.is_empty() {
            k.set_empty("No drives found.".into());
        }
        if changed("volumes", format!("{vols:?}")) {
            k.set_volumes(model(vols));
        }
        helper_note(c, health_error.as_deref(), "read drive health and temperatures");
        let activity = |n: u32| s.as_ref().and_then(|s| s.disks.iter().find(|d| d.name.trim().split(' ').next().and_then(|x| x.parse::<u32>().ok()) == Some(n)).cloned());
        if !disks.is_empty() {
            let rows: Vec<Row> = disks
                .iter()
                .map(|d| {
                    let a = activity(d.number);
                    let letters: Vec<String> = volumes.iter().filter(|v| v.disk == Some(d.number)).map(|v| v.letter.clone()).collect();
                    let model_name = if d.model.is_empty() { format!("Disk {}", d.number) } else { d.model.clone() };
                    let sub = format!("{} \u{b7} {}{}", d.bus, size(d.size), if letters.is_empty() { String::new() } else { format!(" \u{b7} {}", letters.join(" ")) });
                    plain_row(
                        &d.number.to_string(),
                        vec![
                            Cell { text: model_name.into(), sub: sub.into(), bold: true, ..Default::default() },
                            Cell {
                                text: match d.health.as_str() {
                                    "good" => "Good",
                                    "warning" => "Warning",
                                    _ => "Unknown",
                                }
                                .into(),
                                pill: match d.health.as_str() {
                                    "good" => "running",
                                    "warning" => "danger",
                                    _ => "unknown",
                                }
                                .into(),
                                ..Default::default()
                            },
                            Cell { text: u.temp(d.temp, true).into(), tone: hot(d.temp, 55.0, 70.0).into(), ..Default::default() },
                            num_cell(d.life_left.map(|l| format!("{l}%")).unwrap_or_else(|| "\u{2013}".into()), 0.0),
                            num_cell(a.as_ref().map(|a| pct(Some(a.active), 0)).unwrap_or_else(|| "\u{2013}".into()), 0.0),
                            num_cell(a.as_ref().map(|a| disk_rate(a.read)).unwrap_or_else(|| "\u{2013}".into()), 0.0),
                            num_cell(a.as_ref().map(|a| disk_rate(a.write)).unwrap_or_else(|| "\u{2013}".into()), 0.0),
                            num_cell(d.power_on_hours.map(|h| format!("{} h", group_digits(h))).unwrap_or_else(|| "\u{2013}".into()), 0.0),
                            num_cell(d.written.map(size).unwrap_or_else(|| "\u{2013}".into()), 0.0),
                        ],
                    )
                })
                .collect();
            tables.push(TableCard {
                title: "Disk health".into(),
                note: "".into(),
                cols: model(cols(&[
                    ("drive", "Drive", false, 3.0),
                    ("health", "Health", false, 1.0),
                    ("temp", "Temperature", true, 1.1),
                    ("life", "Life left", true, 0.9),
                    ("active", "Active", true, 0.8),
                    ("read", "Read", true, 1.0),
                    ("write", "Write", true, 1.0),
                    ("on", "Powered on", true, 1.1),
                    ("written", "Written", true, 0.9),
                ])),
                rows: model(rows),
            });
        } else if let Some(s) = &s {
            if !s.disks.is_empty() {
                tables.push(TableCard {
                    title: "Disk health".into(),
                    note: "".into(),
                    cols: model(cols(&[("disk", "Disk", false, 2.0), ("active", "Active", true, 1.0), ("read", "Read", true, 1.0), ("write", "Write", true, 1.0)])),
                    rows: model(
                        s.disks
                            .iter()
                            .map(|d| plain_row(&d.name, vec![cell(&format!("Disk {}", d.name), ""), num_cell(pct(Some(d.active), 0), 0.0), num_cell(disk_rate(d.read), 0.0), num_cell(disk_rate(d.write), 0.0)]))
                            .collect(),
                    ),
                });
            }
        }
    } else {
        k.set_empty("Reading your drives\u{2026}".into());
    }
    if let Some(s) = &s {
        let down: f64 = s.net.iter().map(|n| n.down).sum();
        let up: f64 = s.net.iter().map(|n| n.up).sum();
        k.set_net_legend(model(vec![
            LegendItem { key: "down".into(), name: "Download".into(), color: rgb(THIRD), value: u.rate(down).into(), off: false },
            LegendItem { key: "up".into(), name: "Upload".into(), color: rgb(GPU), value: u.rate(up).into(), off: false },
        ]));
        let live = st(|s| s.live.clone());
        let u2 = u.clone();
        let fmt = move |v: f32| u2.rate(v as f64);
        let u3 = u.clone();
        let axis = move |v: f32| if v > 0.0 { u3.rate(v as f64) } else { "0".into() };
        let data = draw_chart(ChartOpts {
            key: "net",
            series: vec![("down", "Download".into(), rgb(THIRD)), ("up", "Upload".into(), rgb(GPU))],
            points: live.iter().map(|(at, v)| (*at, vec![v[3], v[4]])).collect(),
            span: 60_000,
            now: s.at,
            min: None,
            max: None,
            zero: true,
            min_range: 131072.0,
            fmt: &fmt,
            axis: &axis,
            tip: &fmt,
            gap: 6000,
            ticks: vec![(60_000, "1 min ago".into()), (0, "now".into())],
            area: false,
        });
        k.set_netchart(data);
        let link = |l: u64| {
            if l == 0 {
                "\u{2013}".to_string()
            } else if l >= 1_000_000_000 {
                format!("{} Gbps", l as f64 / 1e9)
            } else {
                format!("{} Mbps", (l as f64 / 1e6).round())
            }
        };
        tables.push(TableCard {
            title: "Network adapters".into(),
            note: if s.net.is_empty() { "No network adapters are connected." } else { "" }.into(),
            cols: model(cols(&[("name", "Adapter", false, 3.0), ("down", "Download", true, 1.0), ("up", "Upload", true, 1.0), ("link", "Link", true, 1.0)])),
            rows: model(s.net.iter().map(|n| plain_row(&n.name, vec![cell(&n.name, ""), num_cell(u.rate(n.down), 0.0), num_cell(u.rate(n.up), 0.0), num_cell(link(n.link), 0.0)])).collect()),
        });
    }
    k.set_tables(model(tables));
}

// ---- Sensors ------------------------------------------------------------------------------

fn sensor_value(u: &Units, x: &Sensor, v: f32) -> String {
    match x.unit {
        "\u{b0}C" => u.temp(Some(v), true),
        "MHz" => mhz(Some(v.round() as u32)),
        "rpm" => format!("{} rpm", group_digits(v.round().max(0.0) as u64)),
        "MB/s" if x.group == "Network" => u.rate(v as f64 * 1048576.0),
        "MB/s" => format!("{v:.1} MB/s"),
        "GB" => u.mem(Some((v as f64 * 1073741824.0) as u64), 1),
        "MB" => u.mem(Some((v as f64 * 1048576.0) as u64), 1),
        "W" => format!("{v:.1} W"),
        "%" => format!("{v:.0}%"),
        unit => format!("{v:.1} {unit}"),
    }
}

fn update_sensors(c: &mut Ctl) {
    let u = units(c);
    let sensors = st(|s| s.sensors.clone());
    let ui = c.ui();
    let k = ui.global::<Sys>();
    if sensors.is_empty() {
        k.set_empty("Reading sensors\u{2026}".into());
        k.set_tables(model(Vec::new()));
        return;
    }
    let mut groups: Vec<(String, Vec<Row>)> = Vec::new();
    for x in &sensors {
        let key = format!("{}\u{1f}{}", x.group, x.name);
        let (mn, mx) = st(|s| {
            let mm = s.minmax.entry(key).or_insert((x.min, x.max));
            mm.0 = mm.0.min(x.value);
            mm.1 = mm.1.max(x.value);
            *mm
        });
        let row = plain_row(
            &x.name,
            vec![
                cell(&x.name, ""),
                Cell { text: sensor_value(&u, x, x.value).into(), bold: true, ..Default::default() },
                num_cell(sensor_value(&u, x, mn), 0.0),
                num_cell(sensor_value(&u, x, mx), 0.0),
            ],
        );
        match groups.iter_mut().find(|g| g.0 == x.group) {
            Some(g) => g.1.push(row),
            None => groups.push((x.group.clone(), vec![row])),
        }
    }
    let cols_m = model(cols(&[("name", "Sensor", false, 3.0), ("now", "Now", true, 1.0), ("min", "Min", true, 1.0), ("max", "Max", true, 1.0)]));
    let tables: Vec<TableCard> = groups.into_iter().map(|(g, rows)| TableCard { title: g.into(), note: "".into(), cols: cols_m.clone(), rows: model(rows) }).collect();
    k.set_tables(model(tables));
}

// ---- History --------------------------------------------------------------------------------

fn load_history(c: &mut Ctl) {
    let minutes = st(|s| s.minutes);
    let pts = c.core.monitor.history.lock().unwrap().range(now_ms().saturating_sub(minutes * 60_000), 720);
    st(|s| s.history = pts);
    if st(|s| s.page.as_deref() == Some("history")) {
        draw_history(c);
    }
}

fn draw_history(c: &mut Ctl) {
    let u = units(c);
    let (pts, minutes, hidden) = st(|s| (s.history.clone(), s.minutes, s.hidden.clone()));
    let span = minutes * 60_000;
    let ticks: Vec<(u64, String)> = match minutes {
        10 => vec![(600_000, "10 min ago".into()), (300_000, "5 min".into()), (0, "now".into())],
        60 => vec![(3_600_000, "1 hour ago".into()), (1_800_000, "30 min".into()), (0, "now".into())],
        360 => vec![(21_600_000, "6 hours ago".into()), (10_800_000, "3 hours".into()), (0, "now".into())],
        _ => vec![(86_400_000, "24 hours ago".into()), (43_200_000, "12 hours".into()), (0, "now".into())],
    };
    let ut = u.clone();
    let temp_fmt = move |v: f32| ut.temp(Some(v), false);
    let ut2 = u.clone();
    let temp_tip = move |v: f32| ut2.temp(Some(v), true);
    let pct_fmt = |v: f32| format!("{}%", v.round() as i32);
    let w_fmt = |v: f32| format!("{} W", v.round() as i32);
    let ur = u.clone();
    let rate_fmt = move |v: f32| ur.rate(v as f64);
    let ur2 = u.clone();
    let rate_axis = move |v: f32| if v > 0.0 { ur2.rate(v as f64) } else { "0".into() };
    type F<'a> = &'a dyn Fn(f32) -> String;
    let defs: Vec<(&str, &str, Vec<(&str, &str, &str, u32)>, F, F, F, Option<f32>, Option<f32>, bool, f32)> = vec![
        ("temps", "Temperatures", vec![("liquid", "liquid", "Liquid", THIRD), ("cpu", "cpu", "CPU", CPU), ("gpu", "gpu", "GPU", GPU)], &temp_fmt, &temp_fmt, &temp_tip, None, None, false, 10.0),
        ("usage", "Usage", vec![("cpu", "cpu_usage", "CPU", CPU), ("gpu", "gpu_usage", "GPU", GPU), ("ram", "ram", "Memory", THIRD)], &pct_fmt, &pct_fmt, &pct_fmt, Some(0.0), Some(100.0), false, 10.0),
        ("power", "Power", vec![("cpu", "cpu_power", "CPU", CPU), ("gpu", "gpu_power", "GPU", GPU)], &w_fmt, &w_fmt, &w_fmt, None, None, true, 10.0),
        ("network", "Network", vec![("down", "net_down", "Download", THIRD), ("up", "net_up", "Upload", GPU)], &rate_fmt, &rate_axis, &rate_fmt, None, None, true, 131072.0),
    ];
    let now = now_ms();
    let mut cards = Vec::new();
    for (name, title, series, fmt, axis, tip, min, max, zero, min_range) in defs {
        let present: Vec<_> = series.iter().filter(|(_, f, _, _)| pts.iter().any(|p| p.get(f).is_some())).collect();
        let latest = |f: &str| pts.iter().rev().find_map(|p| p.get(f));
        let legend: Vec<LegendItem> = present
            .iter()
            .map(|(key, f, label, color)| LegendItem {
                key: (*key).into(),
                name: (*label).into(),
                color: rgb(*color),
                value: latest(f).map(|v| tip(v)).unwrap_or_else(|| "\u{2013}".into()).into(),
                off: hidden.contains(&format!("{name}:{key}")),
            })
            .collect();
        let shown: Vec<_> = present.iter().filter(|(key, _, _, _)| !hidden.contains(&format!("{name}:{key}"))).collect();
        let data = if pts.is_empty() || shown.is_empty() {
            ChartData {
                tip_x: -1.0,
                empty: if pts.is_empty() { "Collecting readings\u{2026} The charts fill in as Lumora runs." } else { "Nothing recorded for this yet." }.into(),
                ..Default::default()
            }
        } else {
            draw_chart(ChartOpts {
                key: name,
                series: shown.iter().map(|(key, _, label, color)| (*key, label.to_string(), rgb(*color))).collect(),
                points: pts.iter().map(|p| (p.at, shown.iter().map(|(_, f, _, _)| p.get(f)).collect())).collect(),
                span,
                now,
                min,
                max,
                zero,
                min_range,
                fmt,
                axis,
                tip,
                gap: 16_000.max(span / 120),
                ticks: ticks.clone(),
                area: false,
            })
        };
        cards.push(ChartCard { key: name.into(), title: title.into(), note: "".into(), legend: model(legend), data });
    }
    let ui = c.ui();
    let k = ui.global::<Sys>();
    k.set_range(minutes.to_string().into());
    k.set_charts(model(cards));
}

fn export_history(c: &mut Ctl) {
    let minutes = st(|s| s.minutes);
    let host = c.core.monitor.clone();
    std::thread::spawn(move || {
        let r = (|| {
            let dir = dirs::download_dir().ok_or("Couldn't find your Downloads folder")?;
            let since = now_ms().saturating_sub(minutes * 60_000);
            let csv = host.history.lock().unwrap().export(since);
            let name = format!("Lumora history {} {}.csv", monitor::history::day_name(now_ms()), monitor::history::time_name(now_ms()).replace(':', "-"));
            let path = dir.join(name);
            std::fs::write(&path, csv).map_err(|e| format!("Couldn't save it: {e}"))?;
            let p = path.display().to_string();
            let _ = monitor::processes::open_location(&p);
            Ok::<String, String>(p)
        })();
        post(move |c| match r {
            Ok(p) => c.toast(format!("Saved to {} in Downloads", p.rsplit(['\\', '/']).next().unwrap_or(&p))),
            Err(e) => c.toast(e),
        });
    });
}

// ---- Specs ------------------------------------------------------------------------------------

fn update_specs(c: &mut Ctl) {
    let (sp, err) = st(|s| (s.specs.as_ref().map(|x| x.specs.clone()), s.error.get("specs").cloned()));
    let ui = c.ui();
    let k = ui.global::<Sys>();
    if let Some(e) = err {
        k.set_helper_text(e.into());
        k.set_helper_error(true);
        return;
    }
    let Some(sp) = sp else {
        k.set_empty("Reading your PC\u{2019}s specs\u{2026}".into());
        return;
    };
    let mut rows = Vec::new();
    let mut row = |key: &str, v: String| {
        if !v.is_empty() {
            rows.push(kv(key, v, ""));
        }
    };
    row("Windows", sp.os.clone());
    row("Processor", format!("{} ({} cores, {} threads)", sp.cpu, sp.cores, sp.threads));
    row("Motherboard", sp.board.clone());
    row("BIOS", sp.bios.clone());
    row(
        "Memory",
        match sp.ram.first() {
            Some(r) => format!("{} ({} \u{d7} {} {} at {} MT/s)", gib(sp.ram_total), sp.ram.len(), gib(r.size), r.kind, if r.configured > 0 { r.configured } else { r.speed }),
            None => gib(sp.ram_total),
        },
    );
    row(
        "Graphics",
        sp.gpu.as_ref().map(|g| format!("{g}{}", sp.gpu_vram.map(|v| format!(" ({} GB)", (v as f64 / 1073741824.0).round())).unwrap_or_default())).unwrap_or_default(),
    );
    row("Graphics driver", sp.gpu_driver.clone().unwrap_or_default());
    for (i, d) in sp.drives.iter().enumerate() {
        rows.push(kv(if i == 0 { "Drives" } else { "" }, d.clone(), ""));
    }
    k.set_specs(model(rows));
    let tables = if sp.ram.is_empty() { Vec::new() } else { vec![sticks_table(&sp.ram, false)] };
    if changed("tables", format!("specs{}", tables.len())) {
        k.set_tables(model(tables));
    }
}

// ---- Actions ------------------------------------------------------------------------------------

fn action_clicked(c: &mut Ctl) {
    let page = st(|s| s.page.clone()).unwrap_or_default();
    match page.as_str() {
        "specs" => {
            let text = st(|s| s.specs.as_ref().map(|x| x.text.clone()));
            match text {
                Some(t) => {
                    crate::platform::copy_text(&t);
                    c.toast("Specs copied");
                }
                None => c.toast("Still reading your specs\u{2026}"),
            }
        }
        "history" => export_history(c),
        "sensors" => {
            st(|s| {
                s.minmax.clear();
                for x in &s.sensors.clone() {
                    s.minmax.insert(format!("{}\u{1f}{}", x.group, x.name), (x.value, x.value));
                }
            });
            update_sensors(c);
        }
        "services" | "startup" | "storage" => {
            load(c, &page, true);
            c.toast("Refreshed");
        }
        _ => {}
    }
}

fn free_memory(c: &mut Ctl) {
    let u = units(c);
    st(|s| {
        s.freeing = true;
        s.freed = "Freeing\u{2026}".into();
    });
    update(c);
    let host = c.core.monitor.clone();
    std::thread::spawn(move || {
        let r = (|| {
            let mut s = monitor::Sampler::new();
            let before = s.sample(false).memory.available;
            monitor::admin::ask(host.relay_key(), "purge").map_err(helper_error)?;
            std::thread::sleep(Duration::from_millis(400));
            let after = s.sample(false).memory.available;
            Ok::<(u64, u64), String>((before, after))
        })();
        post(move |c| {
            let freed = match r {
                Ok((before, after)) => {
                    let gained = after.saturating_sub(before);
                    if gained > 52_428_800 { format!("Freed {}", u.mem(Some(gained), 1)) } else { "Done. Not much was cached.".into() }
                }
                Err(e) if e == "needs-helper" || e == "helper-old" => "This needs Lumora\u{2019}s helper (set it up on the CPU page or a cooler page).".into(),
                Err(e) => e,
            };
            st(|s| {
                s.freeing = false;
                s.freed = freed;
            });
            if c.page() == "system" {
                update(c);
            }
        });
    });
}

fn plan_picked(_c: &mut Ctl, id: &str) {
    let id = id.to_string();
    std::thread::spawn(move || {
        let r = monitor::power::set_plan(&id).map(|_| monitor::power::plans());
        post(move |c| match r {
            Ok(p) => {
                st(|s| s.plans = Some(p));
                crate::platform::sync_plans();
                update(c);
            }
            Err(e) => c.toast(e),
        });
    });
}

/// The helper was set up (from here or elsewhere): try again.
pub fn helper_ready(c: &mut Ctl) {
    st(|s| {
        s.error.clear();
        s.storage = None;
    });
    if let Some(p) = st(|s| s.page.clone()) {
        load(c, &p, true);
        update(c);
    }
}

pub fn units_changed(c: &mut Ctl) {
    st(|s| {
        s.fp.clear();
        s.procs_fp.clear();
    });
    if c.page() == "system" {
        update(c);
    }
    overlay::units_changed(c);
}

// ---- The overlay (in overlay.rs) ------------------------------------------------------------

pub fn toggle_overlay(c: &mut Ctl, show: Option<bool>) {
    overlay::toggle(c, show);
}
pub fn overlay_shown() -> bool {
    overlay::shown()
}
pub fn overlay_close_all() {
    overlay::close_all();
}
pub fn lock_overlay(c: &mut Ctl, on: bool) {
    overlay::lock(c, on);
}

// ---- Wiring --------------------------------------------------------------------------------

pub fn install(ui: &AppWindow) {
    let k = ui.global::<Sys>();
    let procs = Rc::new(VecModel::<Row>::default());
    k.set_procs(ModelRc::from(procs.clone()));
    st(|s| s.procs_model = Some(procs));

    k.on_action_clicked(|| with(action_clicked));
    k.on_helper_clicked(|| {
        with(|c| {
            c.toast("Waiting for Windows permission\u{2026}");
            let host = c.core.host.clone();
            std::thread::spawn(move || {
                let r = host.install_cpu_sensor();
                post(move |c| {
                    match r {
                        Ok(()) => c.toast("Lumora\u{2019}s helper is ready"),
                        Err(e) => c.toast(e),
                    }
                    helper_ready(c);
                });
            });
        })
    });
    k.on_open(|p| with(|c| c.select(&format!("sys:{p}"), false)));
    k.on_plan_picked(|id| with(|c| plan_picked(c, &id)));
    k.on_free_memory(|| with(free_memory));
    k.on_search_edited(|t| {
        with(|c| {
            st(|s| s.search = t.to_string());
            update_processes(c);
        })
    });
    k.on_sort(|key| {
        with(|c| {
            st(|s| {
                let key = key.to_string();
                s.sort = if s.sort.0 == key { (key, -s.sort.1) } else { (key.clone(), if key == "name" || key == "status" { 1 } else { -1 }) };
            });
            update_processes(c);
        })
    });
    k.on_row_clicked(|key| {
        with(|c| {
            if key.starts_with("group:") {
                return;
            }
            st(|s| s.picked = Some(key.to_string()));
            update_processes(c);
        })
    });
    k.on_row_double_clicked(|key| {
        with(|c| {
            if key.starts_with("pid:") || key.starts_with("group:") {
                return;
            }
            st(|s| {
                let key = key.to_string();
                if !s.open.remove(&key) {
                    s.open.insert(key);
                }
            });
            update_processes(c);
        })
    });
    k.on_chev_clicked(|key| {
        with(|c| {
            st(|s| {
                let key = key.to_string();
                if !s.open.remove(&key) {
                    s.open.insert(key);
                }
            });
            update_processes(c);
        })
    });
    k.on_row_menu(|key, x, y| {
        with(|c| {
            if key.starts_with("group:") {
                return;
            }
            st(|s| s.picked = Some(key.to_string()));
            update_processes(c);
            open_menu(c, &key, x, y);
        })
    });
    k.on_end_task(|| {
        with(|c| {
            if let Some(p) = picked_proc(None) {
                process_action(c, p, "end", None);
            }
        })
    });
    k.on_menu_picked(|id, v| with(|c| menu_picked(c, &id, &v)));
    k.on_startup_switch(|id, on| with(|c| startup_switch(c, &id, on)));
    k.on_svc_search_edited(|t| {
        with(|c| {
            st(|s| s.svc_search = t.to_string());
            update(c);
        })
    });
    k.on_svc_filter_picked(|v| {
        with(|c| {
            st(|s| s.svc_filter = v.to_string());
            c.ui().global::<Sys>().set_svc_filter(v);
            update(c);
        })
    });
    k.on_svc_action(|name, a| with(|c| service_action(c, &name, &a)));
    k.on_svc_choice(|name, x, y| with(|c| service_choice(c, &name, x, y)));
    k.on_range_picked(|v| {
        with(|c| {
            st(|s| s.minutes = v.parse().unwrap_or(60));
            load_history(c);
        })
    });
    k.on_legend_toggle(|chart, key| {
        with(|c| {
            st(|s| {
                let k = format!("{chart}:{key}");
                if !s.hidden.remove(&k) {
                    s.hidden.insert(k);
                }
            });
            draw_history(c);
        })
    });
    k.on_chart_hover(|key, f| {
        with(|c| {
            st(|s| s.hover.insert(key.to_string(), f));
            if key == "net" || key == "detail" {
                update(c);
            } else {
                draw_history(c);
            }
        })
    });
    k.on_plot_size(|key, w, h| {
        let key = key.to_string();
        let redraw = ST.with(|s| {
            let Ok(mut s) = s.try_borrow_mut() else { return false };
            let old = s.sizes.insert(key.clone(), (w, h));
            old.map(|o| (o.0 - w).abs() > 0.5 || (o.1 - h).abs() > 0.5).unwrap_or(true)
        });
        if redraw {
            post(move |c| {
                if c.page() == "system" {
                    if key == "spark" {
                        st(|s| s.fp.clear());
                    }
                    update(c);
                }
            });
        }
    });
    let _ = Arc::<()>::default;
}
