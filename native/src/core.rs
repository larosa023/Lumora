//! Lumora's state and the work behind every button: the same as the original
//! app's commands, without the web view. All of it is shared with Lumora
//! itself (the lighting engine, coolers, monitor and the engine host).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lumora_core::cooling::{CoolerConfig, CoolerView, CoolingManager};
use lumora_core::engine::EngineEvent;
use lumora_core::store::Store;
use lumora_core::{EffectConfig, Engine, Profile, Settings};

use crate::engine_host::{EngineHost, EngineStatus};
use crate::monitor::MonitorHost;

/// Where Lumora keeps settings: the same folder as the original app, so both
/// share settings, profiles and history.
pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("app.lumora.rgb")
}

/// The install folder (holds `engine/`).
pub fn resource_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(PathBuf::from)
}

/// Things that happen in the background, for the window.
pub enum Event {
    Changed,
    Frames(Vec<(String, Vec<u8>)>),
    Engine(EngineStatus),
    Coolers(Vec<CoolerView>),
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

pub struct Core {
    pub engine: Engine,
    pub store: Store,
    pub settings: Mutex<Settings>,
    pub profiles: Mutex<Vec<Profile>>,
    pub active_profile: Mutex<Option<String>>,
    dirty: AtomicBool,
    pub host: Arc<EngineHost>,
    pub cooling: CoolingManager,
    pub monitor: Arc<MonitorHost>,
    pub relay_key: Option<String>,
}

impl Core {
    pub fn start(sink: Sink) -> Arc<Core> {
        let dir = config_dir();
        let store = Store::new(dir.clone());
        let settings = store.settings();
        let session = store.session();
        let active_profile = session.active_profile.clone();

        let s = sink.clone();
        let listener = Arc::new(move |e: EngineEvent| match e {
            EngineEvent::Changed => s(Event::Changed),
            EngineEvent::Frames(f) => s(Event::Frames(f)),
        });

        let s = sink.clone();
        let host = EngineHost::new(resource_dir(), dir.clone(), move |status| s(Event::Engine(status)));
        host.apply(settings.builtin_engine, &settings.host);

        let relay_key = lumora_core::cooling::relay::new_key(&dir.join("relay.key")).ok();
        let backend: Box<dyn lumora_core::cooling::Backend> = match std::env::var("LUMORA_FAKE_COOLER") {
            Ok(v) => {
                let fake = lumora_core::cooling::fake::FakeBackend::with_kraken(0x300C).0;
                fake.add_hydro(0x0C13).lock().unwrap().needs_setup = v == "setup";
                Box::new(fake)
            }
            Err(_) => Box::new(lumora_core::cooling::MultiBackend::new(vec![
                Box::new(lumora_core::cooling::hid::HidBackend::new()),
                Box::new(lumora_core::cooling::gpu::GpuBackend::new(relay_key.clone())),
                Box::new(lumora_core::cooling::board::BoardBackend::new(relay_key.clone())),
                Box::new(
                    lumora_core::cooling::usb::UsbBackend::new(relay_key.clone()).with_companion(
                        lumora_core::cooling::usb::Companion::new(
                            resource_dir()
                                .map(|d| d.join("engine").join("usbxpress").join("lumora-usbxpress.exe"))
                                .unwrap_or_default(),
                            dir.join("relay.key"),
                        ),
                    ),
                ),
            ])),
        };
        let s = sink.clone();
        let cooling = CoolingManager::new(
            backend,
            settings.coolers.clone(),
            Box::new(lumora_core::cooling::hid::running_processes),
            Arc::new(move |views| s(Event::Coolers(views))),
        );
        lumora_core::temps::gpu::start_polling();
        lumora_core::temps::cpu::start_polling();
        let monitor = MonitorHost::new(Some(dir.join("history")), relay_key.clone());

        let engine = Engine::new(settings.clone(), session, listener);
        let core = Arc::new(Core {
            engine,
            profiles: Mutex::new(store.profiles()),
            store,
            settings: Mutex::new(settings),
            active_profile: Mutex::new(active_profile),
            dirty: AtomicBool::new(false),
            host,
            cooling,
            monitor,
            relay_key,
        });

        // Write the session a moment after changes settle.
        let c = core.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            if c.dirty.swap(false, Ordering::SeqCst) {
                c.save_session();
            }
        });
        core
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Changes the settings and saves them.
    pub fn edit_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<Settings, String> {
        let mut guard = self.settings.lock().unwrap();
        let mut next = guard.clone();
        change(&mut next);
        self.store
            .save_settings(&next)
            .map_err(|e| format!("Couldn't save settings: {e}"))?;
        *guard = next.clone();
        Ok(next)
    }

