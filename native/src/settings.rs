//! The settings sheet, the theme and the accent.

use lumora_core::Rgb;
use slint::ComponentHandle;

use crate::ctl::Ctl;
use crate::{AppWindow, Theme};

pub fn install(_ui: &AppWindow) {}

pub fn open(_c: &mut Ctl) {}

pub fn accent_picked(_c: &mut Ctl, _col: Rgb) {}

pub fn picker_closed(_c: &mut Ctl) {}

/// Theme tokens, as in the original stylesheet.
pub fn apply_theme(c: &Ctl) {
    let s = c.core.settings();
    let ui = c.ui();
    let t = ui.global::<Theme>();
    let hex = |v: u32| slint::Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8);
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
        // No blur behind the window natively: a deep tinted glass instead.
        t.set_bg(hex(0x161230));
        t.set_surface(argb(0xffffff, 0.045));
        t.set_raised(argb(0xffffff, 0.08));
        t.set_hover(argb(0xffffff, 0.1));
        t.set_line(argb(0xffffff, 0.1));
        t.set_line_soft(argb(0xffffff, 0.06));
        t.set_stage(argb(0x06060c, 0.55));
        t.set_stage_line(argb(0xffffff, 0.08));
    }
    if !s.accent_follows_lighting {
        t.set_accent(slint::Color::from_rgb_u8(s.accent.r, s.accent.g, s.accent.b));
    }
}
