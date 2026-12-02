//! The System pages, the monitor and the overlay.

use std::sync::Arc;

use crate::core::Core;
use crate::ctl::Ctl;
use crate::{AppWindow, NavRow};

pub fn install(_ui: &AppWindow) {}
pub fn nav_rows(_c: &Ctl) -> Vec<NavRow> {
    Vec::new()
}
pub fn render_page(_c: &mut Ctl) {}
pub fn render_head(_c: &Ctl) {}
pub fn leave(_c: &mut Ctl) {}
pub fn start_monitor(_ui: &AppWindow, core: Arc<Core>) {
    let c1 = core.clone();
    let c2 = core.clone();
    core.monitor.start(crate::monitor::Hooks {
        settings: Box::new(move || Some(c1.settings())),
        coolers: Box::new(move || c2.cooling.views()),
        notify: Box::new(|t, b| crate::platform::notify(t, b)),
        tray_icon: Box::new(|x| crate::platform::set_tray_icon(x)),
        system: Box::new(|_e| {}),
        processes: Box::new(|_rows| {}),
    });
}
pub fn toggle_overlay(_c: &mut Ctl, _show: Option<bool>) {}
pub fn overlay_shown() -> bool {
    false
}
pub fn overlay_close_all() {}
pub fn lock_overlay(_c: &mut Ctl, _on: bool) {}
pub fn units_changed(_c: &mut Ctl) {}
pub fn helper_ready(_c: &mut Ctl) {}
