//! Dialogs (RAM & motherboard access, handing a device to Lumora, updates,
//! the helper setup), the diagnostic report and the updater.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use lumora_core::DeviceInfo;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::ctl::{post, with, Ctl};
use crate::engine_host::FullAccess;
use crate::lighting::{labels, vendor_app};
use crate::{App, AppWindow, Dlg, Prefs};

thread_local! {
    static ON_PRIMARY: std::cell::RefCell<Option<Box<dyn FnMut(&mut Ctl)>>> = const { std::cell::RefCell::new(None) };
    static ON_SECONDARY: std::cell::RefCell<Option<Box<dyn FnMut(&mut Ctl)>>> = const { std::cell::RefCell::new(None) };
    static UPDATE: std::cell::RefCell<Option<crate::updater::Found>> = const { std::cell::RefCell::new(None) };
}

pub struct Spec {
    pub kind: &'static str,
    pub title: String,
    pub text: String,
    pub text2: String,
    pub steps: Vec<String>,
    pub primary: String,
    pub secondary: String,
}

/// Opens a dialog. `primary`/`secondary` run when its buttons are clicked.
pub fn show(c: &Ctl, spec: Spec, primary: impl FnMut(&mut Ctl) + 'static, secondary: impl FnMut(&mut Ctl) + 'static) {
    let ui = c.ui();
    let d = ui.global::<Dlg>();
    d.set_title(spec.title.into());
    d.set_text(spec.text.into());
    d.set_text2(spec.text2.into());
    d.set_steps(ModelRc::new(VecModel::from(spec.steps.into_iter().map(SharedString::from).collect::<Vec<_>>())));
    d.set_primary(spec.primary.into());
    d.set_secondary(spec.secondary.into());
    d.set_status("".into());
    d.set_progress(-1.0);
    d.set_primary_enabled(true);
    d.set_secondary_enabled(true);
    d.set_kind(spec.kind.into());
    ON_PRIMARY.with(|p| *p.borrow_mut() = Some(Box::new(primary)));
    ON_SECONDARY.with(|p| *p.borrow_mut() = Some(Box::new(secondary)));
}

pub fn close(c: &Ctl) {
    c.ui().global::<Dlg>().set_kind("".into());
}

pub fn status(c: &Ctl, text: &str) {
    c.ui().global::<Dlg>().set_status(text.into());
}

pub fn busy(c: &Ctl, on: bool) {
    let ui = c.ui();
    ui.global::<Dlg>().set_primary_enabled(!on);
    ui.global::<Dlg>().set_secondary_enabled(!on);
}

pub fn install(ui: &AppWindow) {
    let d = ui.global::<Dlg>();
    d.on_primary_clicked(|| {
        let f = ON_PRIMARY.with(|p| p.borrow_mut().take());
        if let Some(mut f) = f {
            with(|c| f(c));
            // Keep it for "Try again", unless the dialog moved on.
            ON_PRIMARY.with(|p| {
                let mut p = p.borrow_mut();
                if p.is_none() {
                    *p = Some(f);
                }
            });
        }
    });
    d.on_secondary_clicked(|| {
        let f = ON_SECONDARY.with(|p| p.borrow_mut().take());
        match f {
            Some(mut f) => with(|c| f(c)),
            None => with(|c| close(c)),
        }
    });
}

/// Closes the top dialog (for the back button). `true` if one was open.
pub fn close_top(c: &mut Ctl) -> bool {
    let ui = c.ui();
    if ui.global::<Dlg>().get_kind() != "" {
        if ui.global::<Dlg>().get_secondary_enabled() {
            close(c);
        }
        return true;
    }
    if ui.global::<App>().get_picker_open() {
        c.close_picker();
        return true;
    }
    if ui.global::<App>().get_settings_open() {
        ui.global::<App>().set_settings_open(false);
        return true;
    }
    false
}

// ---- Who controls a device ---------------------------------------------------------

