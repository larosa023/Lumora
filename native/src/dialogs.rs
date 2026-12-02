//! Dialogs: full hardware access, control a device, updates, coolers.

use lumora_core::DeviceInfo;

use crate::ctl::Ctl;
use crate::AppWindow;

pub fn install(_ui: &AppWindow) {}

/// Closes the top dialog, if one is open.
pub fn close_top(_c: &mut Ctl) -> bool {
    false
}

pub fn open_full_access(_c: &mut Ctl) {}

pub fn ask_control(c: &mut Ctl, d: &DeviceInfo) {
    set_control(c, d, true);
}

pub fn set_control(c: &mut Ctl, d: &DeviceInfo, on: bool) {
    match c.core.set_device_control(&d.id, on) {
        Ok(_) => {}
        Err(e) => c.toast(e),
    }
    c.lt.snap = c.core.engine.snapshot();
    c.render_all();
}

pub fn setup_helper(_c: &mut Ctl) {}
