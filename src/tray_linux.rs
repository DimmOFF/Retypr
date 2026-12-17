//! Linux tray icon (StatusNotifierItem via D-Bus) and its menu.
//!
//! The menu callbacks are invoked by the ksni D-Bus service thread. They only change `state` (and the
//! fields of the tray object); `tick()`, called from the main loop, pushes state changes coming from
//! the hotkeys or the config watcher into the tray with `Handle::update`.
use crate::{
    autostart,
    config::Config,
    icon::{self, IconKind},
    os,
    state::{self, AppMode},
};
use anyhow::Result;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use std::{
    path::PathBuf,
    process::{Child, Command},
    sync::Mutex,
};

/// Title of the settings window.
pub const SETTINGS_TITLE: &str = "Retypr Settings";

const START_LABEL: &str = "Start at login";

struct LinuxTray {
    toggle_hint: String,
    auto: bool,
    sound: bool,
    start: bool,
    kind: IconKind,
}

static TRAY: Mutex<Option<ksni::blocking::Handle<LinuxTray>>> = Mutex::new(None);

fn current_kind() -> IconKind {
    match state::app_mode() {
        _ if !state::auto() => IconKind::Gray,
        AppMode::Off => IconKind::Gray,
        AppMode::NoAuto => IconKind::Split,
        AppMode::Normal => IconKind::Blue,
    }
}

fn icon_pixmap(kind: IconKind) -> Vec<ksni::Icon> {
    let rgba = icon::rgba(kind);
    // ksni expects ARGB32 in network byte order.
    let mut data = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        data.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    vec![ksni::Icon { width: icon::SIZE as i32, height: icon::SIZE as i32, data }]
}

fn tooltip() -> String {
    let mut s = format!("Retypr — auto-switching: {}", if state::auto() { "on" } else { "off" });
    match state::app_mode() {
        AppMode::NoAuto if state::auto() => s.push_str(" (paused in this app)"),
        AppMode::Off => s.push_str(" (disabled in this app)"),
        _ => {}
    }
    s
}

fn open_folder(dir: PathBuf) {
    let _ = Command::new("xdg-open").arg(dir).spawn();
}

// ───────────────────────── the settings window ─────────────────────────

static SETTINGS_CHILD: Mutex<Option<Child>> = Mutex::new(None);

fn request_file(name: &str) {
    if let Some(dir) = Config::dir() {
        let _ = std::fs::write(dir.join(name), b"");
    }
}

fn open_settings() {
    let mut guard = SETTINGS_CHILD.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(child) = guard.as_mut() {
        if matches!(child.try_wait(), Ok(None)) {
            request_file(".settings-raise"); // already open: ask it to come to the front
            return;
        }
    }
    // There may be an untracked settings instance (started by hand); ask it to come forward.
    request_file(".settings-raise");
    if let Ok(exe) = std::env::current_exe() {
        match Command::new(exe).arg("--settings").spawn() {
            Ok(child) => *guard = Some(child),
            Err(e) => log::warn!("could not open settings: {e}"),
        }
    }
}

fn reap_settings() {
    let mut guard = SETTINGS_CHILD.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(child) = guard.as_mut() {
        if !matches!(child.try_wait(), Ok(None)) {
            *guard = None;
        }
    }
}

pub fn close_settings() {
    request_file(".settings-close");
    if let Some(mut child) = SETTINGS_CHILD.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ───────────────────────── menu ─────────────────────────

impl ksni::Tray for LinuxTray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "Retypr".into()
    }

    fn title(&self) -> String {
        "Retypr".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon_pixmap(self.kind)
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "Retypr".into(), description: tooltip(), ..Default::default() }
    }

    fn menu_about_to_show(&mut self) {
        self.auto = state::auto();
        self.sound = state::sound();
        self.start = autostart::is_enabled();
        self.kind = current_kind();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let toggle_label = format!("Auto-switching ({})", self.toggle_hint);
        vec![
            StandardItem {
                label: "Settings…".into(),
                activate: Box::new(|_| open_settings()),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: toggle_label,
                checked: self.auto,
                activate: Box::new(|this: &mut Self| {
                    state::set_auto(!state::auto());
                    this.auto = state::auto();
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Sounds".into(),
                checked: self.sound,
                activate: Box::new(|this: &mut Self| {
                    state::set_sound(!state::sound());
                    this.sound = state::sound();
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: START_LABEL.into(),
                checked: self.start,
                activate: Box::new(|this: &mut Self| {
                    if let Err(err) = autostart::set(!autostart::is_enabled()) {
                        log::error!("autostart: {err}");
                    }
                    this.start = autostart::is_enabled();
                    state::mark_dirty();
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Open settings folder".into(),
                activate: Box::new(|_| {
                    if let Some(dir) = Config::dir() {
                        open_folder(dir);
                    }
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Exit".into(),
                activate: Box::new(|_| os::quit()),
                ..Default::default()
            }
            .into(),
        ]
    }
}

fn sync() {
    let kind = current_kind();
    let guard = TRAY.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(handle) = guard.as_ref() {
        handle.update(|tray: &mut LinuxTray| {
            tray.auto = state::auto();
            tray.sound = state::sound();
            tray.start = autostart::is_enabled();
            tray.kind = kind;
        });
    }
}

pub fn init(toggle_hint: &str) -> Result<()> {
    use ksni::blocking::TrayMethods;

    let tray = LinuxTray {
        toggle_hint: toggle_hint.to_string(),
        auto: state::auto(),
        sound: state::sound(),
        start: autostart::is_enabled(),
        kind: current_kind(),
    };
    match tray.assume_sni_available(true).spawn() {
        Ok(handle) => {
            *TRAY.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
            log::info!("tray icon registered (StatusNotifierItem)");
        }
        Err(e) => log::warn!("tray icon is not available: {e}"),
    }
    Ok(())
}

/// Called by a timer in the main thread: refresh the tray if something changed.
pub fn tick() {
    reap_settings();
    if state::take_dirty() {
        sync();
    }
}

/// Remove the icon before exiting so it does not linger in the tray.
pub fn shutdown() {
    let handle = TRAY.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(handle) = handle {
        handle.shutdown().wait();
    }
}
