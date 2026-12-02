//! Finds coolers, takes them over when asked, keeps their settings applied
//! and reports live readings.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::curve::{self, SpeedSetting};
use super::family::{ChannelKind, ChannelSpec, Driver, Model};
use super::{
    owner_app, Backend, CoolerConfig, CoolerStatus, FoundCooler, LightMode, LightSettings,
    ScreenMode, ScreenSettings,
};
use crate::temps;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoolerState {
    /// Left to its own app.
    Idle,
    /// Lumora needs a one-time setup before it can reach this cooler.
    NeedsSetup,
    Connecting,
    Active,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChannelView {
    pub id: String,
    pub name: String,
    pub min_duty: u8,
    pub kind: ChannelKind,
    pub setting: SpeedSetting,
    /// Duty for each degree of `range`, as the curve is drawn.
    pub table: Vec<u8>,
    /// `(first °C, full speed °C)` of the curve.
    pub range: (u8, u8),
    /// The temperatures this channel follows (one or more of "liquid",
    /// "gpu", "cpu"); with several, whichever curve asks for more wins.
    pub follow: Vec<String>,
    /// One curve per temperature this channel can follow, followed or not.
    pub curves: Vec<CurveView>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CurveView {
    pub source: String,
    pub setting: SpeedSetting,
    /// Duty for each degree of `range`.
    pub table: Vec<u8>,
    pub range: (u8, u8),
    /// Lumora has no reading for this temperature right now.
    pub missing: bool,
    /// What this curve asks for at the current reading.
    pub duty: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScreenView {
    pub width: u16,
    pub height: u16,
    pub settings: ScreenSettings,
}

/// Everything the UI shows about one cooler.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CoolerView {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub owner_app: Option<String>,
    /// The owner app is running right now (it will fight Lumora).
    pub owner_running: bool,
    pub takeover: bool,
    /// "aio" for a liquid cooler, "gpu" for a graphics card's own fans.
    pub kind: &'static str,
    /// Lumora leaves pump and fan speeds alone on this cooler.
    pub leave_speeds: bool,
    pub state: CoolerState,
    pub message: String,
    /// Something that didn't work but doesn't stop the cooler (a picture
    /// that wouldn't go on the screen).
    pub notice: String,
    pub firmware: Option<String>,
    pub status: Option<CoolerStatus>,
    pub channels: Vec<ChannelView>,
    pub screen: Option<ScreenView>,
    /// Lighting the cooler runs itself, if it has any.
    pub light: Option<LightSettings>,
    /// Lumora can't reach this cooler until a one-time setup.
    pub needs_setup: bool,
    /// Set up, but Windows needs one restart before Lumora can reach it.
    pub needs_restart: bool,
}

/// What was last written to a cooler, so unchanged settings aren't resent.
#[derive(Clone, PartialEq, Default)]
struct Applied {
    speeds: BTreeMap<String, SpeedSetting>,
    screen: Option<ScreenSettings>,
    light: Option<LightSettings>,
}

struct Runtime {
    found: FoundCooler,
    model: Model,
    driver: Option<Box<dyn Driver>>,
    firmware: Option<String>,
    state: CoolerState,
    message: String,
    notice: String,
    status: Option<CoolerStatus>,
    applied: Applied,
    retry_at: Instant,
    last_write: Instant,
    /// The numbers on the screen Lumora draws, and when they were drawn.
    screen_value: Vec<Option<i32>>,
    screen_drawn: Instant,
    /// Channels Lumora is driving live from a GPU/CPU reading.
    software: BTreeSet<String>,
    /// Status reads that failed in a row (a few are shrugged off).
    status_fails: u32,
    /// The last liquid reading and when, to ride over a missed one.
    last_liquid: Option<(f32, Instant)>,
    /// Setup (or the restart after it) just finished: try connecting now.
    reachable_now: bool,
    /// How long this cooler's last and slowest pass took, and what it was
    /// doing in the slowest one (for the troubleshooting report).
    pass_ms: u64,
    slowest: (u64, &'static str),
}

/// Lists running vendor apps (process names), injected so tests don't depend
/// on the OS.
pub type OwnerCheck = Box<dyn Fn() -> HashSet<String> + Send>;
pub type Listener = Arc<dyn Fn(Vec<CoolerView>) + Send + Sync>;

struct Inner {
    configs: BTreeMap<String, CoolerConfig>,
    coolers: Vec<Runtime>,
    running_apps: HashSet<String>,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: Condvar,
    stop: AtomicBool,
    listener: Listener,
    /// How long the last and the slowest pass over the coolers took (ms),
    /// for the troubleshooting report.
    pass_ms: std::sync::atomic::AtomicU64,
    slowest_ms: std::sync::atomic::AtomicU64,
    /// The same for looking for coolers (every few seconds).
    discover_ms: std::sync::atomic::AtomicU64,
    discover_slowest_ms: std::sync::atomic::AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct CoolingManager {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

const POLL: Duration = Duration::from_secs(1);
/// Failed status reads in a row before the connection counts as lost.
const STATUS_FAILS_ALLOWED: u32 = 4;
/// How long a missed liquid reading is covered by the last good one.
const LIQUID_HOLD: Duration = Duration::from_secs(10);
/// How long other fans keep following the last liquid reading of a cooler
/// that's stopped answering (or is reconnecting) before they fall back.
const LIQUID_SHARED_HOLD: Duration = Duration::from_secs(30);
const DISCOVER_EVERY: Duration = Duration::from_secs(5);
const OWNER_CHECK_EVERY: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// Curves are written whole; spacing writes out keeps the firmware happy.
const MIN_WRITE_GAP: Duration = Duration::from_millis(800);
/// Lumora's own temperature screen is redrawn at most this often.
const LIVE_SCREEN_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(5)
};
/// The shown number only changes when the reading moves this far from it,
/// so a reading sitting on x.5 doesn't flip back and forth.
const LIVE_HYSTERESIS: f32 = 0.7;
/// Liquid this warm runs live-driven channels flat out, whatever they follow.
const LIQUID_FAILSAFE: f32 = 55.0;
/// A live duty only changes once it moves this far (up, down), so fans don't
/// hunt with every flicker of the reading.
const DUTY_STEP_UP: u8 = 2;
const DUTY_STEP_DOWN: u8 = 3;
/// Live speeds only come down once the reading has dropped this far below
/// the one that set them (the usual fan hysteresis).
const DOWN_BAND: f32 = 1.0;

/// How each owner app's processes start (`NZXT CAM.exe`, `iCUE.exe`, and
/// helpers that share the name).
fn owner_processes(app: &str) -> &'static [&'static str] {
    match app {
        "NZXT CAM" => &["nzxt cam"],
        "Corsair iCUE" => &["icue"],
        _ => &[],
    }
}

fn owner_is_running(app: &str, running: &HashSet<String>) -> bool {
    owner_processes(app)
        .iter()
        .any(|stem| running.iter().any(|p| p.starts_with(stem)))
}

/// Windows refuses writes when another app opened the cooler without sharing
/// it, which shows up as "Access is denied".
fn is_locked(e: &std::io::Error) -> bool {
    let text = e.to_string();
    e.kind() == std::io::ErrorKind::PermissionDenied
        || text.contains("os error 5")
        || text.contains("Access is denied")
}

fn open_error_message(e: &std::io::Error, owner: Option<&str>) -> String {
    let app = owner.unwrap_or("another app");
    if is_locked(e) {
        format!("Another app has the cooler locked, usually {app}, even when it's only in the system tray. Quit it fully (right-click its tray icon, then Exit, or end it in Task Manager). Lumora reconnects by itself.")
    } else if e.kind() == std::io::ErrorKind::TimedOut {
        format!("The cooler isn't answering. {app} may be using it.")
    } else {
        format!("Couldn't open the cooler: {e}")
    }
}

impl CoolingManager {
    pub fn new(
        backend: Box<dyn Backend>,
        configs: BTreeMap<String, CoolerConfig>,
        owner_check: OwnerCheck,
        listener: Listener,
    ) -> CoolingManager {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                configs,
                coolers: Vec::new(),
                running_apps: HashSet::new(),
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            listener,
            pass_ms: Default::default(),
            slowest_ms: Default::default(),
            discover_ms: Default::default(),
            discover_slowest_ms: Default::default(),
        });
        let s = shared.clone();
        let thread = thread::Builder::new()
            .name("lumora-cooling".into())
            .spawn(move || run(s, backend, owner_check))
            .expect("spawn cooling thread");
        CoolingManager {
            shared,
            thread: Mutex::new(Some(thread)),
        }
    }

    pub fn views(&self) -> Vec<CoolerView> {
        views(&self.shared.lock())
    }

    /// (last, slowest) time one pass over the coolers took, in ms.
    pub fn pass_times(&self) -> (u64, u64) {
        (
            self.shared.pass_ms.load(Ordering::Relaxed),
            self.shared.slowest_ms.load(Ordering::Relaxed),
        )
    }

    /// Each cooler's pass times, one line each, for the troubleshooting
    /// report: a slow cooler shows up by name (and no longer holds up the
    /// others: each cooler is looked after on its own thread).
    pub fn pass_report(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "Looking for coolers: last {} ms, slowest {} ms",
            self.shared.discover_ms.load(Ordering::Relaxed),
            self.shared.discover_slowest_ms.load(Ordering::Relaxed)
        )];
        lines.extend(self.shared.lock().coolers.iter().map(|r| {
            format!(
                "{}: last {} ms, slowest {} ms{}",
                r.model.name(),
                r.pass_ms,
                r.slowest.0,
                if r.slowest.1.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", r.slowest.1)
                }
            )
        }));
        lines
    }

    pub fn configs(&self) -> BTreeMap<String, CoolerConfig> {
        self.shared.lock().configs.clone()
    }

    /// Changes one cooler's settings; they're applied within a second.
    pub fn set_config(&self, id: &str, config: CoolerConfig) {
        self.shared.lock().configs.insert(id.to_string(), config);
        self.shared.wake.notify_all();
    }

    /// Stops the cooling thread. Screens showing Lumora's own temperature go
    /// back to the cooler's built-in one, so no stale number is left behind.
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Drop for CoolingManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What the cooler should have. Channels following a GPU/CPU reading get a
/// fixed duty for that reading right now (they're returned in the set);
/// without the reading they fall back to their liquid curve.
fn desired(
    model: &Model,
    cfg: &CoolerConfig,
    liquid: Option<f32>,
    software: &BTreeSet<String>,
) -> (Applied, BTreeMap<String, u8>) {
    // Live channels, each with the duty its readings would ask for if they
    // were DOWN_BAND warmer (the lowest it may drop to right now).
    let mut live = BTreeMap::new();
    let speed = |ch: &str, src: &str| cfg.speed_or(ch, src, model.default_setting());
    let speeds = model
        .channels()
        .into_iter()
        .filter_map(|ch| {
            let id = ch.id.to_string();
            if cfg.leave_speeds {
                // A channel Lumora was driving live goes back to its liquid
                // curve once, so it isn't left stuck at one speed.
                return software
                    .contains(ch.id)
                    .then(|| (id, speed(ch.id, "liquid")));
            }
            // Temperatures whose curve is "leave it to the BIOS" don't count;
            // with none left, the header goes back to its own control.
            let srcs: Vec<&str> = sources_of(model, &ch, cfg)
                .into_iter()
                .filter(|s| speed(ch.id, s) != SpeedSetting::Auto)
                .collect();
            if srcs.is_empty() {
                return Some((id, SpeedSetting::Auto));
            }
            // A pump with modes only: a preset goes straight to the cooler;
            // "by temperature" picks the mode live.
            if ch.kind == ChannelKind::Modes {
                let stepped: Vec<&str> = srcs
                    .iter()
                    .copied()
                    .filter(|s| matches!(speed(ch.id, s), SpeedSetting::Steps { .. }))
                    .collect();
                if stepped.is_empty() {
                    return Some((id, speed(ch.id, srcs[0])));
                }
                let at = |offset: f32| {
                    stepped
                        .iter()
                        .filter_map(|s| {
                            let t = if curve::is_liquid(s) {
                                liquid
                            } else {
                                temps::get(s)
                            }?;
                            Some(curve::duty_at(&speed(ch.id, s), ch.id, 0, s, t + offset))
                        })
                        .max()
                };
                return Some(match (at(0.0), at(DOWN_BAND)) {
                    (Some(duty), Some(floor)) => {
                        live.insert(id.clone(), floor);
                        (id, SpeedSetting::Fixed { duty })
                    }
                    // No reading yet: balanced until one arrives.
                    _ => (
                        id,
                        SpeedSetting::Preset {
                            preset: curve::Preset::Balanced,
                        },
                    ),
                });
            }
            // Live as soon as one followed reading isn't the liquid (which
            // the cooler can follow by itself) and Lumora has it.
            // A device without curves of its own follows the liquid live too.
            let live_reading = srcs.iter().any(|s| {
                if curve::is_liquid(s) {
                    model.software_only() && liquid.is_some()
                } else {
                    temps::get(s).is_some()
                }
            });
            if ch.kind == ChannelKind::Curve && live_reading {
                // Whichever curve asks for more.
                let at = |offset: f32| {
                    srcs.iter()
                        .filter_map(|s| {
                            let t = if curve::is_liquid(s) {
                                liquid
                            } else {
                                temps::get(s)
                            }?;
                            Some(curve::duty_at(
                                &speed(ch.id, s),
                                ch.id,
                                ch.min_duty,
                                s,
                                t + offset,
                            ))
                        })
                        .max()
                };
                if let (Some(mut duty), Some(mut floor)) = (at(0.0), at(DOWN_BAND)) {
                    if liquid.is_some_and(|l| l >= LIQUID_FAILSAFE) {
                        duty = 100;
                        floor = 100;
                    }
                    live.insert(id.clone(), floor);
                    return Some((id, SpeedSetting::Fixed { duty }));
                }
            }
            Some((id, speed(ch.id, "liquid")))
        })
        .collect();
    let applied = Applied {
        speeds,
        screen: model.screen().map(|_| cfg.screen.clone()),
        light: model.light().then(|| resolve_light(&cfg.light)),
    };
    (applied, live)
}

