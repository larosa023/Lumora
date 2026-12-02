//! The window's controller: turns what Lumora knows into what the window
//! shows, and the window's clicks into Lumora's actions. Lives on the UI
//! thread; background work reaches it through `post`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumora_core::{EffectConfig, Rgb};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};

use crate::core::{Core, Event};
use crate::lighting::{self, chips, colors_for, labels, rgb_color, vendor_app, Lighting, PALETTES};
use crate::{App, AppWindow, NavRow, ProfileRow, Theme};

thread_local! {
    static CTL: RefCell<Option<Rc<RefCell<Ctl>>>> = const { RefCell::new(None) };
}

/// Runs `f` with the controller on the UI thread, from any thread.
pub fn post(f: impl FnOnce(&mut Ctl) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || run_posted(Box::new(f)));
}

/// Runs a posted task, or (when the controller is busy: Windows runs the
/// event loop inside window moves and resizes) tries again a moment later
/// rather than failing.
fn run_posted(f: Box<dyn FnOnce(&mut Ctl)>) {
    let Some(c) = CTL.with(|c| c.borrow().clone()) else { return };
    let busy = match c.try_borrow_mut() {
        Ok(mut c) => {
            f(&mut c);
            return;
        }
        Err(_) => true,
    };
    if busy {
        {
            let mut f = Some(f);
            slint::Timer::single_shot(Duration::from_millis(15), move || {
                if let Some(f) = f.take() {
                    run_posted(f);
                }
            });
        }
    }
}

/// Runs `f` with the controller now (UI thread only).
pub fn with(f: impl FnOnce(&mut Ctl)) {
    if let Some(c) = CTL.with(|c| c.borrow().clone()) {
        if let Ok(mut c) = c.try_borrow_mut() {
            f(&mut c);
        }
    }
}

/// What the color picker is editing.
#[derive(Clone)]
pub enum PickerTarget {
    EffectColor(usize),
    Accent,
    Cooler(String),
}

pub struct Ctl {
    pub ui: Weak<AppWindow>,
    pub core: Arc<Core>,
    pub lt: Lighting,
    pub selected: String,
    back: Vec<String>,
    forward: Vec<String>,
    pub profile_modified: bool,
    pub picker: Option<PickerTarget>,
    toast_timer: Timer,
    frame_timer: Timer,
    tile_timer: Timer,
    ambient_timer: Timer,
    started: Instant,
    last_tile: Instant,
    pub frames: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    pub window_visible: bool,
    /// The stage's size (logical) and the colors its background was drawn with.
    pub stage_bg: ((f32, f32), Option<[u8; 9]>),
    /// Minimized (or fully covered): previews and tiles stop drawing.
    pub minimized: bool,
    pub folded: std::collections::HashSet<String>,
    followed: Option<[f32; 3]>,
    pub extra_nav: Box<dyn Fn(&Ctl) -> Vec<NavRow>>,
}

impl Ctl {
    pub fn install(ui: &AppWindow, core: Arc<Core>) -> Rc<RefCell<Ctl>> {
        let snap = core.engine.snapshot();
        let ctl = Rc::new(RefCell::new(Ctl {
            ui: ui.as_weak(),
            core,
            lt: Lighting::new(snap),
            selected: String::new(),
            back: Vec::new(),
            forward: Vec::new(),
            profile_modified: false,
            picker: None,
            toast_timer: Timer::default(),
            frame_timer: Timer::default(),
            tile_timer: Timer::default(),
            ambient_timer: Timer::default(),
            started: Instant::now(),
            last_tile: Instant::now(),
            frames: Arc::new(Mutex::new(HashMap::new())),
            window_visible: true,
            stage_bg: ((0.0, 0.0), None),
            minimized: false,
            folded: std::collections::HashSet::new(),
            followed: None,
            extra_nav: Box::new(|_| Vec::new()),
        }));
        CTL.with(|c| *c.borrow_mut() = Some(ctl.clone()));
        ctl
    }

