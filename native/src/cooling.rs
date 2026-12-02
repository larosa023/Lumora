//! Cooler pages.

use lumora_core::cooling::CoolerView;
use lumora_core::Rgb;

use crate::ctl::Ctl;
use crate::{AppWindow, NavRow};

pub fn install(_ui: &AppWindow) {}
pub fn on_coolers(_c: &mut Ctl, _views: Vec<CoolerView>) {}
pub fn nav_rows(_c: &Ctl) -> Vec<NavRow> {
    Vec::new()
}
pub fn render_page(_c: &mut Ctl) {}
pub fn render_head(_c: &Ctl) {}
pub fn color_picked(_c: &mut Ctl, _what: &str, _col: Rgb) {}
pub fn picker_closed(_c: &mut Ctl, _what: &str) {}
