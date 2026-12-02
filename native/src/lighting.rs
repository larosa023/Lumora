//! The lighting side of the window: sidebar, stage, effects and inspector.

use std::collections::HashMap;
use std::rc::Rc;

use lumora_core::effects::{catalog, Effect, Frame};
use lumora_core::device::LedPos;
use lumora_core::{DeviceInfo, DeviceKind, EffectConfig, EffectDescriptor, Rgb, Snapshot};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::render::{to_image, DeviceView, Palette};
use crate::{App, AppWindow, ColorChip, DeviceCard, EffectTile, NavRow, ZoneRow};

pub const GROUPS: &[(DeviceKind, &str)] = &[
    (DeviceKind::Keyboard, "Keyboards"),
    (DeviceKind::Keypad, "Keypads"),
    (DeviceKind::Mouse, "Mice"),
    (DeviceKind::Mousemat, "Mousepads"),
    (DeviceKind::Headset, "Headsets"),
    (DeviceKind::HeadsetStand, "Headset stands"),
    (DeviceKind::Gamepad, "Controllers"),
    (DeviceKind::Ram, "Memory"),
    (DeviceKind::Gpu, "Graphics"),
    (DeviceKind::Cooler, "Cooling"),
    (DeviceKind::Motherboard, "Motherboards"),
    (DeviceKind::LedStrip, "Light strips"),
    (DeviceKind::Case, "Case"),
    (DeviceKind::Light, "Lights"),
    (DeviceKind::Speaker, "Speakers"),
    (DeviceKind::Microphone, "Microphones"),
    (DeviceKind::Storage, "Storage"),
    (DeviceKind::Accessory, "Accessories"),
    (DeviceKind::Other, "Other"),
];

pub const PALETTES: &[(&str, &[&str])] = &[
    ("Neon", &["#7c5cff", "#00d4ff", "#ff3da8"]),
    ("Sunset", &["#ff5a1f", "#ff3d7f", "#7c3dff"]),
    ("Ocean", &["#00ffd5", "#00a2ff", "#3d3dff"]),
    ("Forest", &["#7dff3d", "#00ff85", "#00a37a"]),
    ("Candy", &["#ff7ad9", "#ffd1f0", "#8ae6ff"]),
    ("Ember", &["#ff1e00", "#ff8a00", "#ffe066"]),
    ("Vapor", &["#ff71ce", "#01cdfe", "#b967ff", "#fffb96"]),
    ("Mono", &["#ffffff", "#5c5c70"]),
];

/// Effects that look wrong in arbitrary colors start from their own palette.
const SIGNATURE: &[&str] = &["fire", "temperature"];

pub fn kind_name(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::Motherboard => "motherboard",
        DeviceKind::Ram => "ram",
        DeviceKind::Gpu => "gpu",
        DeviceKind::Cooler => "cooler",
        DeviceKind::LedStrip => "led_strip",
        DeviceKind::Keyboard => "keyboard",
        DeviceKind::Mouse => "mouse",
        DeviceKind::Mousemat => "mousemat",
        DeviceKind::Headset => "headset",
        DeviceKind::HeadsetStand => "headset_stand",
        DeviceKind::Gamepad => "gamepad",
        DeviceKind::Light => "light",
        DeviceKind::Speaker => "speaker",
        DeviceKind::Storage => "storage",
        DeviceKind::Case => "case",
        DeviceKind::Microphone => "microphone",
        DeviceKind::Accessory => "accessory",
        DeviceKind::Keypad => "keypad",
        DeviceKind::Other => "other",
    }
}

pub fn rgb_color(c: Rgb) -> Color {
    Color::from_rgb_u8(c.r, c.g, c.b)
}

pub fn color_rgb(c: Color) -> Rgb {
    Rgb::new(c.red(), c.green(), c.blue())
}

/// Display names, numbered when several devices share one.
pub fn labels(devices: &[DeviceInfo]) -> HashMap<String, String> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for d in devices {
        *count.entry(&d.name).or_default() += 1;
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut out = HashMap::new();
    for d in devices {
        let n = seen.entry(&d.name).or_default();
        *n += 1;
        let numbered = count[d.name.as_str()] > 1 && !d.name.chars().last().is_some_and(|c| c.is_ascii_digit());
        out.insert(d.id.clone(), if numbered { format!("{} {}", d.name, n) } else { d.name.clone() });
    }
    out
}

/// The vendor app that usually owns this device's lighting, if known.
pub fn vendor_app(d: &DeviceInfo) -> Option<&'static str> {
    d.vendor.to_lowercase().contains("nzxt").then_some("NZXT CAM")
}

