//! Start at login.
//!  Windows: HKCU\Software\Microsoft\Windows\CurrentVersion\Run
//!  macOS:   a LaunchAgent in ~/Library/LaunchAgents
//!  Linux:   an XDG autostart entry in ~/.config/autostart
pub use imp::*;

#[cfg(windows)]
mod imp {
    use std::io;
    use winreg::{enums::*, RegKey};

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "Retypr";

    fn exe_value() -> io::Result<String> {
        Ok(format!("\"{}\"", std::env::current_exe()?.display()))
    }

    fn stored() -> Option<String> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(KEY)
            .and_then(|k| k.get_value::<String, _>(NAME))
            .ok()
    }

    /// Is autostart enabled for THIS copy of the program?
    pub fn is_enabled() -> bool {
        match (exe_value(), stored()) {
            (Ok(want), Some(v)) => v == want,
            _ => false,
        }
    }

    pub fn set(on: bool) -> io::Result<()> {
        let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(KEY)?;
        if on {
            k.set_value(NAME, &exe_value()?)
        } else {
            match k.delete_value(NAME) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
    }

    /// Portable folders get moved: if autostart is enabled but points to an old location, repoint it to this copy.
    pub fn refresh_if_enabled() {
        if let (Ok(want), Some(v)) = (exe_value(), stored()) {
            if v != want {
                let _ = set(true);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use crate::macplat;
    use std::{fs, io, path::PathBuf};

    const LABEL: &str = "com.retypr.app";

    fn plist_path() -> io::Result<PathBuf> {
        let home = std::env::var_os("HOME").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
        Ok(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
    }

    fn exe() -> io::Result<String> {
        Ok(std::env::current_exe()?.to_string_lossy().to_string())
    }

    /// Is the login item enabled for THIS copy of the app?
    pub fn is_enabled() -> bool {
        match (plist_path(), exe()) {
            (Ok(p), Ok(e)) => fs::read_to_string(p).map(|s| s.contains(&macplat::xml_escape(&e))).unwrap_or(false),
            _ => false,
        }
    }

    pub fn set(on: bool) -> io::Result<()> {
        let p = plist_path()?;
        if on {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&p, macplat::launch_agent_plist(LABEL, &exe()?))
        } else {
            match fs::remove_file(&p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
    }

    /// The app may have been moved: keep the login item pointing at this copy.
    pub fn refresh_if_enabled() {
        if let Ok(p) = plist_path() {
            if p.exists() && !is_enabled() {
                let _ = set(true);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::{fs, io, path::{Path, PathBuf}};

    fn desktop_path() -> io::Result<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "neither XDG_CONFIG_HOME nor HOME is set"))?;
        Ok(base.join("autostart").join("retypr.desktop"))
    }

    fn exe_path() -> io::Result<PathBuf> {
        std::env::current_exe()
    }

    fn desktop_quote(s: &str) -> String {
        let needs_quotes = s
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '>' | '<' | '~' | '|' | '&' | ';' | '$' | '*' | '?' | '#' | '(' | ')' | '`' | '%'));
        if !needs_quotes {
            return s.to_string();
        }
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' | '`' | '$' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                '%' => out.push_str("%%"),
                _ => out.push(c),
            }
        }
        out.push('"');
        out
    }

    fn desktop_entry(exe: &Path) -> String {
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Retypr\n\
             Comment=Automatic keyboard layout switcher and typo corrector\n\
             Exec={}\n\
             Icon=retypr\n\
             Terminal=false\n\
             Categories=Utility;\n\
             StartupNotify=false\n\
             X-GNOME-Autostart-enabled=true\n",
            desktop_quote(&exe.to_string_lossy())
        )
    }

    /// First argument of the `Exec=` line, with the Desktop Entry quoting removed.
    fn exec_path(text: &str) -> Option<PathBuf> {
        let line = text.lines().find_map(|l| l.strip_prefix("Exec="))?.trim();
        let mut out = String::new();
        let mut chars = line.chars();
        match chars.next()? {
            '"' => {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            let next = chars.next()?;
                            out.push(next);
                        }
                        '%' => {
                            if chars.next() != Some('%') {
                                return None;
                            }
                            out.push('%');
                        }
                        _ => out.push(c),
                    }
                }
            }
            _ => {
                out.push(line.chars().next()?);
                for c in chars {
                    if c.is_whitespace() {
                        break;
                    }
                    out.push(c);
                }
                out = out.replace("%%", "%");
            }
        }
        (!out.is_empty()).then(|| PathBuf::from(out))
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        }
    }

    /// Is autostart enabled for THIS copy of the program?
    pub fn is_enabled() -> bool {
        let (Ok(p), Ok(exe)) = (desktop_path(), exe_path()) else { return false };
        fs::read_to_string(p).ok().and_then(|t| exec_path(&t)).is_some_and(|exec| same_file(&exec, &exe))
    }

    pub fn set(on: bool) -> io::Result<()> {
        let p = desktop_path()?;
        if on {
            if let Some(dir) = p.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&p, desktop_entry(&exe_path()?))
        } else {
            match fs::remove_file(&p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
    }

    /// The app may have been moved: keep the autostart entry pointing at this copy.
    pub fn refresh_if_enabled() {
        if let Ok(p) = desktop_path() {
            if p.exists() && !is_enabled() {
                let _ = set(true);
            }
        }
    }
}