    pub fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window")
    }

    // ---- Events from the background --------------------------------------------

    pub fn on_event(&mut self, e: Event) {
        match e {
            Event::Changed => self.on_snapshot(),
            Event::Engine(_) => self.render_connection(),
            Event::Coolers(views) => crate::cooling::on_coolers(self, views),
            Event::Frames(_) => {}
        }
    }

    fn on_snapshot(&mut self) {
        let next = self.core.engine.snapshot();
        let sig = |s: &lumora_core::Snapshot| s.devices.iter().map(|d| format!("{}:{}:{}", d.id, d.led_count, d.managed)).collect::<Vec<_>>().join("|");
        let changed = sig(&next) != sig(&self.lt.snap);
        self.lt.snap = next;
        let is_page = self.selected.starts_with("cooler:") || self.selected.starts_with("sys:");
        if !self.selected.is_empty() && !is_page && self.lt.device(&self.selected).is_none() {
            self.selected.clear();
        }
        crate::restore_selection(self);
        if changed {
            self.lt.drop_views();
            self.render_all();
        } else {
            self.render_connection();
            self.render_power();
            self.render_head();
            self.render_inspector();
            self.render_nav();
        }
    }

    // ---- Rendering ---------------------------------------------------------------

    pub fn render_all(&mut self) {
        self.render_nav();
        self.render_stage();
        self.render_inspector();
        self.render_power();
        self.render_connection();
        self.render_profiles();
    }

    pub fn render_nav(&mut self) {
        let ui = self.ui();
        let mut rows = self.lt.nav_rows();
        rows.extend((self.extra_nav)(self));
        ui.global::<App>().set_nav(ModelRc::new(VecModel::from(rows)));
        ui.global::<App>().set_device_count(self.lt.snap.devices.len() as i32);
        ui.global::<App>().set_selected(self.selected.clone().into());
    }

    pub fn render_power(&self) {
        self.ui().global::<App>().set_lights_on(self.lt.snap.enabled);
    }

    pub fn page(&self) -> &'static str {
        if self.selected.starts_with("cooler:") {
            "cooler"
        } else if self.selected.starts_with("sys:") {
            "system"
        } else {
            "lighting"
        }
    }

    pub fn render_stage(&mut self) {
        let ui = self.ui();
        let a = ui.global::<App>();
        a.set_page(self.page().into());
        a.set_selected(self.selected.clone().into());
        self.render_head();
        match self.page() {
            "cooler" => return crate::cooling::render_page(self),
            "system" => return crate::system::render_page(self),
            _ => {}
        }
        a.set_empty_title("".into());
        a.set_empty_text("".into());
        a.set_hands_off(false);
        a.set_zones(ModelRc::default());
        let sel = self.selected.clone();
        if let Some(d) = self.lt.device(&sel).cloned() {
            a.set_single(true);
            a.set_single_dimmed(!d.managed);
            a.set_needs_leds(d.led_count == 0);
            if d.led_count == 0 {
                a.set_empty_title("Set up this device's LEDs".into());
                a.set_empty_text("Headers for fans and strips can't tell how many LEDs are plugged in. Enter a number for each one below and they light up right away.".into());
            }
            a.set_zones(lighting::zone_rows(&d));
            if !d.managed {
                let app = vendor_app(&d);
                a.set_hands_off(true);
                a.set_hands_off_title(match app {
                    Some(x) => format!("Lighting is left to {x}").into(),
                    None => "Lumora isn\u{2019}t controlling this device".into(),
                });
                a.set_hands_off_text(match app {
                    Some(x) => format!("Lumora doesn\u{2019}t touch this device, so {x} keeps its lighting, cooling and screen exactly as you set them.").into(),
                    None => "Lumora doesn\u{2019}t send anything to this device.".into(),
                });
            }
            self.lt.layout_single(&ui, &sel);
        } else {
            a.set_single(false);
            if self.lt.snap.devices.is_empty() {
                a.set_empty_title("No devices yet".into());
                a.set_empty_text("The hardware engine is connected but hasn\u{2019}t found any RGB hardware yet. Rescan from Settings and your devices appear here.".into());
            }
            self.lt.layout_cards(&ui);
        }
        self.render_tiles();
    }

    pub fn render_tiles(&mut self) {
        let sel = self.selected.clone();
        self.lt.build_tiles(&sel);
        let ui = self.ui();
        ui.global::<App>().set_tiles(ModelRc::from(self.lt.tiles.clone()));
        ui.global::<App>().set_effect(self.lt.config(&sel).effect.into());
        self.lt.animate_tiles(self.started.elapsed().as_secs_f32(), 0.03);
    }

    pub fn render_head(&self) {
        let ui = self.ui();
        let a = ui.global::<App>();
        match self.page() {
            "cooler" => return crate::cooling::render_head(self),
            "system" => return crate::system::render_head(self),
            _ => {}
        }
        a.set_show_add_board(false);
        a.set_show_sync_all(false);
        a.set_stage_chip("".into());
        a.set_show_follow_all(false);
        a.set_show_control(false);
        let snap = &self.lt.snap;
        let names = labels(&snap.devices);
        let builtin = self.core.host.status().mode != crate::engine_host::EngineMode::External;
        match self.lt.device(&self.selected) {
            None => {
                let list: Vec<_> = snap.devices.iter().filter(|x| x.managed).collect();
                let hands_off: Vec<_> = snap.devices.iter().filter(|x| !x.managed).collect();
                let custom = list.iter().filter(|x| snap.overrides.contains_key(&x.id)).count();
                let demo = list.iter().any(|x| x.virtual_device);
                a.set_stage_title("All devices".into());
                let mut sub = if demo {
                    if builtin {
                        "These are demo devices. Yours replace them as soon as the hardware engine finds them.".to_string()
                    } else {
                        "These are demo devices. Connect OpenRGB to light up your own.".to_string()
                    }
                } else if list.is_empty() {
                    String::new()
                } else if custom > 0 {
                    format!(
                        "Effects here apply to every device except the {} with {} own effect.",
                        if custom == 1 { "one".to_string() } else { custom.to_string() },
                        if custom == 1 { "its" } else { "their" }
                    )
                } else {
                    format!("One effect across all {} devices, in sync.", list.len())
                };
                if !hands_off.is_empty() && !demo {
                    let who: Vec<&str> = hands_off.iter().map(|x| names[&x.id].as_str()).collect();
                    sub += &format!(
                        " {} {} left to {}.",
                        who.join(" and "),
                        if hands_off.len() == 1 { "is" } else { "are" },
                        vendor_app(hands_off[0]).unwrap_or("its own app")
                    );
                }
                a.set_stage_sub(sub.trim().into());
                let boardless = !list.iter().any(|x| !x.virtual_device && matches!(x.kind, lumora_core::DeviceKind::Ram | lumora_core::DeviceKind::Motherboard));
                a.set_show_add_board(self.core.host.full_access() == crate::engine_host::FullAccess::Off && boardless);
                a.set_show_sync_all(custom > 0);
            }
            Some(d) => {
                a.set_stage_title(names[&d.id].clone().into());
                let mut bits = vec![d.vendor.clone(), format!("{} LED{}", d.led_count, if d.led_count == 1 { "" } else { "s" })];
                if d.zones.len() > 1 {
                    bits.push(format!("{} zones", d.zones.len()));
                }
                bits.retain(|b| !b.is_empty());
                a.set_stage_sub(if d.controllable {
                    bits.join(", ").into()
                } else {
                    "OpenRGB has no direct mode for this device, so Lumora can\u{2019}t animate it.".into()
                });
                let custom = snap.overrides.contains_key(&d.id);
                if d.managed {
                    a.set_stage_chip(if custom { "Own effect" } else { "Following all devices" }.into());
                    a.set_show_follow_all(custom);
                }
                a.set_show_control(!d.virtual_device);
                a.set_control_checked(d.managed);
            }
        }
    }

    pub fn render_inspector(&self) {
        let ui = self.ui();
        let a = ui.global::<App>();
        let cfg = self.lt.config(&self.selected);
        let e = self.lt.effect(&cfg.effect);
        a.set_effect(cfg.effect.clone().into());
        a.set_effect_name(e.name.into());
        a.set_effect_desc(e.description.into());
        a.set_show_colors(e.max_colors > 0);
        a.set_colors(chips(&cfg.colors));
        a.set_can_add_color(cfg.colors.len() < e.max_colors as usize);
        a.set_color_hint(
            if e.min_colors == e.max_colors {
                if e.max_colors == 1 { String::new() } else { format!("{} colors", e.max_colors) }
            } else {
                format!("up to {}", e.max_colors)
            }
            .into(),
        );
        a.set_show_palettes(e.max_colors >= 2);
        a.set_show_speed(e.uses_speed);
        a.set_speed(cfg.speed as f32);
        a.set_show_size(e.uses_size);
        a.set_size_label(if e.size_label.is_empty() { "Size" } else { e.size_label }.into());
        a.set_size(cfg.size as f32);
        a.set_show_direction(e.uses_direction);
        a.set_ripple(e.id == "ripple");
        let dir = serde_json::to_value(cfg.direction).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        a.set_direction(if e.id == "ripple" && dir != "in" { "out".into() } else { dir.into() });
        a.set_show_temp(e.uses_temperature);
        a.set_temp_source(if cfg.temp_source.is_empty() { "liquid".into() } else { cfg.temp_source.clone().into() });
        a.set_temp_low(cfg.temp_low as f32);
        a.set_temp_high(cfg.temp_high as f32);
        self.render_temp_now();
        a.set_brightness(self.lt.snap.brightness as f32);
    }

    pub fn render_temp_now(&self) {
        let ui = self.ui();
        let a = ui.global::<App>();
        let cfg = self.lt.config(&self.selected);
        let source = if cfg.temp_source.is_empty() { "liquid".to_string() } else { cfg.temp_source.clone() };
        let v = lumora_core::temps::get(&source);
        a.set_temp_needs_sensor(v.is_none() && source == "cpu");
        a.set_temp_now(
            match v {
                Some(v) => format!("Now {v:.1} °C"),
                None if source == "cpu" => lumora_core::temps::cpu::status().message,
                None if source == "liquid" => "No liquid reading yet. Let Lumora run your cooler (in the Cooling section) to use it.".into(),
                None => "No GPU reading. This works with NVIDIA graphics cards.".into(),
            }
            .into(),
        );
    }

    pub fn render_connection(&self) {
        let ui = self.ui();
        let a = ui.global::<App>();
        let c = &self.lt.snap.connection;
        let e = self.core.host.status();
        let builtin = e.mode != crate::engine_host::EngineMode::External;
        let status = format!("{:?}", c.status).to_lowercase();
        let demo = self.lt.snap.devices.iter().any(|d| d.virtual_device);
        let n = self.lt.snap.devices.iter().filter(|d| !d.virtual_device).count();
        let (mut title, mut detail);
        if builtin {
            title = match status.as_str() {
                "connected" => "Hardware engine running",
                _ => "Starting hardware engine…",
            }
            .to_string();
            detail = if status == "connected" {
                if n > 0 { c.message.clone() } else { "Looking for devices…".into() }
            } else {
                "This can take up to a minute".into()
            };
            if status == "offline" && !c.message.is_empty() && !c.message.contains("isn't running") {
                title = "Can\u{2019}t reach the hardware engine".into();
                detail = c.message.clone();
            }
            if let Some(p) = &e.problem {
                title = "Hardware engine stopped".into();
                detail = p.clone();
            }
        } else {
            title = match status.as_str() {
                "connected" => "OpenRGB connected",
                "connecting" => "Looking for OpenRGB…",
                _ if demo => "Showing demo devices",
                _ => "OpenRGB offline",
            }
            .into();
            detail = match status.as_str() {
                "connected" => c.message.clone(),
                "offline" => "Start OpenRGB to connect".into(),
                _ => c.server.clone(),
            };
        }
        a.set_conn_status(status.clone().into());
        a.set_conn_title(title.into());
        a.set_conn_detail(detail.into());
        let stuck = status == "connected" && c.message.contains("not responding");
        a.set_conn_action(if stuck { "Details" } else if status == "connected" || builtin { "" } else { "Set up" }.into());
    }

    pub fn render_profiles(&self) {
        let ui = self.ui();
        let a = ui.global::<App>();
        let active = self.core.active_profile.lock().unwrap().clone();
        let profiles = self.core.profiles.lock().unwrap().clone();
        a.set_active_profile(active.clone().unwrap_or_default().into());
        a.set_profile_modified(self.profile_modified);
        a.set_profile_name(
            match &active {
                Some(n) => format!("{n}{}", if self.profile_modified { " (edited)" } else { "" }),
                None => "Unsaved".into(),
            }
            .into(),
        );
        let rows: Vec<ProfileRow> = profiles
            .iter()
            .map(|p| ProfileRow {
                name: p.name.clone().into(),
                swatch: swatch(&p.global.colors),
                active: active.as_deref() == Some(p.name.as_str()),
            })
            .collect();
        a.set_profiles(ModelRc::new(VecModel::from(rows)));
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        let ui = self.ui();
        ui.global::<App>().set_toast(SharedString::from(text.into()));
        let w = self.ui.clone();
        self.toast_timer.start(TimerMode::SingleShot, Duration::from_millis(2200), move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<App>().set_toast("".into());
            }
        });
    }

    // ---- Navigation ---------------------------------------------------------------

    pub fn select(&mut self, id: &str, from_history: bool) {
        if !from_history && self.selected != id {
            let prev = std::mem::take(&mut self.selected);
            self.back.push(prev);
            if self.back.len() > 50 {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        let leaving_system = self.selected.starts_with("sys:") && !id.starts_with("sys:");
        self.selected = id.to_string();
        if leaving_system {
            crate::system::leave(self);
        }
        crate::remember_selection(id);
        self.close_picker();
        self.render_nav();
        self.render_stage();
        if self.page() == "lighting" {
            self.render_inspector();
        }
    }

    pub fn go_back(&mut self) {
        if crate::dialogs::close_top(self) {
            return;
        }
        if let Some(id) = self.back.pop() {
            let cur = self.selected.clone();
            self.forward.push(cur);
            self.select(&id, true);
        }
    }

    pub fn go_forward(&mut self) {
        if let Some(id) = self.forward.pop() {
            let cur = self.selected.clone();
            self.back.push(cur);
            self.select(&id, true);
        }
    }

    // ---- Lighting edits -------------------------------------------------------------

    pub fn apply_config(&mut self, cfg: EffectConfig, rerender: bool) {
        let dev = if self.selected.is_empty() || self.lt.device(&self.selected).is_none() { None } else { Some(self.selected.clone()) };
        match &dev {
            Some(d) => {
                self.lt.snap.overrides.insert(d.clone(), cfg.clone());
            }
            None => self.lt.snap.global = cfg.clone(),
        }
        self.core.set_effect(dev.as_deref(), cfg);
        self.mark_modified();
        if rerender {
            self.render_inspector();
            self.render_head();
            self.render_nav();
            self.render_tiles();
        }
    }

    pub fn mark_modified(&mut self) {
        if self.core.active_profile.lock().unwrap().is_some() && !self.profile_modified {
            self.profile_modified = true;
            self.render_profiles();
        }
    }

    pub fn select_effect(&mut self, id: &str) {
        let cfg = self.lt.config(&self.selected);
        let e = self.lt.effect(id);
        let own = ["fire", "temperature"].contains(&id) && cfg.effect != id;
        let keep: Vec<Rgb> = if !cfg.colors.is_empty() && !own { cfg.colors.clone() } else { e.default_colors.clone() };
        self.apply_config(EffectConfig { effect: id.into(), colors: colors_for(&e, &keep), ..cfg }, true);
    }

    pub fn palette(&mut self, name: &str) {
        let Some((_, cols)) = PALETTES.iter().find(|(n, _)| *n == name) else { return };
        let cfg = self.lt.config(&self.selected);
        let e = self.lt.effect(&cfg.effect);
        let cols: Vec<Rgb> = cols.iter().filter_map(|h| Rgb::from_hex(h)).collect();
        self.apply_config(EffectConfig { colors: colors_for(&e, &cols), ..cfg }, true);
    }

    pub fn add_color(&mut self) {
        let cfg = self.lt.config(&self.selected);
        let next = PALETTES
            .iter()
            .flat_map(|(_, c)| c.iter())
            .filter_map(|h| Rgb::from_hex(h))
            .find(|c| !cfg.colors.contains(c))
            .unwrap_or(Rgb::WHITE);
        let mut colors = cfg.colors.clone();
        colors.push(next);
        let i = colors.len() - 1;
        self.apply_config(EffectConfig { colors, ..cfg }, true);
        // Open the picker on the new color, under the color row.
        let ui = self.ui();
        let x = 18.0 + i as f32 * 48.0 + ui.window().size().to_logical(ui.window().scale_factor()).width - 316.0;
        self.open_picker(PickerTarget::EffectColor(i), next, x, 200.0, true);
    }

    // ---- Color picker -------------------------------------------------------------

    pub fn open_picker(&mut self, target: PickerTarget, initial: Rgb, x: f32, y: f32, can_remove: bool) {
        let (h, s, v) = to_hsv(initial);
        let ui = self.ui();
        let a = ui.global::<App>();
        a.set_picker_h(h);
        a.set_picker_s(s);
        a.set_picker_v(v);
        a.set_picker_hex(initial.to_hex().into());
        a.set_picker_x(x);
        a.set_picker_y(y);
        a.set_picker_can_remove(can_remove);
        a.set_recent_colors(ModelRc::new(VecModel::from(recent().into_iter().map(rgb_color).collect::<Vec<_>>())));
        a.set_picker_open(true);
        self.picker = Some(target);
    }

    pub fn close_picker(&mut self) {
        if let Some(target) = self.picker.take() {
            let ui = self.ui();
            let hex = ui.global::<App>().get_picker_hex().to_string();
            if let Some(c) = Rgb::from_hex(&hex) {
                remember_recent(c);
            }
            ui.global::<App>().set_picker_open(false);
            match target {
                PickerTarget::Accent => crate::settings::save_accent(self),
                PickerTarget::Cooler(what) => crate::cooling::picker_closed(self, &what),
                PickerTarget::EffectColor(_) => {}
            }
        }
    }

    pub fn picker_color(&mut self, c: Rgb, from_field: bool) {
        let ui = self.ui();
        let a = ui.global::<App>();
        if !from_field {
            let (h, s, v) = to_hsv(c);
            a.set_picker_h(h);
            a.set_picker_s(s);
            a.set_picker_v(v);
        }
        a.set_picker_hex(c.to_hex().into());
        match self.picker.clone() {
            Some(PickerTarget::EffectColor(i)) => {
                let mut cfg = self.lt.config(&self.selected);
                if i < cfg.colors.len() {
                    cfg.colors[i] = c;
                } else {
                    cfg.colors.push(c);
                }
                a.set_colors(chips(&cfg.colors));
                self.apply_config(cfg, false);
            }
            Some(PickerTarget::Accent) => crate::settings::accent_picked(self, c),
            Some(PickerTarget::Cooler(what)) => crate::cooling::color_picked(self, &what, c),
            None => {}
        }
    }

    pub fn picker_remove(&mut self) {
        if let Some(PickerTarget::EffectColor(i)) = self.picker.clone() {
            self.picker = None;
            self.ui().global::<App>().set_picker_open(false);
            let mut cfg = self.lt.config(&self.selected);
            if i < cfg.colors.len() {
                cfg.colors.remove(i);
            }
            self.apply_config(cfg, true);
        }
    }

    // ---- Timers ---------------------------------------------------------------------

    pub fn start_timers(&mut self) {
        let fps = self.core.settings().fps.clamp(10, 60);
        let frames = self.frames.clone();
        let w = self.ui.clone();
        self.frame_timer.start(TimerMode::Repeated, Duration::from_millis(1000 / fps as u64), move || {
            let fresh: HashMap<String, Vec<u8>> = std::mem::take(&mut *frames.lock().unwrap());
            if fresh.is_empty() {
                return;
            }
            with(|c| {
                if !c.window_visible || c.minimized {
                    c.lt.last.extend(fresh);
                    return;
                }
                let drew = fresh.keys().any(|k| c.lt.shown.contains(k));
                c.lt.last.extend(fresh);
                if drew && c.page() == "lighting" {
                    if let Some(ui) = w.upgrade() {
                        let t0 = Instant::now();
                        c.lt.redraw(&ui);
                        prof(0, t0);
                    }
                }
            });
        });
        self.tile_timer.start(TimerMode::Repeated, Duration::from_millis(33), || {
            with(|c| {
                if !c.window_visible || c.minimized || c.page() != "lighting" {
                    return;
                }
                let now = Instant::now();
                let dt = now.duration_since(c.last_tile).as_secs_f32().min(0.1);
                c.last_tile = now;
                let t = c.started.elapsed().as_secs_f32();
                let t0 = Instant::now();
                c.lt.animate_tiles(t, dt);
                prof(1, t0);
            });
        });
        self.ambient_timer.start(TimerMode::Repeated, Duration::from_millis(500), || {
            with(|c| {
                if !c.window_visible {
                    return;
                }
                c.update_ambient();
                c.render_nav_glows();
                if c.page() == "lighting" {
                    c.render_temp_now();
                }
            });
        });
    }

    fn update_ambient(&mut self) {
        let ids: Vec<String> = if self.lt.device(&self.selected).is_some() { vec![self.selected.clone()] } else { self.lt.shown.clone() };
        let Some((tint, vivid)) = self.lt.ambient(&ids) else { return };
        let ui = self.ui();
        ui.global::<Theme>().set_ambient(tint);
        self.render_stage_bg(false);
        let s = self.core.settings();
        if s.accent_follows_lighting {
            if let Some(v) = vivid {
                let next = [v.red() as f32, v.green() as f32, v.blue() as f32];
                let f = match self.followed {
                    Some(p) => [p[0] + (next[0] - p[0]) * 0.5, p[1] + (next[1] - p[1]) * 0.5, p[2] + (next[2] - p[2]) * 0.5],
                    None => next,
                };
                self.followed = Some(f);
                ui.global::<Theme>().set_accent(slint::Color::from_rgb_u8(f[0] as u8, f[1] as u8, f[2] as u8));
            }
        }
    }

    /// Draws the stage's background: its color, rounded corners and the
    /// soft glow in the lighting's color. Only redrawn when the size or the
    /// colors change noticeably.
    pub fn render_stage_bg(&mut self, force: bool) {
        let ui = self.ui();
        let t = ui.global::<Theme>();
        let (w, h) = self.stage_bg.0;
        if w < 1.0 || h < 1.0 {
            return;
        }
        let px = |c: slint::Color| [c.red(), c.green(), c.blue()];
        let (stage, amb, bg) = (px(t.get_stage()), px(t.get_ambient()), px(t.get_bg()));
        let key = [stage[0], stage[1], stage[2], amb[0], amb[1], amb[2], bg[0], bg[1], bg[2]];
        if !force {
            if let Some(old) = self.stage_bg.1 {
                let diff: i32 = old.iter().zip(&key).map(|(a, b)| (*a as i32 - *b as i32).abs()).sum();
                if diff < 10 {
                    return;
                }
            }
        }
        self.stage_bg.1 = Some(key);
        let k = ui.window().scale_factor();
        ui.global::<App>().set_stage_bg(crate::render::stage_background((w * k) as u32, (h * k) as u32, 18.0 * k, stage, amb, bg));
    }

    fn render_nav_glows(&mut self) {
        let ui = self.ui();
        let nav = ui.global::<App>().get_nav();
        for i in 0..nav.row_count() {
            let Some(mut row) = nav.row_data(i) else { continue };
            if row.kind != "item" {
                continue;
            }
            if let Some(c) = self.lt.last.get(row.id.as_str()).and_then(|c| lighting::average(c)) {
                if !row.has_glow || row.glow != c {
                    row.has_glow = true;
                    row.glow = c;
                    nav.set_row_data(i, row);
                }
            }
        }
    }
}

/// A small swatch image for a profile's colors.
pub fn swatch(colors: &[Rgb]) -> slint::Image {
    art(colors, 36, 8.0)
}

/// A rounded square of `n` pixels with the colors running across it
/// diagonally (a rainbow when there are none).
pub fn art(colors: &[Rgb], n: u32, corner: f32) -> slint::Image {
    let n = n.clamp(8, 512);
    let cols: Vec<Rgb> = if colors.is_empty() {
        ["#ff2d55", "#ffd400", "#00ff85", "#00d4ff", "#7c5cff"].iter().filter_map(|h| Rgb::from_hex(h)).collect()
    } else {
        colors.to_vec()
    };
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(n, n);
    let r = n as f32 / 2.0;
    for (i, p) in buf.make_mut_slice().iter_mut().enumerate() {
        let x = (i as u32 % n) as f32 + 0.5;
        let y = (i as u32 / n) as f32 + 0.5;
        // Rounded square, diagonal gradient.
        let cx = x.clamp(corner, n as f32 - corner);
        let cy = y.clamp(corner, n as f32 - corner);
        let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        let a = (corner - d + 0.5).clamp(0.0, 1.0);
        let t = ((x + y) / (2.0 * n as f32)).clamp(0.0, 1.0) * (cols.len() - 1).max(1) as f32;
        let k = (t.floor() as usize).min(cols.len() - 1);
        let c = if cols.len() == 1 { cols[0] } else { cols[k].lerp(cols[(k + 1).min(cols.len() - 1)], t - k as f32) };
        let _ = r;
        *p = slint::Rgba8Pixel { r: c.r, g: c.g, b: c.b, a: (a * 255.0) as u8 };
    }
    slint::Image::from_rgba8(buf)
}

pub fn to_hsv(c: Rgb) -> (f32, f32, f32) {
    let (r, g, b) = (c.r as f32 / 255.0, c.g as f32 / 255.0, c.b as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let mut h = 0.0;
    if d > 0.0 {
        h = if max == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        };
    }
    ((h * 60.0 + 360.0) % 360.0, if max > 0.0 { d / max } else { 0.0 }, max)
}

pub fn from_hsv(h: f32, s: f32, v: f32) -> Rgb {
    Rgb::from_hsv(h, s, v)
}

fn recent_path() -> std::path::PathBuf {
    crate::core::config_dir().join("native-recent-colors.json")
}

pub fn recent() -> Vec<Rgb> {
    std::fs::read_to_string(recent_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<Rgb>>(&s).ok())
        .unwrap_or_default()
}

fn remember_recent(c: Rgb) {
    let mut list = recent();
    list.retain(|x| *x != c);
    list.insert(0, c);
    list.truncate(8);
    if let Ok(s) = serde_json::to_string(&list) {
        let _ = std::fs::write(recent_path(), s);
    }
}

/// Time spent drawing, printed every 5 s with LUMORA_NATIVE_PROFILE set.
fn prof(slot: usize, t0: Instant) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ACC: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if std::env::var_os("LUMORA_NATIVE_PROFILE").is_none() {
        return;
    }
    ACC[slot].fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
    let mut last = LAST.lock().unwrap();
    let l = last.get_or_insert_with(Instant::now);
    if l.elapsed() > Duration::from_secs(5) {
        eprintln!("profile: stage {} ms, tiles {} ms per 5 s", ACC[0].swap(0, Ordering::Relaxed) / 1000, ACC[1].swap(0, Ordering::Relaxed) / 1000);
        *l = Instant::now();
    }
}