pub fn colors_for(e: &EffectDescriptor, from: &[Rgb]) -> Vec<Rgb> {
    if e.max_colors == 0 {
        return Vec::new();
    }
    let mut colors: Vec<Rgb> = from.iter().copied().take(e.max_colors as usize).collect();
    if colors.len() < e.min_colors as usize {
        let fill: Vec<Rgb> = e.default_colors.iter().copied().filter(|c| !colors.contains(c)).collect();
        colors.extend(fill);
        colors.truncate((e.min_colors as usize).max(from.len().min(e.max_colors as usize)));
    }
    colors
}

/// The lighting part of the window's state.
pub struct Lighting {
    pub snap: Snapshot,
    pub effects: Vec<EffectDescriptor>,
    /// Live LED colors by device (r g b per LED).
    pub last: HashMap<String, Vec<u8>>,
    views: HashMap<String, (DeviceView, usize)>,
    pub cards: Rc<VecModel<DeviceCard>>,
    pub tiles: Rc<VecModel<EffectTile>>,
    tile_fx: Vec<(Box<dyn Effect>, Vec<Rgb>)>,
    tile_leds: Vec<LedPos>,
    pub stage: (f32, f32),
    pub scale: f32,
    pub palette: Palette,
    pub dirty_frames: bool,
    /// The device ids drawn on the stage right now.
    pub shown: Vec<String>,
    single: Option<(String, DeviceView)>,
}

impl Lighting {
    pub fn new(snap: Snapshot) -> Lighting {
        Lighting {
            snap,
            effects: catalog(),
            last: HashMap::new(),
            views: HashMap::new(),
            cards: Rc::new(VecModel::default()),
            tiles: Rc::new(VecModel::default()),
            tile_fx: Vec::new(),
            tile_leds: (0..28).map(|i| LedPos { x: i as f32 / 27.0, y: 0.5 }).collect(),
            stage: (800.0, 500.0),
            scale: 1.0,
            palette: Palette::for_theme("dark"),
            dirty_frames: true,
            shown: Vec::new(),
            single: None,
        }
    }

    pub fn device(&self, id: &str) -> Option<&DeviceInfo> {
        self.snap.devices.iter().find(|d| d.id == id)
    }

    pub fn effect(&self, id: &str) -> EffectDescriptor {
        self.effects.iter().find(|e| e.id == id).cloned().unwrap_or_else(|| self.effects[0].clone())
    }

    pub fn config(&self, selected: &str) -> EffectConfig {
        if !selected.is_empty() {
            if let Some(c) = self.snap.overrides.get(selected) {
                return c.clone();
            }
        }
        self.snap.global.clone()
    }

    /// The sidebar's device rows.
    pub fn nav_rows(&self) -> Vec<NavRow> {
        let names = labels(&self.snap.devices);
        let mut rows = Vec::new();
        for (kind, title) in GROUPS {
            let items: Vec<&DeviceInfo> = self.snap.devices.iter().filter(|d| d.kind == *kind).collect();
            if items.is_empty() {
                continue;
            }
            rows.push(NavRow { kind: "group".into(), name: (*title).into(), ..Default::default() });
            for d in items {
                let glow = self.last.get(&d.id).and_then(|c| average(c));
                let (badge, muted) = if !d.managed {
                    (vendor_app(d).map(|a| a.trim_start_matches("NZXT ").to_string()).unwrap_or_else(|| "Off".into()), true)
                } else if self.snap.overrides.contains_key(&d.id) {
                    ("Custom".to_string(), false)
                } else {
                    (String::new(), false)
                };
                rows.push(NavRow {
                    kind: "item".into(),
                    id: d.id.clone().into(),
                    name: names[&d.id].clone().into(),
                    icon: kind_name(d.kind).into(),
                    badge: badge.into(),
                    badge_muted: muted,
                    has_glow: glow.is_some(),
                    glow: glow.unwrap_or_default(),
                    unsupported: !d.controllable,
                    ..Default::default()
                });
            }
        }
        rows
    }