    pub fn touched(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn save_session(&self) {
        let session = self.engine.session(self.active_profile.lock().unwrap().clone());
        let _ = self.store.save_session(&session);
    }

    pub fn set_effect(&self, device: Option<&str>, cfg: EffectConfig) {
        self.engine.set_effect(device, cfg);
        self.touched();
    }

    pub fn clear_override(&self, device: &str) {
        self.engine.clear_override(device);
        self.touched();
    }

    pub fn sync_all(&self, cfg: EffectConfig) {
        self.engine.sync_all(cfg);
        self.touched();
    }

    pub fn set_brightness(&self, v: u8) {
        self.engine.set_brightness(v);
        self.touched();
    }

    pub fn set_enabled(&self, on: bool) {
        self.engine.set_enabled(on);
        self.touched();
    }

    pub fn save_profile(&self, name: &str) -> Result<Vec<Profile>, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err("Profile names need 1–40 characters".into());
        }
        let mut profile = self.engine.lighting();
        profile.name = name.to_string();
        let mut profiles = self.profiles.lock().unwrap();
        match profiles.iter_mut().find(|p| p.name.eq_ignore_ascii_case(name)) {
            Some(existing) => *existing = profile,
            None => profiles.push(profile),
        }
        self.store.save_profiles(&profiles).map_err(|e| e.to_string())?;
        *self.active_profile.lock().unwrap() = Some(name.to_string());
        self.touched();
        Ok(profiles.clone())
    }

    pub fn load_profile(&self, name: &str) -> Result<(), String> {
        let profile = self
            .profiles
            .lock()
            .unwrap()
            .iter()
            .find(|p| p.name == name)
            .cloned()
            .ok_or_else(|| format!("No profile named {name}"))?;
        self.engine.load_lighting(profile);
        *self.active_profile.lock().unwrap() = Some(name.to_string());
        self.touched();
        Ok(())
    }

    pub fn delete_profile(&self, name: &str) -> Result<Vec<Profile>, String> {
        let mut profiles = self.profiles.lock().unwrap();
        profiles.retain(|p| p.name != name);
        self.store.save_profiles(&profiles).map_err(|e| e.to_string())?;
        let mut active = self.active_profile.lock().unwrap();
        if active.as_deref() == Some(name) {
            *active = None;
        }
        self.touched();
        Ok(profiles.clone())
    }

    /// Saves new settings and applies whatever changed.
    pub fn update_settings(&self, settings: Settings) -> Result<(Settings, Settings), String> {
        let mut before = None;
        let settings = self.edit_settings(|s| {
            before = Some(s.clone());
            *s = settings.merged_into(s).sanitized();
        })?;
        let before = before.expect("set above");
        if before.builtin_engine != settings.builtin_engine || before.host != settings.host {
            self.host.apply(settings.builtin_engine, &settings.host);
        }
        self.engine.apply_settings(settings.clone());
        Ok((before, settings))
    }

    pub fn set_device_control(&self, device: &str, on: bool) -> Result<Settings, String> {
        let settings = self.edit_settings(|s| {
            s.device_control.insert(device.to_string(), on);
        })?;
        self.engine.apply_settings(settings.clone());
        Ok(settings)
    }

    pub fn resize_zone(&self, device: &str, zone: usize, size: usize) -> Result<(), String> {
        self.engine.resize_zone(device, zone, size);
        let settings = self.edit_settings(|s| {
            s.zone_sizes.entry(device.to_string()).or_default().insert(zone, size);
        })?;
        self.engine.apply_settings(settings);
        Ok(())
    }

    pub fn set_cooler_config(&self, id: &str, config: CoolerConfig) -> Result<Vec<CoolerView>, String> {
        self.edit_settings(|s| {
            s.coolers.insert(id.to_string(), config.clone());
        })?;
        self.cooling.set_config(id, config);
        Ok(self.cooling.views())
    }

    /// Everything that needs stopping when Lumora Native quits.
    pub fn shutdown(&self) {
        self.save_session();
        self.host.stop_child();
        self.cooling.shutdown();
        self.monitor.stop();
        lumora_core::cooling::usb::stop_companions();
    }
}