/// The temperatures a channel follows (a graphics card always its own).
fn sources_of(model: &Model, ch: &ChannelSpec, cfg: &CoolerConfig) -> Vec<&'static str> {
    if let Some(f) = model.fixed_source() {
        vec![f]
    } else if matches!(model, Model::Board(_)) && !cfg.follow.contains_key(ch.id) {
        // Motherboard headers follow the CPU until told otherwise.
        vec!["cpu"]
    } else {
        cfg.sources(ch.id)
    }
}

/// The temperatures a channel could follow.
fn choices(model: &Model, _ch: &ChannelSpec) -> Vec<&'static str> {
    if let Some(f) = model.fixed_source() {
        vec![f]
    } else {
        vec!["liquid", "gpu", "cpu"]
    }
}

/// "Match Lumora" becomes a plain color: the main effect's current color,
/// rounded so tiny flickers don't cause a stream of USB writes.
fn resolve_light(l: &LightSettings) -> LightSettings {
    if l.mode != LightMode::Sync {
        return l.clone();
    }
    let c = crate::ambient::get().unwrap_or(crate::Rgb::BLACK);
    LightSettings {
        mode: LightMode::Sync,
        colors: vec![sync_hex(c)],
        speed: l.speed,
    }
}

fn sync_hex(c: crate::Rgb) -> String {
    let q = |v: u8| ((v as u16 + 4) / 8 * 8).min(255) as u8;
    format!("#{:02x}{:02x}{:02x}", q(c.r), q(c.g), q(c.b))
}