    /// Lays out the "All devices" cards for the stage's size.
    pub fn layout_cards(&mut self, ui: &AppWindow) {
        let names = labels(&self.snap.devices);
        let (w, _) = self.stage;
        let avail = (w - 32.0).max(220.0);
        let gap = 10.0f32;
        let cols = ((avail + gap) / (210.0 + gap)).floor().max(1.0) as usize;
        let cw = (avail - gap * (cols as f32 - 1.0)) / cols as f32;
        let row_h = 168.0f32;
        let mut grid: Vec<Vec<bool>> = Vec::new();
        let mut cards = Vec::new();
        let mut place = |span: usize| -> (usize, usize) {
            let span = span.min(cols);
            let mut r = 0;
            loop {
                if grid.len() <= r {
                    grid.push(vec![false; cols]);
                }
                for c in 0..=(cols - span) {
                    if (c..c + span).all(|k| !grid[r][k]) {
                        for k in c..c + span {
                            grid[r][k] = true;
                        }
                        return (r, c);
                    }
                }
                r += 1;
            }
        };
        let mut shown = Vec::new();
        let mut bottom = 0f32;
        for d in &self.snap.devices {
            let wide = matches!(d.kind, DeviceKind::Keyboard | DeviceKind::LedStrip | DeviceKind::Gpu | DeviceKind::Cooler) || d.led_count > 40;
            let span = if wide { 2.min(cols) } else { 1 };
            let (r, c) = place(span);
            let x = c as f32 * (cw + gap);
            let y = r as f32 * (row_h + gap);
            let cw_span = cw * span as f32 + gap * (span as f32 - 1.0);
            bottom = bottom.max(y + row_h);
            let (badge, muted) = if !d.managed {
                (vendor_app(d).map(|a| format!("In {a}")).unwrap_or_else(|| "Not controlled".into()), true)
            } else if d.led_count == 0 {
                ("Set up LEDs".to_string(), false)
            } else if self.snap.overrides.contains_key(&d.id) {
                ("Custom".to_string(), false)
            } else {
                (String::new(), false)
            };
            let pw = ((cw_span) * self.scale) as u32;
            let ph = ((row_h - 34.0) * self.scale) as u32;
            let key = d.id.clone();
            let need_new = self.views.get(&key).is_none_or(|(v, n)| v.size() != (pw.max(1), ph.max(1)) || *n != d.led_count);
            if need_new {
                self.views.insert(key.clone(), (DeviceView::new(d, pw, ph, 0.12, 0.9, self.palette), d.led_count));
            }
            let img = {
                let (v, _) = self.views.get_mut(&key).expect("just made");
                let colors = self.last.get(&key).cloned().unwrap_or_default();
                to_image(&v.draw(&colors))
            };
            shown.push(key);
            cards.push(DeviceCard {
                id: d.id.clone().into(),
                name: names[&d.id].clone().into(),
                image: img,
                x: x,
                y: y,
                w: cw_span,
                h: row_h,
                badge: badge.into(),
                badge_muted: muted,
                hands_off: !d.managed,
            });
        }
        self.views.retain(|k, _| shown.contains(k));
        self.shown = shown;
        self.cards.set_vec(cards);
        ui.global::<App>().set_cards(ModelRc::from(self.cards.clone()));
        ui.global::<App>().set_cards_height(bottom + 8.0);
    }

    /// The single-device view.
    pub fn layout_single(&mut self, ui: &AppWindow, id: &str) {
        let Some(d) = self.device(id).cloned() else { return };
        let (w, h) = self.stage;
        let setup = d.zones.iter().any(|z| z.resizable.is_some()) && d.managed;
        let h = if setup { h - 150.0 } else { h };
        let (pw, ph) = ((w * self.scale) as u32, (h.max(40.0) * self.scale) as u32);
        let stale = self.single.as_ref().is_none_or(|(sid, v)| sid != id || v.size() != (pw.max(1), ph.max(1)));
        if stale {
            self.single = Some((id.to_string(), DeviceView::new(&d, pw, ph, 0.1, 1.0, self.palette)));
        }
        if let Some((_, v)) = &mut self.single {
            v.forget();
        }
        self.shown = vec![id.to_string()];
        self.redraw(ui);
    }

    pub fn drop_views(&mut self) {
        self.views.clear();
        self.single = None;
    }

    /// Redraws the devices on show with their latest colors.
    pub fn redraw(&mut self, ui: &AppWindow) {
        if let Some((id, v)) = &mut self.single {
            if self.shown.first() == Some(id) {
                let colors = self.last.get(id.as_str()).cloned().unwrap_or_default();
                if let Some(img) = v.image_if_changed(&colors) {
                    ui.global::<App>().set_single_image(img);
                }
                return;
            }
        }
        for i in 0..self.cards.row_count() {
            let Some(mut card) = self.cards.row_data(i) else { continue };
            let id = card.id.to_string();
            if let Some((v, _)) = self.views.get_mut(&id) {
                let colors = self.last.get(&id).cloned().unwrap_or_default();
                if let Some(img) = v.image_if_changed(&colors) {
                    card.image = img;
                    self.cards.set_row_data(i, card);
                }
            }
        }
    }

