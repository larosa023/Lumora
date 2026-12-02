//! A plain-text report for troubleshooting a PC, to copy and paste. The
//! same report as the original app's.

use crate::core::Core;

/// Lines worth keeping from the engine log: what it found, what failed.
fn interesting_log_lines(text: &str) -> Vec<String> {
    const KEEP: &[&str] = &[
        "OpenRGB v",
        "Registering",
        "PawnIO",
        "[Error",
        "HID device connected",
        "not respond",
        "Detected occupied slot",
        "Detection completed",
        "Setting config",
        "failed",
        "Failed",
    ];
    let mut out: Vec<String> = Vec::new();
    let mut repeats = std::collections::HashMap::<String, usize>::new();
    for line in text.lines() {
        if !KEEP.iter().any(|k| line.contains(k)) {
            continue;
        }
        // Collapse the same message repeating (a device timing out every second).
        let key: String = line
            .splitn(2, ']')
            .nth(1)
            .unwrap_or(line)
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .collect();
        let n = repeats.entry(key).or_insert(0);
        *n += 1;
        if *n <= 2 {
            out.push(line.trim_end().to_string());
        }
    }
    let skip = out.len().saturating_sub(250);
    out.split_off(skip)
}

/// Other lighting apps that are installed or running, for the report.
fn lighting_services() -> String {
    const SERVICES: &[&str] = &[
        "LightingService",
        "ArmouryCrateService",
        "ArmouryCrateControlInterface",
        "AsusCertService",
        "asComSvc",
        "CorsairService",
        "CorsairLLAService",
        "CAM_Service",
        "NZXT CAM Service",
        "MSI_Center_Service",
        "MysticLight2_Service",
        "LGHUBUpdaterService",
        "Razer Synapse Service",
        "SignalRgbService",
    ];
    const APPS: &[&str] = &[
        "armourycrate",
        "lightingservice",
        "nzxt cam",
        "icue",
        "signalrgb",
        "mysticlight",
        "rgbfusion",
        "synapse",
        "lghub",
        "ngenuity",
        "openrgb",
    ];
    let mut lines: Vec<String> = SERVICES
        .iter()
        .filter(|s| lumora_core::system::service_exists(s))
        .map(|s| format!("service: {s}"))
        .collect();
    let mut running: Vec<String> = lumora_core::system::processes()
        .into_iter()
        .filter(|p| APPS.iter().any(|a| p.name.contains(a)))
        .map(|p| format!("process: {}", p.name))
        .collect();
    running.sort();
    running.dedup();
    lines.extend(running);
    lines.join("\n")
}

/// A plain-text report for troubleshooting a PC, to copy and paste.
pub fn build(core: &Core) -> String {
    let app = core;
    let host = &core.host;
    let cooling = &core.cooling;
    use std::fmt::Write as _;
    let snap = app.engine.snapshot();
    let status = host.status();
    let settings = app.settings.lock().unwrap().clone();
    let mut r = String::new();
    let _ = writeln!(
        r,
        "Lumora Native {} on {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = writeln!(
        r,
        "Engine: {:?}, RAM & motherboard access: {:?}, version {}",
        status.mode,
        status.full_access,
        status.version.clone().unwrap_or_else(|| "?".into())
    );
    if let Some(p) = &status.problem {
        let _ = writeln!(r, "Engine problem: {p}");
    }
    let _ = writeln!(
        r,
        "Connection: {:?} {} ({})",
        snap.connection.status, snap.connection.server, snap.connection.message
    );
    let _ = writeln!(r, "\n--- Devices ---");
    for d in &snap.devices {
        let _ = writeln!(
            r,
            "{} | {} | {:?} | {} LEDs | {} zones | {}{}{}",
            d.vendor,
            d.name,
            d.kind,
            d.led_count,
            d.zones.len(),
            if d.managed {
                "controlled"
            } else {
                "NOT controlled"
            },
            if d.controllable {
                ""
            } else {
                " | no direct mode"
            },
            if d.virtual_device { " | demo" } else { "" },
        );
    }
    let off: Vec<_> = settings
        .device_control
        .iter()
        .filter(|(_, on)| !**on)
        .map(|(id, _)| id.as_str())
        .collect();
    if !off.is_empty() {
        let _ = writeln!(r, "Switched off: {}", off.join(", "));
    }
    {
        let pass_times = cooling.pass_times();
        let pass_lines = cooling.pass_report();
        let cooling = cooling.views();
        let cpu = lumora_core::temps::cpu::status();
        let _ = writeln!(
            r,
            "CPU temperature: {:?} {} ({:?})",
            cpu.state,
            cpu.message,
            lumora_core::temps::get("cpu")
        );
        let _ = writeln!(r, "\n--- Coolers ---");
        let _ = writeln!(r, "{}", lumora_core::cooling::usb::report());
        if cfg!(windows) {
            if let Ok(key) = std::fs::read_to_string(app.store.dir().join("relay.key")) {
                let _ = writeln!(
                    r,
                    "{}",
                    lumora_core::cooling::relay::diagnose(
                        lumora_core::cooling::relay::PORT,
                        key.trim()
                    )
                );
                let companion = lumora_core::cooling::relay::diagnose(
                    lumora_core::cooling::relay::USBXPRESS_PORT,
                    key.trim(),
                );
                let _ = writeln!(
                    r,
                    "{}",
                    companion.replacen("helper relay", "USBXpress companion", 1)
                );
            }
        }
        let _ = writeln!(
            r,
            "Cooling pass: last {} ms, slowest {} ms",
            pass_times.0, pass_times.1
        );
        for line in pass_lines {
            let _ = writeln!(r, "  {line}");
        }
        if cooling.is_empty() {
            let _ = writeln!(r, "(none found)");
        }
        for c in cooling {
            let _ = writeln!(
                r,
                "{} {} | {} | takeover {} | {:?} {} | {:?}",
                c.vendor, c.name, c.id, c.takeover, c.state, c.message, c.status
            );
        }
    }
    let services = lighting_services();
    let _ = writeln!(
        r,
        "\n--- Other RGB software ---\n{}",
        if services.is_empty() {
            "(none found)"
        } else {
            &services
        }
    );

    let dir = host.log_dir();
    let newest = std::fs::read_dir(&dir).ok().and_then(|it| {
        it.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "log"))
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
    });
    let _ = writeln!(r, "\n--- Engine log ({}) ---", dir.display());
    match newest.and_then(|e| std::fs::read(e.path()).ok()) {
        Some(bytes) => {
            for line in interesting_log_lines(&String::from_utf8_lossy(&bytes)) {
                let _ = writeln!(r, "{line}");
            }
        }
        None => {
            let _ = writeln!(r, "(no log found)");
        }
    }
    if let Ok(crashes) = std::fs::read_to_string(crate::core::config_dir().join("native-crash.txt")) {
        let _ = writeln!(r, "\n--- Lumora Native problems ---\n{}", crashes.trim_end());
    }
    let _ = writeln!(r, "Drawing: {} (chosen: {})", crate::platform::started_with(), crate::platform::renderer());
    r
}