pub fn set_control(c: &mut Ctl, d: &DeviceInfo, on: bool) {
    if let Err(e) = c.core.set_device_control(&d.id, on) {
        c.toast(e);
    }
    c.lt.snap = c.core.engine.snapshot();
    c.lt.drop_views();
    c.render_all();
    let name = labels(&c.lt.snap.devices).get(&d.id).cloned().unwrap_or_else(|| d.name.clone());
    c.toast(if on {
        format!("Lumora now controls {name}")
    } else {
        format!("{name} is left to {}", vendor_app(d).unwrap_or("its own app"))
    });
}

pub fn ask_control(c: &mut Ctl, d: &DeviceInfo) {
    let Some(app) = vendor_app(d) else {
        return set_control(c, d, true);
    };
    let name = labels(&c.lt.snap.devices).get(&d.id).cloned().unwrap_or_else(|| d.name.clone());
    let dev = d.clone();
    show(
        c,
        Spec {
            kind: "control",
            title: format!("Control {name} with Lumora?"),
            text: format!("While {app} is open, it keeps applying its own lighting, so the colors can flicker between the two apps. Quit {app}, or turn its lighting off, for steady colors."),
            text2: format!("Pump and fan speeds and the screen stay with {app}. Lumora only changes the lighting, and you can hand it back any time."),
            steps: Vec::new(),
            primary: "Control with Lumora".into(),
            secondary: "Not now".into(),
        },
        move |c| {
            close(c);
            set_control(c, &dev, true);
        },
        |c| {
            close(c);
            c.render_head();
        },
    );
    c.render_head();
}

// ---- RAM & motherboard ----------------------------------------------------------------

fn run_full_access(c: &Ctl, enable: bool, done: impl FnOnce(&mut Ctl, Result<(), String>) + Send + 'static) {
    let host = c.core.host.clone();
    std::thread::spawn(move || {
        let r = if enable { host.enable_full_access() } else { host.disable_full_access() };
        post(move |c| {
            crate::settings::render_hardware(c);
            c.render_head();
            done(c, r);
        });
    });
}

pub fn open_full_access(c: &mut Ctl) {
    c.ui().global::<App>().set_settings_open(false);
    show(
        c,
        Spec {
            kind: "full-access",
            title: "Turn on RAM & motherboard lighting".into(),
            text: "RAM and motherboard lighting sit on a system bus that Windows only opens to programs with administrator rights. Lumora sets this up once:".into(),
            steps: vec![
                "Installs PawnIO, a small signed driver made for exactly this".into(),
                "Runs its hardware engine with full access each time you sign in".into(),
            ],
            text2: "Windows asks for your permission one time. You won't see the prompt again.".into(),
            primary: "Continue".into(),
            secondary: "Not now".into(),
        },
        |c| {
            busy(c, true);
            status(c, "Waiting for Windows permission…");
            run_full_access(c, true, |c, r| {
                busy(c, false);
                match r {
                    Ok(()) => {
                        close(c);
                        c.toast("RAM & motherboard lighting is on. Devices appear in a few seconds.");
                    }
                    Err(e) => {
                        status(c, &e);
                        c.ui().global::<Dlg>().set_primary("Try again".into());
                    }
                }
            });
        },
        |c| close(c),
    );
}

pub fn full_access_clicked(c: &mut Ctl) {
    let fa = c.core.host.full_access();
    if fa == FullAccess::Off {
        return open_full_access(c);
    }
    let ui = c.ui();
    ui.global::<Prefs>().set_full_access_busy(true);
    ui.global::<Prefs>().set_full_access_text("Waiting for Windows permission…".into());
    let update = fa == FullAccess::NeedsUpdate;
    run_full_access(c, update, move |c, r| {
        c.ui().global::<Prefs>().set_full_access_busy(false);
        match r {
            Ok(()) => c.toast(if update { "Hardware engine updated" } else { "RAM & motherboard lighting is off" }),
            Err(e) => c.ui().global::<Prefs>().set_full_access_text(e.into()),
        }
    });
}