    /// Effect thumbnails for the current config.
    pub fn build_tiles(&mut self, selected: &str) {
        let cfg = self.config(selected);
        let mut tiles = Vec::new();
        self.tile_fx.clear();
        for e in &self.effects {
            let own = SIGNATURE.contains(&e.id) && cfg.effect != e.id;
            let keep: Vec<Rgb> = if !cfg.colors.is_empty() && !own { cfg.colors.clone() } else { e.default_colors.clone() };
            let tcfg = EffectConfig { effect: e.id.into(), colors: colors_for(e, &keep), speed: cfg.speed.max(30), size: 50, ..cfg.clone() };
            self.tile_fx.push((lumora_core::effects::build(&tcfg, 28), vec![Rgb::BLACK; 28]));
            tiles.push(EffectTile { id: e.id.into(), name: e.name.into(), desc: e.description.into(), image: slint::Image::default() });
        }
        if self.tiles.row_count() != tiles.len() {
            self.tiles.set_vec(tiles);
        }
    }

    /// Advances the thumbnails one frame.
    pub fn animate_tiles(&mut self, t: f32, dt: f32) {
        let temp = 32.0 + 14.0 * (0.5 + 0.5 * (t * 0.7).sin());
        let frame = Frame { t, dt, temp: Some(temp) };
        for (i, (fx, out)) in self.tile_fx.iter_mut().enumerate() {
            fx.render(&frame, &self.tile_leds, out);
            let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(28, 1);
            for (p, c) in buf.make_mut_slice().iter_mut().zip(out.iter()) {
                *p = slint::Rgb8Pixel { r: c.r, g: c.g, b: c.b };
            }
            if let Some(mut tile) = self.tiles.row_data(i) {
                tile.image = slint::Image::from_rgb8(buf);
                self.tiles.set_row_data(i, tile);
            }
        }
    }

    /// The average color of what's on show, for the stage tint.
    pub fn ambient(&self, ids: &[String]) -> Option<(Color, Option<Color>)> {
        let (mut r, mut g, mut b, mut n) = (0f32, 0f32, 0f32, 0f32);
        let mut vivid: Option<[u8; 3]> = None;
        let mut best = 0f32;
        for id in ids {
            let Some(cols) = self.last.get(id) else { continue };
            for c in cols.chunks_exact(3) {
                r += c[0] as f32;
                g += c[1] as f32;
                b += c[2] as f32;
                n += 1.0;
                let max = c[0].max(c[1]).max(c[2]) as f32;
                let min = c[0].min(c[1]).min(c[2]) as f32;
                let score = max * (max - min);
                if score > best {
                    best = score;
                    vivid = Some([c[0], c[1], c[2]]);
                }
            }
        }
        if n == 0.0 {
            return None;
        }
        let avg = [r / n, g / n, b / n];
        let peak = avg[0].max(avg[1]).max(avg[2]).max(1.0);
        let k = (255.0 / peak).min(3.0) * 0.9;
        let tint = Color::from_rgb_u8((avg[0] * k).min(255.0) as u8, (avg[1] * k).min(255.0) as u8, (avg[2] * k).min(255.0) as u8);
        let accent = vivid.filter(|_| best > 4000.0).map(|v| {
            let m = v[0].max(v[1]).max(v[2]).max(1) as f32;
            let boost = 230.0 / m;
            Color::from_rgb_u8((v[0] as f32 * boost).min(255.0) as u8, (v[1] as f32 * boost).min(255.0) as u8, (v[2] as f32 * boost).min(255.0) as u8)
        });
        Some((tint, accent))
    }
}

pub fn average(colors: &[u8]) -> Option<Color> {
    let n = colors.len() / 3;
    if n == 0 {
        return None;
    }
    let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
    for c in colors.chunks_exact(3) {
        r += c[0] as u32;
        g += c[1] as u32;
        b += c[2] as u32;
    }
    let n = n as u32;
    Some(Color::from_rgb_u8((r / n) as u8, (g / n) as u8, (b / n) as u8))
}

pub fn chips(colors: &[Rgb]) -> ModelRc<ColorChip> {
    ModelRc::new(VecModel::from(
        colors.iter().map(|c| ColorChip { color: rgb_color(*c), hex: SharedString::from(c.to_hex()) }).collect::<Vec<_>>(),
    ))
}

pub fn zone_rows(d: &DeviceInfo) -> ModelRc<ZoneRow> {
    ModelRc::new(VecModel::from(
        d.zones
            .iter()
            .enumerate()
            .filter_map(|(i, z)| {
                z.resizable.map(|(lo, hi)| ZoneRow {
                    index: i as i32,
                    name: z.name.clone().into(),
                    count: z.count as i32,
                    min: lo as i32,
                    max: hi as i32,
                })
            })
            .collect::<Vec<_>>(),
    ))
}