fn views(inner: &Inner) -> Vec<CoolerView> {
    inner
        .coolers
        .iter()
        .map(|r| {
            let cfg = inner.configs.get(&r.found.id).cloned().unwrap_or_default();
            let owner = owner_app(r.found.vid);
            CoolerView {
                id: r.found.id.clone(),
                name: r.model.name().to_string(),
                vendor: r.model.vendor().into(),
                owner_app: owner.map(String::from),
                owner_running: owner.is_some_and(|a| owner_is_running(a, &inner.running_apps)),
                takeover: cfg.takeover,
                leave_speeds: cfg.leave_speeds,
                kind: r.model.kind(),
                state: r.state,
                message: r.message.clone(),
                notice: r.notice.clone(),
                firmware: r.firmware.clone(),
                status: r.status.clone(),
                channels: r
                    .model
                    .channels()
                    .into_iter()
                    .map(|ch| {
                        let follow = sources_of(&r.model, &ch, &cfg);
                        let own = r.status.as_ref().and_then(|st| st.liquid_c);
                        let liquid = if r.model.software_only() {
                            own.or_else(|| temps::get("liquid"))
                        } else {
                            own
                        };
                        let curves: Vec<CurveView> = choices(&r.model, &ch)
                            .into_iter()
                            .map(|s| {
                                let setting = cfg.speed_or(ch.id, s, r.model.default_setting());
                                let reading = if curve::is_liquid(s) {
                                    liquid
                                } else {
                                    temps::get(s)
                                };
                                CurveView {
                                    source: s.into(),
                                    table: curve::table_for(&setting, ch.id, ch.min_duty, s),
                                    range: curve::range(s),
                                    missing: reading.is_none(),
                                    duty: reading.map(|t| {
                                        curve::duty_at(&setting, ch.id, ch.min_duty, s, t)
                                    }),
                                    setting,
                                }
                            })
                            .collect();
                        let main = curves
                            .iter()
                            .find(|c| c.source == follow[0])
                            .cloned()
                            .expect("followed sources are choices");
                        ChannelView {
                            id: ch.id.into(),
                            name: ch.name.into(),
                            min_duty: ch.min_duty,
                            kind: ch.kind,
                            table: main.table,
                            range: main.range,
                            setting: main.setting,
                            follow: follow.iter().map(|s| s.to_string()).collect(),
                            curves,
                        }
                    })
                    .collect(),
                screen: r.model.screen().map(|(w, h)| ScreenView {
                    width: w,
                    height: h,
                    settings: cfg.screen.clone(),
                }),
                light: r.model.light().then(|| cfg.light.clone()),
                needs_setup: r.found.needs_setup,
                needs_restart: r.found.needs_restart,
            }
        })
        .collect()
}