// ---- The helper (CPU temperature, drive health, services…) --------------------------------

pub fn setup_helper(c: &mut Ctl) {
    c.toast("Waiting for Windows permission…");
    let host = c.core.host.clone();
    std::thread::spawn(move || {
        let r = host.install_cpu_sensor();
        post(move |c| {
            match r {
                Ok(()) => c.toast("Lumora's helper is ready"),
                Err(e) => c.toast(e),
            }
            crate::system::helper_ready(c);
            c.render_inspector();
        });
    });
}

pub fn setup_cooler_access(c: &mut Ctl) {
    c.toast("Waiting for Windows permission…");
    let host = c.core.host.clone();
    std::thread::spawn(move || {
        let r = host.install_cooler_driver();
        post(move |c| match r {
            Ok(()) => c.toast("Done. Lumora reaches the cooler in a few seconds."),
            Err(e) => c.toast(e),
        });
    });
}

// ---- Diagnostic report -------------------------------------------------------------------

pub fn copy_report(c: &mut Ctl) {
    let ui = c.ui();
    ui.global::<Prefs>().set_report_busy(true);
    let core = c.core.clone();
    std::thread::spawn(move || {
        let r = crate::report::build(&core);
        post(move |c| {
            c.ui().global::<Prefs>().set_report_busy(false);
            c.toast(if crate::platform::copy_text(&r) {
                "Report copied. Paste it into a message."
            } else {
                "Couldn\u{2019}t reach the clipboard"
            });
        });
    });
}

// ---- Updates ---------------------------------------------------------------------------------

static INSTALLING: AtomicBool = AtomicBool::new(false);

pub fn render_update_status(c: &Ctl, text: Option<&str>) {
    let ui = c.ui();
    let p = ui.global::<Prefs>();
    let v = env!("CARGO_PKG_VERSION");
    let found = UPDATE.with(|u| u.borrow().as_ref().map(|f| f.version.clone()));
    p.set_update_status(
        match (text, &found) {
            (Some(t), _) => t.to_string(),
            (None, Some(n)) => format!("Lumora Native {n} is available. You're on {v}."),
            (None, None) => format!("You're on Lumora Native {v}."),
        }
        .into(),
    );
    p.set_update_button(if found.is_some() { "Install update" } else { "Check for updates" }.into());
    ui.global::<App>().set_update_ready(found.is_some());
}

pub fn set_found(c: &mut Ctl, f: Option<crate::updater::Found>, announce: bool) {
    let fresh = UPDATE.with(|u| u.borrow().is_none()) && f.is_some();
    if announce && fresh {
        if let Some(f) = &f {
            c.toast(format!("Lumora Native {} is available", f.version));
        }
    }
    UPDATE.with(|u| *u.borrow_mut() = f);
    render_update_status(c, None);
}

pub fn check_update_clicked(c: &mut Ctl) {
    if UPDATE.with(|u| u.borrow().is_some()) {
        return open_update(c);
    }
    c.ui().global::<Prefs>().set_update_busy(true);
    render_update_status(c, Some("Checking for updates…"));
    std::thread::spawn(|| {
        let r = crate::updater::check();
        post(move |c| {
            c.ui().global::<Prefs>().set_update_busy(false);
            match r {
                Ok(Some(f)) => {
                    set_found(c, Some(f), false);
                    open_update(c);
                }
                Ok(None) => render_update_status(c, Some(&format!("You're up to date on Lumora Native {}.", env!("CARGO_PKG_VERSION")))),
                Err(e) => render_update_status(c, Some(&e)),
            }
        });
    });
}

