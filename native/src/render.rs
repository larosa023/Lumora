//! Draws devices as glowing objects: keycaps for keyboards, a light bar for
//! RAM, rings for fans and pumps, an outline for mice. A port of the original
//! app's `render.js`, drawn with tiny-skia into a pixel buffer.
//!
//! Each layout works in its own unit space; the view scales it to fit. The
//! body (which never changes) is drawn once per size and reused every frame.

use lumora_core::device::{ZoneInfo, ZoneKind};
use lumora_core::{DeviceInfo, DeviceKind};
use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, Rect,
    Stroke, Transform,
};

#[derive(Clone, Copy)]
pub struct Palette {
    pub body: [u8; 4],
    pub edge: [u8; 4],
    pub detail: [u8; 4],
    pub contact: [u8; 4],
    pub off: [u8; 4],
}

impl Palette {
    pub fn for_theme(theme: &str) -> Palette {
        let (body, edge, detail, off) = match theme {
            "oled" => (0x0e0e14, 0x22222c, 0x16161d, 0x1e1e27),
            "midnight" => (0x131c33, 0x263456, 0x1a2541, 0x26324f),
            _ => (0x1b1a25, 0x2e2c3d, 0x25232f, 0x2f2d3c),
        };
        let c = |v: u32| [(v >> 16) as u8, (v >> 8) as u8, v as u8, 255];
        Palette {
            body: c(body),
            edge: c(edge),
            detail: c(detail),
            contact: c(0x6b5a2f),
            off: c(off),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Led {
    pub i: usize,
    pub x: f32,
    pub y: f32,
    pub r: f32,
    /// Keycap: a rectangle `w`×`h` from (x, y).
    pub key: Option<(f32, f32)>,
    /// A scroll wheel: a pill.
    pub pill: bool,
}

#[derive(Clone, Debug)]
enum Decor {
    RoundRect { x: f32, y: f32, w: f32, h: f32, r: f32, stroke: f32, fill: Part },
    Ring { cx: f32, cy: f32, radius: f32, hub: bool },
    Contacts { y: f32, count: usize },
    Mouse,
}

#[derive(Clone, Copy, Debug)]
enum Part {
    Body,
    Detail,
}

#[derive(Clone, Debug)]
pub struct Layout {
    pub w: f32,
    pub h: f32,
    pub leds: Vec<Led>,
    decor: Vec<Decor>,
    bar: Option<(f32, f32, f32, f32)>,
}

fn is_ring(name: &str) -> bool {
    let n = name.to_lowercase();
    ["fan", "ring", "pump", "halo", "loop", "circle"].iter().any(|k| n.contains(k))
}

fn ring_leds(z: &ZoneInfo, cx: f32, cy: f32, radius: f32, led_r: f32) -> Vec<Led> {
    (0..z.count)
        .map(|i| {
            let a = -std::f32::consts::FRAC_PI_2 + (i as f32 / z.count as f32) * std::f32::consts::TAU;
            Led { i: z.start + i, x: cx + a.cos() * radius, y: cy + a.sin() * radius, r: led_r, key: None, pill: false }
        })
        .collect()
}

fn strip_leds(z: &ZoneInfo, x0: f32, x1: f32, y: f32, led_r: f32) -> Vec<Led> {
    (0..z.count)
        .map(|i| {
            let t = if z.count > 1 { i as f32 / (z.count - 1) as f32 } else { 0.5 };
            Led { i: z.start + i, x: x0 + (x1 - x0) * t, y, r: led_r, key: None, pill: false }
        })
        .collect()
}

fn keyboard_layout(z: &ZoneInfo) -> Layout {
    let m = z.matrix.as_ref().expect("matrix zone");
    let (gap, pad) = (0.14f32, 0.45f32);
    let mut leds = Vec::new();
    for r in 0..m.height {
        for c in 0..m.width {
            let Some(led) = m.map.get(r * m.width + c).copied().flatten() else { continue };
            let mut span = 1;
            while c + span < m.width && m.map.get(r * m.width + c + span).copied().flatten().is_none() && r * m.width + c + span < m.map.len() {
                span += 1;
            }
            leds.push(Led {
                i: z.start + led,
                x: pad + c as f32 + gap / 2.0,
                y: pad + r as f32 + gap / 2.0,
                r: 0.0,
                key: Some((span as f32 - gap, 1.0 - gap)),
                pill: false,
            });
        }
    }
    let w = m.width as f32 + pad * 2.0;
    let h = m.height as f32 + pad * 2.0;
    Layout {
        w,
        h,
        leds,
        decor: vec![Decor::RoundRect { x: 0.0, y: 0.0, w, h, r: 0.5, stroke: 0.04, fill: Part::Body }],
        bar: None,
    }
}

fn ram_layout(dev: &DeviceInfo) -> Layout {
    let (w, h) = (13.3f32, 3.4f32);
    let leds = dev.zones.iter().flat_map(|z| strip_leds(z, 0.7, w - 0.7, 0.55, 0.32)).collect();
    let mut decor = vec![Decor::RoundRect { x: 0.0, y: 0.0, w, h: h - 0.35, r: 0.2, stroke: 0.05, fill: Part::Body }];
    for k in 0..8 {
        decor.push(Decor::RoundRect { x: 0.6 + k as f32 * 1.53, y: 1.35, w: 1.2, h: 1.2, r: 0.08, stroke: 0.0, fill: Part::Detail });
    }
    decor.push(Decor::Contacts { y: h - 0.3, count: 40 });
    Layout { w, h, leds, decor, bar: Some((0.25, 0.1, w - 0.5, 0.9)) }
}

fn gpu_layout(dev: &DeviceInfo) -> Layout {
    let (w, h) = (16f32, 5.4f32);
    let leds = dev
        .zones
        .iter()
        .enumerate()
        .flat_map(|(zi, z)| strip_leds(z, 1.0, w - 1.0, 0.55 + zi as f32 * 0.5, 0.3))
        .collect();
    let mut decor = vec![Decor::RoundRect { x: 0.0, y: 0.0, w, h, r: 0.45, stroke: 0.05, fill: Part::Body }];
    for cx in [4.2, 11.8] {
        decor.push(Decor::Ring { cx, cy: 3.1, radius: 1.75, hub: true });
    }
    Layout { w, h, leds, decor, bar: Some((0.5, 0.15, w - 1.0, 0.8)) }
}

fn mouse_layout(dev: &DeviceInfo) -> Layout {
    let (w, h) = (6f32, 9.6f32);
    let outline = |t: f32| {
        let a = std::f32::consts::FRAC_PI_2 + t * std::f32::consts::TAU;
        let (rx, ry) = (3.15f32, 4.85f32);
        let k = if a.sin() > 0.0 { 0.95 } else { 1.0 };
        (3.0 + a.cos() * rx, 4.8 + a.sin() * ry * k)
    };
    let mut leds = Vec::new();
    let mut other = 0;
    for z in &dev.zones {
        if z.count == 1 {
            let name = z.name.to_lowercase();
            let wheel = name.contains("scroll") || name.contains("wheel");
            let (x, y) = if wheel {
                (3.0, 2.1)
            } else if name.contains("logo") {
                (3.0, 6.6)
            } else {
                other += 1;
                (3.0, 4.2 + (other - 1) as f32 * 0.9)
            };
            leds.push(Led { i: z.start, x, y, r: if wheel { 0.42 } else { 0.6 }, key: None, pill: wheel });
        } else {
            for i in 0..z.count {
                let (x, y) = outline((i as f32 + 0.5) / z.count as f32);
                leds.push(Led { i: z.start + i, x, y, r: 0.28, key: None, pill: false });
            }
        }
    }
    Layout { w, h, leds, decor: vec![Decor::Mouse], bar: None }
}

fn generic_layout(dev: &DeviceInfo) -> Layout {
    let rings: Vec<&ZoneInfo> = dev
        .zones
        .iter()
        .filter(|z| z.kind != ZoneKind::Matrix && z.count >= 6 && (is_ring(&z.name) || dev.kind == DeviceKind::Cooler))
        .collect();
    let rest: Vec<&ZoneInfo> = dev.zones.iter().filter(|z| !rings.iter().any(|r| std::ptr::eq(*r, *z))).collect();
    let mut leds = Vec::new();
    let mut decor = Vec::new();
    let (mut w, mut y) = (0f32, 0f32);
    if !rings.is_empty() {
        let big_r = 2.4f32;
        let mut x = 0f32;
        for z in &rings {
            let pump = z.name.to_lowercase().contains("pump");
            let r = if z.count >= 14 && pump { big_r * 0.8 } else { big_r };
            let (cx, cy) = (x + big_r * 1.25, big_r * 1.25);
            decor.push(Decor::Ring { cx, cy, radius: r, hub: !pump });
            let led_r = 0.36f32.min((r * std::f32::consts::PI) / z.count as f32 * 0.55);
            leds.extend(ring_leds(z, cx, cy, r, led_r));
            x += big_r * 2.6;
        }
        w = x;
        y = big_r * 2.6;
    }
    let longest = rest.iter().map(|z| z.count as f32 * 0.9).fold(10f32, f32::max);
    w = w.max(longest.min(26.0));
    for z in &rest {
        if z.kind == ZoneKind::Matrix && z.matrix.is_some() {
            let sub = keyboard_layout(z);
            let s = (w / sub.w).min(1.0);
            for l in sub.leds {
                let key = l.key.map(|(kw, kh)| (kw * s, kh * s));
                leds.push(Led { x: l.x * s, y: y + l.y * s, key, ..l });
            }
            y += sub.h * s + 0.6;
        } else if z.count == 1 {
            leds.push(Led { i: z.start, x: w / 2.0, y: y + 0.8, r: 0.6, key: None, pill: false });
            y += 1.8;
        } else {
            let (x0, x1) = (0.6, w - 0.6);
            let yy = y + 0.6;
            decor.push(Decor::RoundRect { x: x0 - 0.5, y: yy - 0.5, w: x1 - x0 + 1.0, h: 1.0, r: 0.5, stroke: 0.0, fill: Part::Body });
            let led_r = 0.32f32.min(((x1 - x0) / z.count.max(1) as f32) * 0.4);
            leds.extend(strip_leds(z, x0, x1, yy, led_r));
            y += 1.6;
        }
    }
    Layout { w: w.max(1.0), h: y.max(1.0), leds, decor, bar: None }
}

pub fn layout_for(dev: &DeviceInfo) -> Layout {
    let matrix = dev.zones.iter().find(|z| z.kind == ZoneKind::Matrix && z.matrix.is_some());
    if let (Some(m), 1) = (matrix, dev.zones.len()) {
        return keyboard_layout(m);
    }
    match dev.kind {
        DeviceKind::Ram => ram_layout(dev),
        DeviceKind::Gpu if dev.zones.iter().all(|z| z.kind != ZoneKind::Matrix && !is_ring(&z.name)) => gpu_layout(dev),
        DeviceKind::Mouse => mouse_layout(dev),
        _ => generic_layout(dev),
    }
}

fn paint(c: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(c[0], c[1], c[2], c[3]);
    p.anti_alias = true;
    p
}

fn round_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let mut pb = PathBuilder::new();
    if r <= 0.0 {
        pb.push_rect(Rect::from_xywh(x, y, w, h)?);
        return pb.finish();
    }
    let k = 0.552_284_8 * r;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn circle(cx: f32, cy: f32, r: f32) -> Option<tiny_skia::Path> {
    PathBuilder::from_circle(cx, cy, r.max(0.01))
}

fn ellipse(cx: f32, cy: f32, rx: f32, ry: f32, rot: f32) -> Option<tiny_skia::Path> {
    let rect = Rect::from_xywh(cx - rx, cy - ry, rx * 2.0, ry * 2.0)?;
    let p = PathBuilder::from_oval(rect)?;
    p.transform(Transform::from_rotate_at(rot.to_degrees(), cx, cy))
}

fn mouse_path() -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    pb.move_to(3.0, 0.2);
    pb.cubic_to(5.4, 0.2, 5.8, 3.0, 5.8, 5.2);
    pb.cubic_to(5.8, 8.0, 4.6, 9.4, 3.0, 9.4);
    pb.cubic_to(1.4, 9.4, 0.2, 8.0, 0.2, 5.2);
    pb.cubic_to(0.2, 3.0, 0.6, 0.2, 3.0, 0.2);
    pb.close();
    pb.finish()
}

/// A device drawn at one size: its fixed body cached, LEDs drawn per frame.
pub struct DeviceView {
    pub layout: Layout,
    width: u32,
    height: u32,
    scale: f32,
    ox: f32,
    oy: f32,
    bloom: f32,
    base: Option<Pixmap>,
    glow: Option<Pixmap>,
    pal: Palette,
    /// The colors last drawn, so an unchanged frame isn't drawn again.
    drawn: Vec<u8>,
    /// Each LED's shape at full size, as (pixel, coverage), made once:
    /// painting these is far quicker than filling the shapes every frame.
    masks: Option<Vec<Vec<(u32, u8)>>>,
}

impl DeviceView {
    pub fn new(dev: &DeviceInfo, width: u32, height: u32, padding: f32, bloom: f32, pal: Palette) -> DeviceView {
        let layout = layout_for(dev);
        let (w, h) = (width.max(1), height.max(1));
        let pw = w as f32 * (1.0 - padding * 2.0);
        let ph = h as f32 * (1.0 - padding * 2.0);
        let scale = (pw / layout.w).min(ph / layout.h).max(0.01);
        let ox = (w as f32 - layout.w * scale) / 2.0;
        let oy = (h as f32 - layout.h * scale) / 2.0;
        DeviceView { layout, width: w, height: h, scale, ox, oy, bloom, base: None, glow: None, pal, drawn: Vec::new(), masks: None }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn transform(&self) -> Transform {
        Transform::from_row(self.scale, 0.0, 0.0, self.scale, self.ox, self.oy)
    }

    fn draw_base(&mut self) -> Pixmap {
        let mut pm = Pixmap::new(self.width, self.height).expect("pixmap");
        let t = self.transform();
        let pal = self.pal;
        for d in &self.layout.decor {
            match *d {
                Decor::RoundRect { x, y, w, h, r, stroke, fill } => {
                    if let Some(p) = round_rect(x, y, w, h, r) {
                        let c = match fill {
                            Part::Body => pal.body,
                            Part::Detail => pal.detail,
                        };
                        pm.fill_path(&p, &paint(c), FillRule::Winding, t, None);
                        if stroke > 0.0 {
                            let s = Stroke { width: stroke, ..Stroke::default() };
                            pm.stroke_path(&p, &paint(pal.edge), &s, t, None);
                        }
                    }
                }
                Decor::Ring { cx, cy, radius, hub } => {
                    if let Some(p) = circle(cx, cy, radius * 1.18) {
                        pm.fill_path(&p, &paint(pal.body), FillRule::Winding, t, None);
                        let s = Stroke { width: radius * 0.03, ..Stroke::default() };
                        pm.stroke_path(&p, &paint(pal.edge), &s, t, None);
                    }
                    if hub {
                        for k in 0..7 {
                            let rot = k as f32 / 7.0 * std::f32::consts::TAU;
                            let (c, s) = (rot.cos(), rot.sin());
                            let bx = cx + c * radius * 0.42;
                            let by = cy + s * radius * 0.42;
                            if let Some(p) = ellipse(bx, by, radius * 0.38, radius * 0.13, rot + 0.5) {
                                pm.fill_path(&p, &paint(pal.detail), FillRule::Winding, t, None);
                            }
                        }
                        if let Some(p) = circle(cx, cy, radius * 0.22) {
                            pm.fill_path(&p, &paint(pal.body), FillRule::Winding, t, None);
                        }
                    }
                }
                Decor::Contacts { y, count } => {
                    let pt = paint(pal.contact);
                    for k in 0..count {
                        if let Some(r) = Rect::from_xywh(0.4 + k as f32 * 0.315, y, 0.2, 0.3) {
                            pm.fill_rect(r, &pt, t, None);
                        }
                    }
                }
                Decor::Mouse => {
                    if let Some(p) = mouse_path() {
                        pm.fill_path(&p, &paint(pal.body), FillRule::Winding, t, None);
                        let s = Stroke { width: 0.06, ..Stroke::default() };
                        pm.stroke_path(&p, &paint(pal.edge), &s, t, None);
                    }
                    let mut pb = PathBuilder::new();
                    pb.move_to(3.0, 0.3);
                    pb.line_to(3.0, 3.4);
                    if let Some(p) = pb.finish() {
                        let s = Stroke { width: 0.07, ..Stroke::default() };
                        pm.stroke_path(&p, &paint(pal.detail), &s, t, None);
                    }
                }
            }
        }
        if let Some((x, y, w, h)) = self.layout.bar {
            if let Some(p) = round_rect(x, y, w, h, h / 2.0) {
                pm.fill_path(&p, &paint(pal.detail), FillRule::Winding, t, None);
            }
        }
        let detail = paint(pal.detail);
        for l in &self.layout.leds {
            if let Some((kw, kh)) = l.key {
                if let Some(p) = round_rect(l.x, l.y, kw, kh, 0.16) {
                    pm.fill_path(&p, &detail, FillRule::Winding, t, None);
                }
            }
        }
        pm
    }

    fn draw_leds(&self, pm: &mut Pixmap, t: Transform, colors: &[u8], key_alpha: f32, glow: bool) {
        for l in &self.layout.leds {
            let c = colors.get(l.i * 3..l.i * 3 + 3).map(|c| [c[0], c[1], c[2]]).unwrap_or([0, 0, 0]);
            let lum = c[0].max(c[1]).max(c[2]);
            if glow && lum <= 2 {
                continue;
            }
            let lit = [c[0], c[1], c[2], 255];
            if let Some((kw, kh)) = l.key {
                if glow {
                    if let Some(r) = Rect::from_xywh(l.x + 0.08, l.y + 0.08, kw - 0.16, kh - 0.16) {
                        pm.fill_rect(r, &paint(lit), t, None);
                    }
                } else if lum > 2 && t.sx * 0.12 < 1.5 {
                    // Corners too small to see: a plain rectangle is far quicker.
                    if let Some(r) = Rect::from_xywh(l.x + 0.08, l.y + 0.08, kw - 0.16, kh - 0.16) {
                        let mut pt = paint(lit);
                        pt.set_color_rgba8(c[0], c[1], c[2], (key_alpha * 255.0) as u8);
                        pm.fill_rect(r, &pt, t, None);
                    }
                } else if lum > 2 {
                    if let Some(p) = round_rect(l.x + 0.08, l.y + 0.08, kw - 0.16, kh - 0.16, 0.12) {
                        let mut pt = paint(lit);
                        pt.set_color_rgba8(c[0], c[1], c[2], (key_alpha * 255.0) as u8);
                        pm.fill_path(&p, &pt, FillRule::Winding, t, None);
                    }
                }
            } else {
                let col = if lum > 2 { lit } else { self.pal.off };
                let path = if l.pill {
                    round_rect(l.x - l.r * 0.6, l.y - l.r * 1.4, l.r * 1.2, l.r * 2.8, l.r * 0.6)
                } else {
                    circle(l.x, l.y, l.r)
                };
                if let Some(p) = path {
                    pm.fill_path(&p, &paint(col), FillRule::Winding, t, None);
                }
            }
        }
    }

    /// Every LED's shape as coverage, drawn once in white.
    fn make_masks(&self) -> Vec<Vec<(u32, u8)>> {
        let t = self.transform();
        let (w, h) = (self.width as i32, self.height as i32);
        let white = paint([255, 255, 255, 255]);
        self.layout
            .leds
            .iter()
            .map(|l| {
                let path = match l.key {
                    Some((kw, kh)) => round_rect(l.x + 0.08, l.y + 0.08, kw - 0.16, kh - 0.16, 0.12),
                    None if l.pill => round_rect(l.x - l.r * 0.6, l.y - l.r * 1.4, l.r * 1.2, l.r * 2.8, l.r * 0.6),
                    None => circle(l.x, l.y, l.r),
                };
                let Some(p) = path.and_then(|p| p.transform(t)) else { return Vec::new() };
                // Only the LED's own little square, not the whole card.
                let b = p.bounds();
                let (x0, y0) = ((b.left().floor() as i32 - 1).max(0), (b.top().floor() as i32 - 1).max(0));
                let (x1, y1) = ((b.right().ceil() as i32 + 1).min(w), (b.bottom().ceil() as i32 + 1).min(h));
                if x1 <= x0 || y1 <= y0 {
                    return Vec::new();
                }
                let Some(mut scratch) = Pixmap::new((x1 - x0) as u32, (y1 - y0) as u32) else { return Vec::new() };
                scratch.fill_path(&p, &white, FillRule::Winding, Transform::from_translate(-x0 as f32, -y0 as f32), None);
                let sw = (x1 - x0) as usize;
                scratch
                    .data()
                    .chunks_exact(4)
                    .enumerate()
                    .filter(|(_, px)| px[3] > 0)
                    .map(|(i, px)| ((((i / sw) as i32 + y0) * w + (i % sw) as i32 + x0) as u32, px[3]))
                    .collect()
            })
            .collect()
    }

    /// The LEDs at full size, through their masks.
    fn paint_leds(&mut self, out: &mut Pixmap, colors: &[u8], key_alpha: f32) {
        if self.masks.is_none() {
            self.masks = Some(self.make_masks());
        }
        let masks = self.masks.as_ref().expect("made above");
        let off = self.pal.off;
        let dst = out.data_mut();
        for (l, mask) in self.layout.leds.iter().zip(masks) {
            let c = colors.get(l.i * 3..l.i * 3 + 3).map(|c| [c[0], c[1], c[2]]).unwrap_or([0, 0, 0]);
            let lum = c[0].max(c[1]).max(c[2]);
            let (rgb, alpha) = if l.key.is_some() {
                if lum <= 2 {
                    continue;
                }
                (c, (key_alpha * 255.0) as u32)
            } else if lum > 2 {
                (c, 255)
            } else {
                ([off[0], off[1], off[2]], off[3] as u32)
            };
            for &(i, cov) in mask {
                let a = cov as u32 * alpha / 255;
                if a == 0 {
                    continue;
                }
                let o = &mut dst[i as usize * 4..i as usize * 4 + 4];
                let inv = 255 - a;
                o[0] = ((rgb[0] as u32 * a + o[0] as u32 * inv) / 255) as u8;
                o[1] = ((rgb[1] as u32 * a + o[1] as u32 * inv) / 255) as u8;
                o[2] = ((rgb[2] as u32 * a + o[2] as u32 * inv) / 255) as u8;
                o[3] = (a + o[3] as u32 * inv / 255).min(255) as u8;
            }
        }
    }

    /// Draw the next frame even if the colors are the same.
    pub fn forget(&mut self) {
        self.drawn.clear();
    }

    /// The frame as an image, or `None` when the colors haven't changed.
    pub fn image_if_changed(&mut self, colors: &[u8]) -> Option<slint::Image> {
        if !self.drawn.is_empty() && self.drawn == colors {
            return None;
        }
        self.drawn.clear();
        self.drawn.extend_from_slice(colors);
        Some(to_image(&self.draw(colors)))
    }

    /// Draws a frame. `colors` is r g b per LED.
    pub fn draw(&mut self, colors: &[u8]) -> Pixmap {
        if self.base.is_none() {
            self.base = Some(self.draw_base());
        }
        // The device body (a copy), then the glow underneath it.
        let mut out = self.base.clone().expect("base");
        // Bloom: draw the LEDs tiny, then stretch them back up (a cheap blur).
        if self.bloom > 0.0 {
            let gw = (self.width / 10).max(1);
            let gh = (self.height / 10).max(1);
            let mut g = self.glow.take().unwrap_or_else(|| Pixmap::new(gw, gh).expect("pixmap"));
            g.fill(Color::TRANSPARENT);
            let k = gw as f32 / self.width as f32;
            let gt = Transform::from_row(self.scale * k, 0.0, 0.0, self.scale * k, self.ox * k, self.oy * k);
            self.draw_leds(&mut g, gt, colors, 1.0, true);
            let spread = self.width as f32 * 0.04;
            add_upscaled(&mut out, &g, 0.9 * self.bloom, spread, true);
            self.glow = Some(g);
        }
        // Keys glow onto the gaps around them: a softer second bloom.
        if self.bloom > 0.0 && self.layout.leds.first().is_some_and(|l| l.key.is_some()) {
            if let Some(g) = &self.glow {
                add_upscaled(&mut out, g, 0.35 * self.bloom, 0.0, false);
            }
        }
        self.paint_leds(&mut out, colors, 0.92);
        out
    }
}

/// Adds `g` stretched over `out` (grown by `spread` px on each side), with
/// bilinear smoothing: the glow. A tight loop, much faster than a general
/// scaled draw, and rows with no light are skipped.
fn add_upscaled(out: &mut Pixmap, g: &Pixmap, opacity: f32, spread: f32, under: bool) {
    let (w, h) = (out.width() as usize, out.height() as usize);
    let (gw, gh) = (g.width() as usize, g.height() as usize);
    if gw == 0 || gh == 0 {
        return;
    }
    let src = g.data();
    let sx = (w as f32 + spread * 2.0) / gw as f32;
    let sy = (h as f32 + spread * 2.0) / gh as f32;
    let lit_row: Vec<bool> = (0..gh).map(|r| src[r * gw * 4..(r + 1) * gw * 4].chunks_exact(4).any(|p| p[3] > 0)).collect();
    // Where each column samples from: (left, right, weight of right).
    let cols: Vec<(usize, usize, u32)> = (0..w)
        .map(|x| {
            let u = ((x as f32 + 0.5 + spread) / sx - 0.5).clamp(0.0, (gw - 1) as f32);
            let x0 = u.floor() as usize;
            (x0, (x0 + 1).min(gw - 1), ((u - x0 as f32) * 256.0) as u32)
        })
        .collect();
    let k = (opacity * 256.0) as u32;
    let dst = out.data_mut();
    for y in 0..h {
        let v = ((y as f32 + 0.5 + spread) / sy - 0.5).clamp(0.0, (gh - 1) as f32);
        let y0 = v.floor() as usize;
        let y1 = (y0 + 1).min(gh - 1);
        if !lit_row[y0] && !lit_row[y1] {
            continue;
        }
        let fy = ((v - y0 as f32) * 256.0) as u32;
        let (r0, r1) = (&src[y0 * gw * 4..], &src[y1 * gw * 4..]);
        let row = &mut dst[y * w * 4..(y + 1) * w * 4];
        for (x, &(x0, x1, fx)) in cols.iter().enumerate() {
            let (a, b, c, d) = (&r0[x0 * 4..x0 * 4 + 4], &r0[x1 * 4..x1 * 4 + 4], &r1[x0 * 4..x0 * 4 + 4], &r1[x1 * 4..x1 * 4 + 4]);
            if a[3] == 0 && b[3] == 0 && c[3] == 0 && d[3] == 0 {
                continue;
            }
            let o = &mut row[x * 4..x * 4 + 4];
            let (wa, wb, wc, wd) = ((256 - fx) * (256 - fy), fx * (256 - fy), (256 - fx) * fy, fx * fy);
            // Under: only where what's already there lets it through.
            let through = if under { 255 - o[3] as u32 } else { 255 };
            if through == 0 {
                continue;
            }
            for ch in 0..4 {
                let v = (a[ch] as u32 * wa + b[ch] as u32 * wb + c[ch] as u32 * wc + d[ch] as u32 * wd) >> 16;
                o[ch] = (o[ch] as u32 + ((v * k >> 8) * through / 255)).min(255) as u8;
            }
            // Keep it valid premultiplied color.
            o[0] = o[0].min(o[3]);
            o[1] = o[1].min(o[3]);
            o[2] = o[2].min(o[3]);
        }
    }
}

/// Converts a premultiplied pixmap to a Slint image.
pub fn to_image(pm: &Pixmap) -> slint::Image {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(pm.width(), pm.height());
    let dst = buf.make_mut_bytes();
    for (d, s) in dst.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
        match s[3] {
            0 => d.copy_from_slice(&[0, 0, 0, 0]),
            255 => d.copy_from_slice(s),
            a => {
                let un = |c: u8| ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8;
                d.copy_from_slice(&[un(s[0]), un(s[1]), un(s[2]), a]);
            }
        }
    }
    slint::Image::from_rgba8(buf)
}

#[cfg(test)]
mod bench {
    use super::*;
    #[test]
    #[ignore]
    fn timing() {
        for d in lumora_core::demo::devices() {
            let mut v = DeviceView::new(&d, 420, 170, 0.12, 0.9, Palette::for_theme("dark"));
            let cols: Vec<u8> = (0..d.led_count * 3).map(|i| (i * 37 % 255) as u8).collect();
            let t = std::time::Instant::now();
            for _ in 0..100 {
                let pm = v.draw(&cols);
                std::hint::black_box(to_image(&pm));
            }
            let all = t.elapsed();
            let t = std::time::Instant::now();
            for _ in 0..100 {
                let mut pm = Pixmap::new(420, 170).unwrap();
                v.draw_leds(&mut pm, v.transform(), &cols, 0.9, false);
            }
            let leds = t.elapsed();
            let t = std::time::Instant::now();
            for _ in 0..100 {
                let pm = Pixmap::new(420, 170).unwrap();
                std::hint::black_box(to_image(&pm));
            }
            println!("{:30} total {:?}/frame, leds {:?}, to_image {:?}", d.name, all / 100, leds / 100, t.elapsed() / 100);
        }
    }
}

/// The stage's background at its real size: rounded, with two soft glows in
/// the ambient color (the same as the original's CSS). Opaque, so showing
/// it is a plain copy.
pub fn stage_background(w: u32, h: u32, radius: f32, stage: [u8; 3], amb: [u8; 3], bg: [u8; 3]) -> slint::Image {
    let (w, h) = (w.clamp(1, 8192), h.clamp(1, 8192));
    let (fw, fh) = (w as f32, h as f32);
    // The glows are soft, so they're worked out on a coarse grid and
    // smoothed up to full size: a few milliseconds instead of a fifth of a
    // second, which kept resizing the window from keeping up.
    const STEP: u32 = 8;
    let (gw, gh) = (w / STEP + 2, h / STEP + 2);
    let (bw, bh) = (fw * 1.4, fh * 1.1);
    let c1 = (fw / 2.0, fh * 0.45 + bh / 2.0);
    let r1 = ((bw / 2.0).powi(2) + (bh / 2.0).powi(2)).sqrt();
    let c2 = (fw / 2.0, fh / 2.0);
    let r2 = ((fw / 2.0).powi(2) + (fh / 2.0).powi(2)).sqrt();
    let glow = |x: f32, y: f32, c: (f32, f32), r: f32, a: f32, end: f32| {
        let t = ((x - c.0).powi(2) + (y - c.1).powi(2)).sqrt() / r;
        if t < end { a * (1.0 - t / end) } else { 0.0 }
    };
    let mut grid = vec![[0f32; 3]; (gw * gh) as usize];
    for gy in 0..gh {
        for gx in 0..gw {
            let (x, y) = ((gx * STEP) as f32 + 0.5, (gy * STEP) as f32 + 0.5);
            let mut px = [stage[0] as f32, stage[1] as f32, stage[2] as f32];
            for a in [glow(x, y, c1, r1, 0.20, 0.60), glow(x, y, c2, r2, 0.07, 0.70)] {
                for k in 0..3 {
                    px[k] += (amb[k] as f32 - px[k]) * a;
                }
            }
            grid[(gy * gw + gx) as usize] = px;
        }
    }
    let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(w, h);
    let out = buf.make_mut_slice();
    let mut row = vec![[0f32; 3]; gw as usize];
    for y in 0..h {
        let (gy, fy) = ((y / STEP) as usize, (y % STEP) as f32 / STEP as f32);
        for gx in 0..gw as usize {
            let (a, b) = (grid[gy * gw as usize + gx], grid[(gy + 1) * gw as usize + gx]);
            row[gx] = [a[0] + (b[0] - a[0]) * fy, a[1] + (b[1] - a[1]) * fy, a[2] + (b[2] - a[2]) * fy];
        }
        let line = &mut out[(y * w) as usize..((y + 1) * w) as usize];
        for (x, d) in line.iter_mut().enumerate() {
            let (gx, fx) = (x / STEP as usize, (x % STEP as usize) as f32 / STEP as f32);
            let (a, b) = (row[gx], row[gx + 1]);
            *d = slint::Rgb8Pixel {
                r: (a[0] + (b[0] - a[0]) * fx + 0.5) as u8,
                g: (a[1] + (b[1] - a[1]) * fx + 0.5) as u8,
                b: (a[2] + (b[2] - a[2]) * fx + 0.5) as u8,
            };
        }
    }
    // Rounded corners: blend the edge pixels into the window color.
    let r = radius.min(fw / 2.0).min(fh / 2.0).max(0.0);
    let ri = r.ceil() as u32;
    for cy in 0..ri.min(h) {
        for cx in 0..ri.min(w) {
            let (dx, dy) = (r - (cx as f32 + 0.5), r - (cy as f32 + 0.5));
            let cover = (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            if cover >= 1.0 {
                continue;
            }
            for (x, y) in [(cx, cy), (w - 1 - cx, cy), (cx, h - 1 - cy), (w - 1 - cx, h - 1 - cy)] {
                let d = &mut out[(y * w + x) as usize];
                let mix = |s: u8, b: u8| (b as f32 + (s as f32 - b as f32) * cover + 0.5) as u8;
                *d = slint::Rgb8Pixel { r: mix(d.r, bg[0]), g: mix(d.g, bg[1]), b: mix(d.b, bg[2]) };
            }
        }
    }
    slint::Image::from_rgb8(buf)
}