/// Brings one taken-over cooler in line with its settings and reads it.
fn service(r: &mut Runtime, cfg: &CoolerConfig, backend: &SharedBackend) {
    let now = Instant::now();
    if r.found.needs_setup {
        r.state = CoolerState::NeedsSetup;
        r.message = r.found.problem.clone().unwrap_or_else(|| {
            "Lumora needs a one-time setup before it can reach this cooler.".into()
        });
        return;
    }
    if r.found.needs_restart {
        r.state = CoolerState::NeedsSetup;
        r.message = r.found.problem.clone().unwrap_or_else(|| {
            "Setup is done. Restart your PC once so Windows lets Lumora reach this cooler.".into()
        });
        return;
    }
    if r.driver.is_none() {
        if now < r.retry_at {
            return;
        }
        r.state = CoolerState::Connecting;
        let model = r.model;
        let link = backend
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .open(&r.found);
        let opened = link.and_then(|link| {
            let mut d = model.driver(link);
            d.initialize()?;
            Ok(d)
        });
        match opened {
            Ok(d) => {
                r.firmware = d.firmware();
                r.driver = Some(d);
                r.applied = Applied::default();
                r.software.clear();
                r.state = CoolerState::Active;
                r.message.clear();
            }
            Err(e) => {
                r.state = CoolerState::Error;
                r.message = open_error_message(&e, owner_app(r.found.vid));
                r.retry_at = now + RETRY_AFTER;
                return;
            }
        }
    }

    // A fan controller or motherboard has no liquid of its own: it follows
    // the AIO's. A cooler only ever uses its own.
    let own = r.status.as_ref().and_then(|st| st.liquid_c);
    let liquid_now = if r.model.software_only() {
        own.or_else(|| temps::get("liquid"))
    } else {
        own
    };
    let (mut want, live_speeds) = desired(&r.model, cfg, liquid_now, &r.software);
    // Live duties only move in steps, and only come down once the reading has
    // really dropped, so the fans don't hunt.
    for (ch, w) in want.speeds.iter_mut() {
        let (Some(&floor), true) = (live_speeds.get(ch), r.software.contains(ch)) else {
            continue;
        };
        if let (SpeedSetting::Fixed { duty: new }, Some(SpeedSetting::Fixed { duty: old })) =
            (&*w, r.applied.speeds.get(ch))
        {
            let (new, old) = (*new, *old);
            let next = if new >= old {
                if new - old < DUTY_STEP_UP && new != 100 {
                    old
                } else {
                    new
                }
            } else if floor >= old || old - floor < DUTY_STEP_DOWN {
                old
            } else {
                floor
            };
            *w = SpeedSetting::Fixed { duty: next };
        }
    }
    // Readings Lumora draws on the screen: the numbers to show right now.
    let live: Option<Vec<Option<i32>>> =
        want.screen
            .as_ref()
            .filter(|s| s.shows_readings())
            .map(|s| {
                s.sources()
                    .iter()
                    .enumerate()
                    .map(|(i, src)| {
                        let reading = if src == "liquid" {
                            r.status.as_ref().and_then(|st| st.liquid_c)
                        } else {
                            temps::get(src)
                        };
                        match (reading, r.screen_value.get(i).copied().flatten()) {
                            (Some(t), Some(shown))
                                if (t - shown as f32).abs() < LIVE_HYSTERESIS =>
                            {
                                Some(shown)
                            }
                            (Some(t), _) => Some(t.round() as i32),
                            (None, _) => None,
                        }
                    })
                    .collect()
            });
    let live_due = live.as_ref().is_some_and(|v| {
        *v != r.screen_value && now.duration_since(r.screen_drawn) >= LIVE_SCREEN_EVERY
    });
    let d = r.driver.as_mut().expect("opened above");
    let result = (|| -> std::io::Result<()> {
        // Speeds Lumora no longer sets are forgotten, so taking them back
        // later sends them again.
        r.applied
            .speeds
            .retain(|ch, _| want.speeds.contains_key(ch));
        // Settings to apply, or the readings on the screen have moved on.
        if (r.applied != want || live_due) && now.duration_since(r.last_write) >= MIN_WRITE_GAP {
            // One change per pass: firmware dislikes bursts of curve writes.
            if let Some((ch, setting)) = want
                .speeds
                .iter()
                .find(|(ch, s)| r.applied.speeds.get(*ch) != Some(s))
            {
                d.set_speed(ch, setting)?;
                r.applied.speeds.insert(ch.clone(), setting.clone());
                if live_speeds.contains_key(ch) {
                    r.software.insert(ch.clone());
                } else {
                    r.software.remove(ch);
                }
            } else if want.screen != r.applied.screen || live_due {
                if let Some(s) = &want.screen {
                    let size = r.model.screen().map_or(0, |(w, _)| w as usize);
                    let picture = matches!(
                        s.mode,
                        ScreenMode::Color | ScreenMode::Image | ScreenMode::Temperature
                    );
                    let values = live.clone().unwrap_or_default();
                    r.screen_value = values.clone();
                    r.screen_drawn = Instant::now();
                    let shown = (|| -> std::io::Result<()> {
                        let px = super::screen::pixels(s, size, &values)?;
                        if px.is_some() && d.wants_bulk() {
                            let bulk = backend
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .open_bulk(&r.found)?;
                            d.attach_bulk(bulk);
                        }
                        d.set_screen(s, px.as_deref())
                    })();
                    match shown {
                        Ok(()) => r.notice.clear(),
                        // A picture that won't go up isn't worth dropping the
                        // cooler over: say so and keep running it.
                        Err(e) if picture => {
                            r.notice = format!("Couldn't put that on the screen: {e}")
                        }
                        Err(e) => return Err(e),
                    }
                }
                r.applied.screen = want.screen.clone();
            } else if want.light != r.applied.light {
                if let Some(l) = &want.light {
                    d.set_light(l)?;
                }
                r.applied.light = want.light.clone();
            }
            r.last_write = Instant::now();
        }
        // A cooler busy answering another app can miss a reading now and
        // then: keep the last one rather than dropping the cooler (and the
        // fans it's driving) over a single hiccup.
        match d.status() {
            Ok(mut st) => {
                r.status_fails = 0;
                match st.liquid_c {
                    Some(c) => r.last_liquid = Some((c, Instant::now())),
                    None => {
                        st.liquid_c = r
                            .last_liquid
                            .filter(|(_, at)| at.elapsed() < LIQUID_HOLD)
                            .map(|(c, _)| c)
                    }
                }
                r.status = Some(st);
            }
            Err(e) => {
                r.status_fails += 1;
                if r.status_fails >= STATUS_FAILS_ALLOWED || r.status.is_none() {
                    return Err(e);
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        r.status_fails = 0;
        r.driver = None;
        r.status = None;
        r.state = CoolerState::Error;
        r.message = format!("Lost the connection to the cooler ({e}). Retrying…");
        r.retry_at = now + RETRY_AFTER;
    }
}

/// The backend, shared by the coolers' threads (held only while opening).
type SharedBackend = Arc<Mutex<Box<dyn Backend>>>;

fn run(shared: Arc<Shared>, backend: Box<dyn Backend>, owner_check: OwnerCheck) {
    let backend: SharedBackend = Arc::new(Mutex::new(backend));
    let mut next_discover = Instant::now();
    let mut next_owner_check = Instant::now();
    let mut last_sent: Option<Vec<CoolerView>> = None;
    let mut published = false;
    // One thread per cooler, so one that's slow to answer (or to connect)
    // can't hold up the others: a stuck AIO used to stall the GPU and
    // motherboard fans for as long as it took.
    let mut workers: BTreeMap<String, JoinHandle<()>> = BTreeMap::new();

    while !shared.stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= next_owner_check {
            let apps = owner_check();
            shared.lock().running_apps = apps;
            next_owner_check = now + OWNER_CHECK_EVERY;
        }
        if now >= next_discover {
            let found = backend.lock().unwrap_or_else(|e| e.into_inner()).discover();
            let took = now.elapsed().as_millis() as u64;
            shared.discover_ms.store(took, Ordering::Relaxed);
            shared
                .discover_slowest_ms
                .fetch_max(took, Ordering::Relaxed);
            let mut inner = shared.lock();
            inner
                .coolers
                .retain(|r| found.iter().any(|f| f.id == r.found.id));
            for f in found {
                if let Some(r) = inner.coolers.iter_mut().find(|r| r.found.id == f.id) {
                    // Setup (or the restart after it) may have finished.
                    let reachable_now = (r.found.needs_setup && !f.needs_setup)
                        || (r.found.needs_restart && !f.needs_restart);
                    r.found.needs_setup = f.needs_setup;
                    r.found.needs_restart = f.needs_restart;
                    r.found.problem = f.problem.clone();
                    if reachable_now {
                        r.reachable_now = true;
                    }
                    continue;
                }
                if let Some(model) = Model::find(f.vid, f.pid) {
                    inner.coolers.push(Runtime {
                        found: f,
                        model,
                        driver: None,
                        firmware: None,
                        state: CoolerState::Idle,
                        message: String::new(),
                        notice: String::new(),
                        status: None,
                        applied: Applied::default(),
                        retry_at: now,
                        last_write: now - MIN_WRITE_GAP,
                        screen_value: Vec::new(),
                        screen_drawn: now,
                        software: BTreeSet::new(),
                        status_fails: 0,
                        last_liquid: None,
                        reachable_now: false,
                        pass_ms: 0,
                        slowest: (0, ""),
                    });
                }
            }
            let ids: Vec<String> = inner.coolers.iter().map(|r| r.found.id.clone()).collect();
            drop(inner);
            workers.retain(|_, w| !w.is_finished());
            for id in ids {
                if workers.contains_key(&id) {
                    continue;
                }
                let (s, b, key) = (shared.clone(), backend.clone(), id.clone());
                if let Ok(w) = thread::Builder::new()
                    .name("lumora-cooler".into())
                    .spawn(move || look_after(s, b, key))
                {
                    workers.insert(id, w);
                }
            }
            next_discover = now + DISCOVER_EVERY;
        }

        // The liquid other fans follow: the first cooler with a fresh one.
        // A cooler that stops answering stops counting after a short hold,
        // rather than leaving an old number in charge.
        let liquid = shared.lock().coolers.iter().find_map(|r| {
            r.last_liquid
                .filter(|(_, at)| at.elapsed() < LIQUID_SHARED_HOLD)
                .map(|(c, _)| c)
        });
        // Only touch the shared reading when this manager owns it.
        if liquid.is_some() || published {
            temps::set("liquid", liquid);
            published = liquid.is_some();
        }

        let current = views(&shared.lock());
        if last_sent.as_ref() != Some(&current) {
            (shared.listener)(current.clone());
            last_sent = Some(current);
        }

        let guard = shared.lock();
        if !shared.stop.load(Ordering::SeqCst) {
            let _ = shared.wake.wait_timeout(guard, POLL);
        }
    }

    // Let each cooler's thread finish its pass (not forever: a cooler that
    // isn't answering mustn't keep Lumora from closing).
    let end = Instant::now() + Duration::from_secs(4);
    for (_, w) in workers {
        while !w.is_finished() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        if w.is_finished() {
            let _ = w.join();
        }
    }

    // Lumora's temperature screen can't update without Lumora: hand those
    // screens back to the cooler's own live display.
    let mut inner = shared.lock();
    let configs = inner.configs.clone();
    for r in inner.coolers.iter_mut() {
        if let (Some(d), Some(cfg)) = (r.driver.as_mut(), configs.get(&r.found.id)) {
            // Speeds Lumora drove live can't follow anything once it's gone:
            // leave the liquid curves, which the cooler runs by itself.
            restore_curves(d.as_mut(), &r.model, cfg, &r.software);
            if cfg.takeover && cfg.screen.shows_readings() {
                let _ = d.set_screen(
                    &ScreenSettings {
                        mode: ScreenMode::Liquid,
                        ..cfg.screen.clone()
                    },
                    None,
                );
            }
        }
    }
}

/// Looks after one cooler, about once a second, until it's gone or Lumora
/// stops.
fn look_after(shared: Arc<Shared>, backend: SharedBackend, id: String) {
    while !shared.stop.load(Ordering::SeqCst) {
        let start = Instant::now();
        // Take the runtime out while talking to the cooler (no lock held
        // during USB traffic); a placeholder keeps its place in the list.
        let taken = {
            let mut inner = shared.lock();
            let cfg = inner.configs.get(&id).cloned().unwrap_or_default();
            match inner.coolers.iter_mut().find(|r| r.found.id == id) {
                Some(r) => {
                    let placeholder = r.shallow();
                    Some((std::mem::replace(r, placeholder), cfg))
                }
                None => None,
            }
        };
        let Some((mut runtime, cfg)) = taken else {
            return;
        };
        if runtime.reachable_now {
            runtime.reachable_now = false;
            runtime.state = CoolerState::Idle;
            runtime.message.clear();
            runtime.retry_at = start;
        }
        let doing = if runtime.driver.is_none() {
            "connecting"
        } else {
            "running"
        };
        if cfg.takeover {
            service(&mut runtime, &cfg, &backend);
        } else {
            // Hand it back: close our handle, keep the last curve on the
            // device (a liquid one, not a speed Lumora was driving live).
            if let Some(d) = runtime.driver.as_mut() {
                restore_curves(d.as_mut(), &runtime.model, &cfg, &runtime.software);
            }
            runtime.software.clear();
            runtime.driver = None;
            runtime.status = None;
            runtime.state = CoolerState::Idle;
            runtime.message.clear();
            runtime.retry_at = start;
        }
        let took = start.elapsed().as_millis() as u64;
        runtime.pass_ms = took;
        if took > runtime.slowest.0 {
            runtime.slowest = (took, doing);
        }
        shared.pass_ms.store(took, Ordering::Relaxed);
        shared.slowest_ms.fetch_max(took, Ordering::Relaxed);
        {
            let mut inner = shared.lock();
            let Some(r) = inner.coolers.iter_mut().find(|r| r.found.id == id) else {
                // Unplugged meanwhile: dropping it closes the handle.
                return;
            };
            // Discovery may have changed these while it was out.
            runtime.found.needs_setup = r.found.needs_setup;
            runtime.found.needs_restart = r.found.needs_restart;
            runtime.found.problem = r.found.problem.clone();
            runtime.reachable_now |= r.reachable_now;
            *r = runtime;
            if !shared.stop.load(Ordering::SeqCst) {
                let _ = shared.wake.wait_timeout(inner, POLL);
            }
        }
    }
}

/// Puts the liquid curve back on channels Lumora was driving live (or, on a
/// device without curves, hands them back to its own control).
fn restore_curves(
    d: &mut dyn Driver,
    model: &Model,
    cfg: &CoolerConfig,
    software: &BTreeSet<String>,
) {
    for ch in software {
        let back = if model.software_only() {
            SpeedSetting::Auto
        } else {
            cfg.speed(ch, "liquid")
        };
        let _ = d.set_speed(ch, &back);
    }
}

impl Runtime {
    /// A copy without the device handle (handles aren't cloneable).
    fn shallow(&self) -> Runtime {
        Runtime {
            found: self.found.clone(),
            model: self.model,
            driver: None,
            firmware: self.firmware.clone(),
            state: self.state,
            message: self.message.clone(),
            notice: self.notice.clone(),
            status: self.status.clone(),
            applied: self.applied.clone(),
            retry_at: self.retry_at,
            last_write: self.last_write,
            screen_value: self.screen_value.clone(),
            screen_drawn: self.screen_drawn,
            software: self.software.clone(),
            status_fails: self.status_fails,
            last_liquid: self.last_liquid,
            reachable_now: self.reachable_now,
            pass_ms: self.pass_ms,
            slowest: self.slowest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::curve::Preset;
    use super::super::fake::FakeBackend;
    use super::super::kraken::PUMP_MIN_DUTY;
    use super::super::nzxt_fans;
    use super::super::LightSpeed;
    use super::*;

    /// Tests that feed a shared reading (GPU, or a liquid other tests may
    /// pick up) run one at a time.
    static GPU_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn wait(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            if f() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {what}");
    }

    fn manager(
        backend: FakeBackend,
        configs: BTreeMap<String, CoolerConfig>,
        apps: &[&str],
    ) -> CoolingManager {
        let apps: HashSet<String> = apps.iter().map(|s| s.to_string()).collect();
        CoolingManager::new(
            Box::new(backend),
            configs,
            Box::new(move || apps.clone()),
            Arc::new(|_| {}),
        )
    }

    #[test]
    fn leaves_cooler_alone_until_taken_over() {
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &["nzxt cam.exe"]);
        wait("discovery", || m.views().len() == 1);
        let v = &m.views()[0];
        assert_eq!(v.name, "Kraken Elite (2023)");
        assert_eq!(v.state, CoolerState::Idle);
        assert!(v.owner_running, "CAM is detected");
        assert_eq!(v.channels.len(), 2);
        assert_eq!(v.screen.as_ref().unwrap().width, 640);
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            dev.lock().unwrap().writes,
            0,
            "nothing is sent to a cooler left to CAM"
        );
    }

    #[test]
    fn takeover_applies_settings_and_reports_status() {
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();

        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.speeds.insert(
            "fan".into(),
            SpeedSetting::Preset {
                preset: Preset::Silent,
            },
        );
        cfg.speeds
            .insert("pump".into(), SpeedSetting::Fixed { duty: 5 });
        cfg.screen.brightness = 60;
        cfg.screen.rotation = 180;
        m.set_config(&id, cfg.clone());

        wait("active with status", || {
            let v = &m.views()[0];
            v.state == CoolerState::Active && v.status.is_some()
        });
        wait("all settings applied", || {
            let d = dev.lock().unwrap();
            d.curves.len() >= 2 && d.liquid_screen
        });
        let v = &m.views()[0];
        assert_eq!(v.firmware.as_deref(), Some("2.4.0"));
        let s = v.status.as_ref().unwrap();
        assert!((s.liquid_c.unwrap() - 33.4).abs() < 0.01);
        {
            let d = dev.lock().unwrap();
            assert!(d.initialized);
            assert_eq!(d.brightness, 60);
            assert_eq!(d.orientation, 2);
            let pump = &d.curves.iter().find(|(c, _)| c == "pump").unwrap().1;
            assert!(
                pump.iter().all(|&x| x >= PUMP_MIN_DUTY),
                "pump minimum enforced"
            );
            let fan = &d.curves.iter().find(|(c, _)| c == "fan").unwrap().1;
            assert_eq!(fan[0], 25);
        }
        assert!((temps::get("liquid").unwrap() - 33.4).abs() < 0.01);

        // Unchanged settings aren't rewritten.
        let curves = dev.lock().unwrap().curves.len();
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(dev.lock().unwrap().curves.len(), curves);

        // A new curve goes out on its own.
        cfg.speeds.insert(
            "fan".into(),
            SpeedSetting::Custom {
                points: vec![(20, 45), (50, 90)],
            },
        );
        m.set_config(&id, cfg.clone());
        wait("new fan curve", || {
            dev.lock()
                .unwrap()
                .curves
                .last()
                .is_some_and(|(c, t)| c == "fan" && t[0] == 45)
        });

        // Handing back closes the handle and stops all traffic.
        cfg.takeover = false;
        m.set_config(&id, cfg);
        wait("idle", || m.views()[0].state == CoolerState::Idle);
        let writes = dev.lock().unwrap().writes;
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(dev.lock().unwrap().writes, writes);
    }

    #[test]
    fn leaving_speeds_alone_still_runs_screen_and_lighting() {
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        let mut cfg = CoolerConfig {
            takeover: true,
            leave_speeds: true,
            ..Default::default()
        };
        cfg.screen.brightness = 40;
        m.set_config(&id, cfg.clone());
        wait("screen applied", || dev.lock().unwrap().brightness == 40);
        thread::sleep(Duration::from_millis(2500));
        assert!(dev.lock().unwrap().curves.is_empty(), "no speed writes");
        assert!(m.views()[0].leave_speeds);
        assert!(m.views()[0].status.is_some(), "readings continue");

        // Taking speeds back sends them.
        cfg.leave_speeds = false;
        m.set_config(&id, cfg);
        wait("curves sent", || dev.lock().unwrap().curves.len() >= 2);
    }

    #[test]
    fn fans_can_follow_the_gpu_and_go_back_to_liquid() {
        let _one = GPU_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        temps::set("gpu", Some(65.0));
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.follow.insert("fan".into(), "gpu".into());
        m.set_config(&id, cfg.clone());
        // Balanced GPU curve at 65 °C: 60 %, sent as a flat table.
        wait("live duty", || {
            let d = dev.lock().unwrap();
            d.curves
                .iter()
                .any(|(c, t)| c == "fan" && t[0] == 60 && t[30] == 60)
                && d.curves.iter().any(|(c, _)| c == "pump")
        });
        let v = &m.views()[0];
        let fan = v.channels.iter().find(|c| c.id == "fan").unwrap();
        assert_eq!(fan.follow, vec!["gpu".to_string()]);
        assert_eq!(fan.range, (30, 89));
        let gpu = fan.curves.iter().find(|c| c.source == "gpu").unwrap();
        assert!(!gpu.missing);
        assert_eq!(gpu.duty, Some(60));

        // Small moves don't rewrite; big ones do.
        temps::set("gpu", Some(64.0));
        let n = dev.lock().unwrap().curves.len();
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(dev.lock().unwrap().curves.len(), n, "within the step");
        temps::set("gpu", Some(75.0));
        wait("faster", || {
            dev.lock()
                .unwrap()
                .curves
                .last()
                .is_some_and(|(c, t)| c == "fan" && t[0] == 85)
        });

        // Handing back leaves the liquid curve on the cooler.
        cfg.takeover = false;
        m.set_config(&id, cfg);
        wait("liquid curve back", || {
            dev.lock()
                .unwrap()
                .curves
                .last()
                .is_some_and(|(c, t)| c == "fan" && t[0] == 30 && t[39] == 100)
        });
        temps::set("gpu", None);
    }

    #[test]
    fn two_temperatures_run_at_whichever_asks_for_more() {
        let _one = GPU_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        // The fake liquid sits at 33.4 °C: the liquid curve asks for 51 %.
        temps::set("gpu", Some(40.0));
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.follow.insert("fan".into(), "gpu,liquid".into());
        m.set_config(&id, cfg.clone());
        wait("liquid wins", || {
            dev.lock()
                .unwrap()
                .curves
                .iter()
                .any(|(c, t)| c == "fan" && t[0] == 51 && t[30] == 51)
        });
        assert_eq!(
            m.views()[0].channels[1].follow,
            vec!["liquid".to_string(), "gpu".to_string()]
        );
        // A hot GPU takes over (balanced GPU curve: 85 % at 75 °C).
        temps::set("gpu", Some(75.0));
        wait("gpu wins", || {
            dev.lock()
                .unwrap()
                .curves
                .last()
                .is_some_and(|(c, t)| c == "fan" && t[0] == 85)
        });
        temps::set("gpu", None);
    }

    #[test]
    fn case_fans_follow_the_aio_liquid_live_and_rest_at_a_safe_speed() {
        let (backend, _kraken) = FakeBackend::with_kraken(0x300C);
        let fans = backend.add_fans(0x2019);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 2);
        let v = m.views();
        let ctl = v.iter().find(|c| c.kind == "fans").unwrap();
        assert!(!ctl.takeover, "case fans start hands-off");
        assert_eq!(ctl.channels.len(), 3);
        let id = ctl.id.clone();
        let kraken = v.iter().find(|c| c.kind == "aio").unwrap().id.clone();
        // The AIO has to be running for its liquid reading to exist.
        m.set_config(
            &kraken,
            CoolerConfig {
                takeover: true,
                ..Default::default()
            },
        );
        thread::sleep(Duration::from_millis(1500));
        assert!(fans.lock().unwrap().sets.is_empty(), "untouched while off");

        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        m.set_config(&id, cfg.clone());
        // Fake liquid 33.4 °C on the balanced fan curve: 51 %.
        wait("live duty", || fans.lock().unwrap().duties == [51, 51, 51]);
        wait("readings", || {
            m.views()
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.status.clone())
                .is_some_and(|s| s.fan_rpms == vec![765, 765, 0])
        });

        // Handing back leaves them at the safe speed.
        cfg.takeover = false;
        m.set_config(&id, cfg);
        wait("safe speed", || {
            fans.lock().unwrap().duties == [nzxt_fans::SAFE_DUTY; 3]
        });
    }

    #[test]
    fn a_cooler_that_stops_answering_doesnt_hold_up_the_others() {
        let (backend, _kraken) = FakeBackend::with_kraken(0x300C);
        let hydro = backend.add_hydro(0x0C13);
        hydro.lock().unwrap().stall = Some(Duration::from_secs(8));
        let fans = backend.add_fans(0x2019);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 3);
        let on = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        for v in m.views() {
            if v.kind != "fans" {
                m.set_config(&v.id, on.clone());
            }
        }
        thread::sleep(Duration::from_millis(1500));
        let fan_id = m.views().into_iter().find(|c| c.kind == "fans").unwrap().id;
        let start = Instant::now();
        m.set_config(&fan_id, on);
        // The fans follow the Kraken's liquid while the Corsair is stuck.
        wait("live duty", || fans.lock().unwrap().duties == [51, 51, 51]);
        // Well under the stall, with room for a busy test machine.
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "the fans waited {:?} on the stuck cooler",
            start.elapsed()
        );
        assert!(
            m.pass_report()
                .iter()
                .any(|l| l.contains("H115i") || l.contains("Hydro")),
            "{:?}",
            m.pass_report()
        );
        // Don't wait for the stuck one at shutdown longer than the cap.
        let t = Instant::now();
        m.shutdown();
        assert!(t.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn motherboard_headers_stay_with_the_bios_until_given_a_curve() {
        let _one = GPU_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        static BOARD: super::super::board::BoardModel = super::super::board::BoardModel {
            pid: 0x107,
            name: "Motherboard fans (test)",
            fans: 3,
        };
        let model = Model::Board(&BOARD);
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        let (want, live) = desired(&model, &cfg, None, &BTreeSet::new());
        assert!(want.speeds.values().all(|s| *s == SpeedSetting::Auto));
        assert!(live.is_empty());

        temps::set("gpu", Some(65.0));
        cfg.follow.insert("h2".into(), "gpu".into());
        cfg.speeds.insert("h2@gpu".into(), SpeedSetting::default());
        let (want, _) = desired(&model, &cfg, None, &BTreeSet::new());
        assert_eq!(want.speeds["h1"], SpeedSetting::Auto);
        assert_eq!(want.speeds["h2"], SpeedSetting::Fixed { duty: 60 });
        temps::set("gpu", None);
        let (want, _) = desired(&model, &cfg, None, &BTreeSet::new());
        assert_eq!(want.speeds["h2"], SpeedSetting::Auto, "no reading: BIOS");
    }

    #[test]
    fn hydro_pump_switches_modes_by_temperature() {
        // Its liquid reading is shared, like the GPU's.
        let _one = GPU_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (backend, dev) = FakeBackend::with_hydro(0x0C13);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        // Fake liquid 31.7 °C: below 33, quiet.
        cfg.speeds.insert(
            "pump".into(),
            SpeedSetting::Steps {
                balanced: 33,
                performance: 40,
            },
        );
        m.set_config(&id, cfg.clone());
        wait("quiet", || dev.lock().unwrap().pump_mode == 0);
        dev.lock().unwrap().liquid_c = 36.0;
        wait("balanced", || dev.lock().unwrap().pump_mode == 1);
        dev.lock().unwrap().liquid_c = 41.0;
        wait("performance", || dev.lock().unwrap().pump_mode == 2);
        // Half a degree under the switch point isn't enough to drop back.
        dev.lock().unwrap().liquid_c = 39.5;
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(dev.lock().unwrap().pump_mode, 2, "held");
        dev.lock().unwrap().liquid_c = 38.5;
        wait("back to balanced", || dev.lock().unwrap().pump_mode == 1);
    }

    #[test]
    fn busy_cooler_reports_a_clear_error_and_recovers() {
        let (backend, dev) = FakeBackend::with_kraken(0x3012);
        dev.lock().unwrap().busy = true;
        let mut configs = BTreeMap::new();
        configs.insert(
            "hid:1e71:3012:FAKE0001".to_string(),
            CoolerConfig {
                takeover: true,
                ..Default::default()
            },
        );
        let m = manager(backend, configs, &[]);
        wait("error", || {
            m.views()
                .first()
                .is_some_and(|v| v.state == CoolerState::Error)
        });
        assert!(m.views()[0].message.contains("isn't answering"));
        dev.lock().unwrap().busy = false;
        wait("recovered", || m.views()[0].state == CoolerState::Active);
    }

    #[test]
    fn a_missed_reading_keeps_the_cooler_and_its_liquid() {
        let (backend, dev) = FakeBackend::with_kraken(0x3012);
        let mut configs = BTreeMap::new();
        configs.insert(
            "hid:1e71:3012:FAKE0001".to_string(),
            CoolerConfig {
                takeover: true,
                ..Default::default()
            },
        );
        let m = manager(backend, configs, &[]);
        wait("active", || {
            m.views()
                .first()
                .is_some_and(|v| v.state == CoolerState::Active && v.status.is_some())
        });
        // A couple of seconds of no answers: still running, liquid still shown.
        dev.lock().unwrap().busy = true;
        let end = Instant::now() + Duration::from_millis(1800);
        while Instant::now() < end {
            let v = m.views()[0].clone();
            assert_eq!(v.state, CoolerState::Active, "kept through a hiccup");
            assert!(v.status.and_then(|s| s.liquid_c).is_some(), "liquid kept");
            thread::sleep(Duration::from_millis(100));
        }
        dev.lock().unwrap().busy = false;
    }

    #[test]
    fn corsair_hydro_takeover_sets_modes_curves_and_light() {
        let (backend, dev) = FakeBackend::with_hydro(0x0C13);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let v = m.views()[0].clone();
        assert_eq!(
            (v.vendor.as_str(), v.name.as_str()),
            ("Corsair", "H115i Pro")
        );
        assert_eq!(v.owner_app.as_deref(), Some("Corsair iCUE"));
        assert_eq!(v.channels[0].kind, ChannelKind::Modes);
        assert!(v.light.is_some() && v.screen.is_none());
        thread::sleep(Duration::from_millis(1200));
        assert_eq!(
            dev.lock().unwrap().writes,
            0,
            "left to iCUE until taken over"
        );

        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.speeds.insert(
            "pump".into(),
            SpeedSetting::Preset {
                preset: Preset::Performance,
            },
        );
        cfg.speeds.insert(
            "fan".into(),
            SpeedSetting::Custom {
                points: vec![(25, 20), (40, 60)],
            },
        );
        cfg.light = LightSettings {
            mode: LightMode::Pulse,
            colors: vec!["#ff0000".into(), "#0000ff".into()],
            speed: LightSpeed::Slower,
        };
        m.set_config(&v.id, cfg.clone());
        wait("everything applied", || {
            let d = dev.lock().unwrap();
            d.pump_mode == 2 && d.fan_curves.len() >= 2 && d.light.len() >= 3
        });
        wait("status", || {
            m.views()[0]
                .status
                .as_ref()
                .is_some_and(|s| s.pump_mode.as_deref() == Some("performance"))
        });
        let v = m.views()[0].clone();
        let s = v.status.unwrap();
        assert_eq!(v.firmware.as_deref(), Some("1.1.15.4"));
        assert!((s.liquid_c.unwrap() - 31.7).abs() < 0.01);
        assert_eq!(s.fan_rpms, vec![900, 920]);
        {
            let d = dev.lock().unwrap();
            let (fan, curve) = &d.fan_curves[0];
            assert_eq!(*fan, 0);
            assert_eq!(&curve[..3], &[25, 40, 59]);
            assert_eq!(&curve[7..10], &[20, 60, 100]);
            assert_eq!(d.light.last().unwrap(), &vec![0x52, 0x01]);
        }

        cfg.speeds
            .insert("fan".into(), SpeedSetting::Fixed { duty: 55 });
        m.set_config(&v.id, cfg);
        wait("fixed fans", || dev.lock().unwrap().fan_fixed.len() >= 2);
        assert_eq!(dev.lock().unwrap().fan_fixed[..2], [(0, 55), (1, 55)]);
    }

    #[test]
    fn corsair_without_access_driver_waits_for_setup() {
        let (backend, dev) = FakeBackend::with_hydro(0x0C13);
        dev.lock().unwrap().needs_setup = true;
        let mut configs = BTreeMap::new();
        configs.insert(
            "usb:1b1c:0c13:1-4".to_string(),
            CoolerConfig {
                takeover: true,
                ..Default::default()
            },
        );
        let m = manager(backend, configs, &[]);
        wait("needs setup", || {
            m.views()
                .first()
                .is_some_and(|v| v.state == CoolerState::NeedsSetup && v.needs_setup)
        });
        assert_eq!(dev.lock().unwrap().writes, 0);
        dev.lock().unwrap().needs_setup = false;
        wait("active after setup", || {
            m.views()[0].state == CoolerState::Active
        });
    }

    #[test]
    fn access_denied_points_at_the_vendor_app() {
        let e = std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "Access is denied. (os error 5)",
        );
        let msg = open_error_message(&e, Some("NZXT CAM"));
        assert!(msg.contains("locked") && msg.contains("NZXT CAM"), "{msg}");
        let running: HashSet<String> = ["nzxt cam.exe".to_string()].into();
        assert!(owner_is_running("NZXT CAM", &running));
        assert!(!owner_is_running("Corsair iCUE", &running));
    }

    #[test]
    fn kraken_screen_shows_colors_and_pictures() {
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.screen.mode = ScreenMode::Color;
        cfg.screen.colors = vec!["#ff0000".into(), "#0000ff".into()];
        m.set_config(&id, cfg.clone());
        wait("picture shown", || {
            dev.lock().unwrap().shown_bucket.is_some()
        });
        {
            let d = dev.lock().unwrap();
            let px = 640 * 640 * 4;
            assert_eq!(d.bulk.len(), 20 + px, "header plus every pixel");
            assert_eq!(&d.bulk[..4], &[0x12, 0xFA, 0x01, 0xE8]);
            assert_eq!(&d.bulk[16..20], &(px as u32).to_le_bytes());
            assert_eq!(
                &d.bulk[20..24],
                &[255, 0, 0, 0],
                "top-left is the first color"
            );
        }
        assert!(m.views()[0].notice.is_empty());

        // A picture from a file, then back to the built-in screen.
        let file =
            std::env::temp_dir().join(format!("lumora-screen-test-{}.rgba", std::process::id()));
        std::fs::write(&file, vec![9u8; 640 * 640 * 4]).unwrap();
        cfg.screen.mode = ScreenMode::Image;
        cfg.screen.image = Some(file.display().to_string());
        m.set_config(&id, cfg.clone());
        wait("picture from file", || {
            dev.lock().unwrap().bulk.get(20..24) == Some(&[9, 9, 9, 0])
        });
        let _ = std::fs::remove_file(&file);

        cfg.screen.mode = ScreenMode::Liquid;
        m.set_config(&id, cfg.clone());
        wait("liquid screen", || {
            let d = dev.lock().unwrap();
            d.liquid_screen && d.shown_bucket.is_none()
        });

        // A missing file is a notice, not a lost cooler.
        cfg.screen.mode = ScreenMode::Image;
        cfg.screen.image = Some("/nonexistent/lumora.rgba".into());
        m.set_config(&id, cfg);
        wait("notice", || !m.views()[0].notice.is_empty());
        assert_eq!(m.views()[0].state, CoolerState::Active);
    }

    #[test]
    fn corsair_follows_lumora_color() {
        let (backend, dev) = FakeBackend::with_hydro(0x0C13);
        let mut configs = BTreeMap::new();
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.light.mode = LightMode::Sync;
        configs.insert("usb:1b1c:0c13:1-4".to_string(), cfg);
        crate::ambient::set(crate::Rgb {
            r: 250,
            g: 10,
            b: 120,
        });
        let m = manager(backend, configs, &[]);
        // Other tests run the engine too, so only check that a color went out.
        wait("synced color", || {
            dev.lock()
                .unwrap()
                .light
                .iter()
                .any(|msg| msg.first() == Some(&0x56))
        });
        drop(m);
        assert_eq!(
            sync_hex(crate::Rgb {
                r: 250,
                g: 10,
                b: 120
            }),
            "#f80878"
        );
        assert_eq!(sync_hex(crate::Rgb { r: 255, g: 3, b: 0 }), "#ff0000");
    }

    #[test]
    fn lumora_temperature_screen_swaps_slots_and_hands_back_on_exit() {
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.screen.mode = ScreenMode::Temperature;
        cfg.screen.text_color = "#00ff00".into();
        m.set_config(&id, cfg.clone());
        wait("drawn", || dev.lock().unwrap().shown_bucket.is_some());
        let first = dev.lock().unwrap().shown_bucket;
        {
            let d = dev.lock().unwrap();
            let green = d.bulk[20..]
                .chunks(4)
                .filter(|p| p[1] > 200 && p[0] < 40)
                .count();
            assert!(green > 1000, "digits in the text color ({green} px)");
        }
        // A settings change redraws into the other slot.
        cfg.screen.background = vec!["#202020".into()];
        m.set_config(&id, cfg);
        wait("other slot", || {
            dev.lock()
                .unwrap()
                .shown_bucket
                .is_some_and(|b| Some(b) != first)
        });
        m.shutdown();
        let d = dev.lock().unwrap();
        assert!(
            d.liquid_screen && d.shown_bucket.is_none(),
            "back to the built-in screen"
        );
    }

    #[test]
    fn temperature_screen_follows_the_reading() {
        let (backend, dev) = FakeBackend::with_kraken(0x300C);
        let m = manager(backend, BTreeMap::new(), &[]);
        wait("discovery", || m.views().len() == 1);
        let id = m.views()[0].id.clone();
        let mut cfg = CoolerConfig {
            takeover: true,
            ..Default::default()
        };
        cfg.screen.mode = ScreenMode::Temperature;
        m.set_config(&id, cfg);
        wait("first drawing", || {
            dev.lock().unwrap().shown_bucket.is_some()
        });
        let first = dev.lock().unwrap().bulk.clone();
        // Nothing changed in the settings; only the liquid warms up.
        dev.lock().unwrap().liquid_c = 41.0;
        wait("redrawn with the new reading", || {
            let d = dev.lock().unwrap();
            d.writing.is_none() && d.bulk.len() == first.len() && d.bulk != first
        });
        // A reading that doesn't change the shown number causes no redraws.
        let writes = dev.lock().unwrap().bulk_writes;
        dev.lock().unwrap().liquid_c = 41.2;
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(dev.lock().unwrap().bulk_writes, writes);
    }

    #[test]
    fn corsair_waits_for_the_restart_after_setup_then_connects() {
        let (backend, dev) = FakeBackend::with_hydro(0x0C13);
        dev.lock().unwrap().needs_restart = true;
        let mut configs = BTreeMap::new();
        configs.insert(
            "usb:1b1c:0c13:1-4".to_string(),
            CoolerConfig {
                takeover: true,
                ..Default::default()
            },
        );
        let m = manager(backend, configs, &[]);
        wait("restart notice", || {
            m.views()
                .first()
                .is_some_and(|v| v.needs_restart && v.message.contains("Restart"))
        });
        assert_eq!(dev.lock().unwrap().writes, 0);
        dev.lock().unwrap().needs_restart = false;
        wait("active after the restart", || {
            m.views()[0].state == CoolerState::Active
        });
    }
}