pub fn open_update(c: &mut Ctl) {
    let Some(f) = UPDATE.with(|u| u.borrow().clone()) else { return };
    c.ui().global::<App>().set_settings_open(false);
    show(
        c,
        Spec {
            kind: "update",
            title: "Lumora Native is ready to update".into(),
            text: format!(
                "Version {}{}. You have {}.",
                f.version,
                f.date.as_deref().map(|d| format!(", released {d}")).unwrap_or_default(),
                env!("CARGO_PKG_VERSION")
            ),
            text2: f.notes.clone().unwrap_or_default(),
            steps: Vec::new(),
            primary: "Install and restart".into(),
            secondary: "Later".into(),
        },
        move |c| install_update(c),
        |c| close(c),
    );
}

fn install_update(c: &mut Ctl) {
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(f) = UPDATE.with(|u| u.borrow().clone()) else {
        INSTALLING.store(false, Ordering::SeqCst);
        return;
    };
    busy(c, true);
    c.ui().global::<Dlg>().set_progress(2.0);
    status(c, "Starting download…");
    c.core.save_session();
    let core = c.core.clone();
    std::thread::spawn(move || {
        let progress = Arc::new(move |got: u64, total: Option<u64>| {
            post(move |c| {
                let ui = c.ui();
                let d = ui.global::<Dlg>();
                let mb = |b: u64| format!("{:.1} MB", b as f64 / 1_048_576.0);
                match total {
                    Some(t) if t > 0 => {
                        let p = (got as f32 / t as f32).min(1.0);
                        d.set_progress(p);
                        d.set_status(
                            if p >= 1.0 { "Installing… Lumora Native restarts in a moment.".to_string() } else { format!("Downloading {} of {}", mb(got), mb(t)) }
                                .into(),
                        );
                    }
                    _ => d.set_status(format!("Downloading {}", mb(got)).into()),
                }
            });
        });
        let r = crate::updater::download(&f, progress).and_then(|installer| {
            core.save_session();
            // The installer replaces the engine and companion: stop them.
            core.host.stop_for_update();
            lumora_core::cooling::usb::stop_companions();
            crate::updater::run_installer(&installer)
        });
        post(move |c| match r {
            Ok(()) => {
                status(c, "Installed. Restarting Lumora Native…");
                crate::platform::quit();
            }
            Err(e) => {
                INSTALLING.store(false, Ordering::SeqCst);
                busy(c, false);
                c.ui().global::<Dlg>().set_progress(-1.0);
                status(c, &format!("The update couldn't be installed: {e}"));
                c.ui().global::<Dlg>().set_primary("Try again".into());
            }
        });
    });
}

/// Checks shortly after launch, then every six hours.
pub fn spawn_update_checks(core: Arc<crate::core::Core>) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(8));
        loop {
            if core.settings().check_for_updates && !INSTALLING.load(Ordering::SeqCst) {
                if let Ok(Some(f)) = crate::updater::check() {
                    post(move |c| set_found(c, Some(f), true));
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(6 * 60 * 60));
        }
    });
}

// ---- The original Lumora running too ----------------------------------------------------------

/// Both apps drive the same lights and fans, so only one should run.
pub fn check_classic_running(c: &mut Ctl) {
    let running: Vec<u32> = lumora_core::system::processes()
        .into_iter()
        .filter(|p| p.name == "lumora.exe")
        .map(|p| p.pid)
        .collect();
    if running.is_empty() {
        return;
    }
    show(
        c,
        Spec {
            kind: "classic",
            title: "Lumora is running too".into(),
            text: "The original Lumora is open and controlling your lights and fans. Running both at once makes them fight over your devices.".into(),
            text2: "Close it to let Lumora Native take over. Your settings, profiles and history are shared, so nothing is lost.".into(),
            steps: Vec::new(),
            primary: "Close Lumora".into(),
            secondary: "Keep both".into(),
        },
        move |c| {
            for pid in &running {
                lumora_core::system::kill(*pid);
            }
            close(c);
            c.toast("Lumora closed. Lumora Native is in charge now.");
            c.core.engine.reconnect();
        },
        |c| close(c),
    );
}
