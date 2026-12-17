//! Configurable hotkeys: parsing strings like "Ctrl+Alt+F12" or "DoubleCtrl" and looking up the action
//! for a key press / a double tap of a modifier.
use crate::config::HotkeysConfig;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// convert the last word (press again: the next layout)
    Word,
    /// convert the selected text
    Selection,
    /// turn auto-switching on/off globally
    ToggleAuto,
    /// turn auto-switching on/off for the current app
    ToggleApp,
}

/// A modifier that can also be used as a double-tap shortcut.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Meta,
}

impl Modifier {
    pub const ALL: [Modifier; 4] = [Modifier::Ctrl, Modifier::Alt, Modifier::Shift, Modifier::Meta];

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "ctrl" | "control" => Some(Modifier::Ctrl),
            "alt" | "option" | "opt" => Some(Modifier::Alt),
            "shift" => Some(Modifier::Shift),
            "win" | "meta" | "cmd" | "command" | "super" => Some(Modifier::Meta),
            _ => None,
        }
    }

    pub fn pretty(self) -> &'static str {
        match self {
            Modifier::Ctrl => "Ctrl",
            Modifier::Alt => "Alt",
            Modifier::Shift => "Shift",
            Modifier::Meta => "Win",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Modifier::Ctrl => 0,
            Modifier::Alt => 1,
            Modifier::Shift => 2,
            Modifier::Meta => 3,
        }
    }
}

pub const LETTERS: &str = "abcdefghijklmnopqrstuvwxyz";
pub const DIGITS: &str = "0123456789";
pub const FKEYS: [&str; 24] = [
    "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "f13", "f14", "f15",
    "f16", "f17", "f18", "f19", "f20", "f21", "f22", "f23", "f24",
];
const FIXED: &[&str] = &[
    "pause", "break", "scrolllock", "capslock", "insert", "delete", "home", "end", "pageup",
    "pagedown", "printscreen", "menu", "space", "backspace", "tab", "enter", "escape", "left",
    "right", "up", "down", "grave", "minus", "equals", "openbracket", "closebracket", "backslash",
    "semicolon", "quote", "comma", "period", "slash", "plus",
];

/// Map a key name (aliases allowed) to its canonical static name.
pub fn canonical(name: &str) -> Option<&'static str> {
    let n = name.trim().to_lowercase().replace(' ', "");
    let canon: String = match n.as_str() {
        "esc" => "escape".into(),
        "return" => "enter".into(),
        "del" => "delete".into(),
        "ins" => "insert".into(),
        "pgup" => "pageup".into(),
        "pgdn" => "pagedown".into(),
        "scroll" => "scrolllock".into(),
        "caps" => "capslock".into(),
        "prtsc" | "prtscn" | "printscr" => "printscreen".into(),
        "apps" => "menu".into(),
        "cancel" => "break".into(),
        "`" | "tilde" | "backtick" => "grave".into(),
        "-" => "minus".into(),
        "=" => "equals".into(),
        "[" => "openbracket".into(),
        "]" => "closebracket".into(),
        "\\" => "backslash".into(),
        ";" => "semicolon".into(),
        "'" => "quote".into(),
        "," => "comma".into(),
        "." => "period".into(),
        "/" => "slash".into(),
        _ => n,
    };
    if let Some(k) = FIXED.iter().chain(FKEYS.iter()).copied().find(|k| *k == canon) {
        return Some(k);
    }
    if canon.len() == 1 {
        if let Some(i) = LETTERS.find(canon.as_str()) {
            return Some(&LETTERS[i..i + 1]);
        }
        if let Some(i) = DIGITS.find(canon.as_str()) {
            return Some(&DIGITS[i..i + 1]);
        }
    }
    None
}

/// A shortcut is either a normal key combination or a double tap of one modifier.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Hotkey {
    Chord { ctrl: bool, alt: bool, shift: bool, meta: bool, key: &'static str },
    Double(Modifier),
}

impl Default for Hotkey {
    fn default() -> Self {
        Self::Chord { ctrl: false, alt: false, shift: false, meta: false, key: "" }
    }
}

/// All supported key names (for the drop-down in the settings).
pub fn all_keys() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = FIXED.iter().chain(FKEYS.iter()).copied().collect();
    for i in 0..26 {
        v.push(&LETTERS[i..i + 1]);
    }
    for i in 0..10 {
        v.push(&DIGITS[i..i + 1]);
    }
    v
}

/// Display name of a key: "pause" -> "Pause", "scrolllock" -> "ScrollLock", "f5" -> "F5", "a" -> "A".
pub fn pretty(k: &str) -> String {
    match k {
        "scrolllock" => "ScrollLock".into(),
        "capslock" => "CapsLock".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "printscreen" => "PrintScreen".into(),
        "minus" => "-".into(),
        "equals" => "=".into(),
        "openbracket" => "[".into(),
        "closebracket" => "]".into(),
        "backslash" => "\\".into(),
        "semicolon" => ";".into(),
        "quote" => "'".into(),
        "comma" => ",".into(),
        "period" => ".".into(),
        "slash" => "/".into(),
        "plus" => "+".into(),
        _ if k.len() == 1 => k.to_uppercase(),
        _ if k.len() > 1 && k.starts_with('f') && k[1..].chars().all(|c| c.is_ascii_digit()) => k.to_uppercase(),
        _ => {
            let mut c = k.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        }
    }
}

/// Name for config.toml: "pause" -> "Pause", "scrolllock" -> "ScrollLock", "minus" -> "Minus",
/// "plus" -> "Plus", "f5" -> "F5", "a" -> "A".
pub fn config_name(k: &str) -> String {
    match k {
        "scrolllock" => "ScrollLock".into(),
        "capslock" => "CapsLock".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "printscreen" => "PrintScreen".into(),
        "openbracket" => "OpenBracket".into(),
        "closebracket" => "CloseBracket".into(),
        _ if k.len() == 1 => k.to_uppercase(),
        _ if k.len() > 1 && k.starts_with('f') && k[1..].chars().all(|c| c.is_ascii_digit()) => k.to_uppercase(),
        _ => {
            let mut c = k.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        }
    }
}

impl Hotkey {
    pub fn chord(ctrl: bool, alt: bool, shift: bool, meta: bool, key: &'static str) -> Self {
        Self::Chord { ctrl, alt, shift, meta, key }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Chord { key, .. } => key.is_empty(),
            Self::Double(_) => false,
        }
    }

    /// String for config.toml: "Ctrl+Alt+Pause", "DoubleCtrl".
    pub fn to_config_string(&self) -> String {
        match self {
            Self::Chord { ctrl, alt, shift, meta, key } => {
                let mut p: Vec<String> = vec![];
                if *ctrl { p.push("Ctrl".into()); }
                if *alt { p.push("Alt".into()); }
                if *shift { p.push("Shift".into()); }
                if *meta { p.push("Win".into()); }
                p.push(config_name(key));
                p.join("+")
            }
            Self::Double(m) => format!("Double{}", m.pretty()),
        }
    }

    /// Keycap parts for the settings window.
    pub fn display_parts(&self) -> Vec<String> {
        match self {
            Self::Chord { ctrl, alt, shift, meta, key } => {
                let mut p: Vec<String> = vec![];
                if *ctrl { p.push("Ctrl".into()); }
                if *alt { p.push("Alt".into()); }
                if *shift { p.push("Shift".into()); }
                if *meta { p.push("Win".into()); }
                p.push(pretty(key));
                p
            }
            Self::Double(m) => vec![m.pretty().to_string(), m.pretty().to_string()],
        }
    }

    pub fn parse(s: &str) -> Result<Hotkey, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("empty shortcut".into());
        }

        // Double taps can be written as "DoubleCtrl", "Ctrl+Ctrl" or "Ctrl Ctrl".
        let compact: String = trimmed
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '+' | '-' | '_'))
            .collect::<String>()
            .to_lowercase();
        let double = match compact.as_str() {
            "doublectrl" | "ctrlctrl" | "2xctrl" | "doublecontrol" | "controlcontrol" => Some(Modifier::Ctrl),
            "doublealt" | "altalt" | "2xalt" | "doubleoption" | "optionoption" => Some(Modifier::Alt),
            "doubleshift" | "shiftshift" | "2xshift" => Some(Modifier::Shift),
            "doublewin" | "winwin" | "doublemeta" | "metameta" | "doublecmd" | "cmdcmd" | "doublesuper"
            | "supersuper" => Some(Modifier::Meta),
            _ => None,
        };
        if let Some(m) = double {
            return Ok(Hotkey::Double(m));
        }

        let parts: Vec<&str> = s.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
        if parts.len() == 2 {
            if let (Some(a), Some(b)) = (Modifier::from_name(parts[0]), Modifier::from_name(parts[1])) {
                if a == b {
                    return Ok(Hotkey::Double(a));
                }
            }
        }
        let Some((&key_name, mods)) = parts.split_last() else {
            return Err("empty shortcut".into());
        };
        let mut h = Hotkey::Chord { ctrl: false, alt: false, shift: false, meta: false, key: "" };
        if let Hotkey::Chord { ctrl, alt, shift, meta, key: key_field } = &mut h {
            for m in mods {
                match m.to_lowercase().as_str() {
                    "ctrl" | "control" => *ctrl = true,
                    "alt" | "option" | "opt" => *alt = true,
                    "shift" => *shift = true,
                    "win" | "meta" | "cmd" | "command" | "super" => *meta = true,
                    other => return Err(format!("unknown modifier \"{other}\"")),
                }
            }
            *key_field = canonical(key_name).ok_or_else(|| format!("unknown key \"{key_name}\""))?;
        }
        Ok(h)
    }

    pub fn matches(&self, key: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> bool {
        matches!(
            self,
            Self::Chord { ctrl: c, alt: a, shift: s, meta: m, key: k }
                if *k == key && *c == ctrl && *a == alt && *s == shift && *m == meta
        )
    }
}

pub struct Bindings(Vec<(Hotkey, Action)>);

impl Bindings {
    /// Returns the bindings and a list of warnings (broken or duplicate shortcuts fall back to the defaults).
    pub fn from_config(c: &HotkeysConfig) -> (Self, Vec<String>) {
        let d = HotkeysConfig::default();
        let items = [
            ("convert_word", &c.convert_word, &d.convert_word, Action::Word),
            ("convert_selection", &c.convert_selection, &d.convert_selection, Action::Selection),
            ("toggle_auto", &c.toggle_auto, &d.toggle_auto, Action::ToggleAuto),
            ("toggle_app_auto", &c.toggle_app_auto, &d.toggle_app_auto, Action::ToggleApp),
        ];
        let (mut list, mut warns): (Vec<(Hotkey, Action)>, Vec<String>) = (vec![], vec![]);
        for (name, text, default, action) in items {
            let hk = match Hotkey::parse(text) {
                Ok(h) => h,
                Err(e) => {
                    warns.push(format!("hotkeys.{name} = \"{text}\": {e}. Using \"{default}\" instead."));
                    Hotkey::parse(default).expect("default hotkey")
                }
            };
            if let Some((_, other)) = list.iter().find(|(h, _)| *h == hk) {
                warns.push(format!("hotkeys.{name}: shortcut already used by {other:?}, skipped."));
                continue;
            }
            list.push((hk, action));
        }
        (Self(list), warns)
    }

    pub fn find(&self, key: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Option<Action> {
        self.0.iter().find(|(h, _)| h.matches(key, ctrl, alt, shift, meta)).map(|(_, a)| *a)
    }

    pub fn find_double(&self, modifier: Modifier) -> Option<Action> {
        self.0
            .iter()
            .find(|(h, _)| matches!(h, Hotkey::Double(m) if *m == modifier))
            .map(|(_, a)| *a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ok() {
        let h = Hotkey::parse("Shift+Pause").unwrap();
        assert!(h.matches("pause", false, false, true, false));
        let h = Hotkey::parse(" ctrl + ALT + f12 ").unwrap();
        assert!(h.matches("f12", true, true, false, false));
        assert_eq!(Hotkey::parse("Esc").unwrap().to_config_string(), "Escape");
        assert_eq!(Hotkey::parse("Win+Scroll Lock").unwrap().to_config_string(), "Win+ScrollLock");
        assert_eq!(Hotkey::parse("Ctrl+K").unwrap().to_config_string(), "Ctrl+K");
        assert_eq!(Hotkey::parse("Ctrl+Break").unwrap().to_config_string(), "Ctrl+Break");
    }

    #[test]
    fn parse_double_modifiers() {
        for (text, modifier) in [
            ("DoubleCtrl", Modifier::Ctrl),
            ("double ctrl", Modifier::Ctrl),
            ("Ctrl+Ctrl", Modifier::Ctrl),
            ("Ctrl Ctrl", Modifier::Ctrl),
            ("DoubleShift", Modifier::Shift),
            ("Shift+Shift", Modifier::Shift),
            ("DoubleAlt", Modifier::Alt),
            ("Alt+Alt", Modifier::Alt),
            ("DoubleWin", Modifier::Meta),
            ("Meta+Meta", Modifier::Meta),
            ("Command+Command", Modifier::Meta),
        ] {
            assert_eq!(Hotkey::parse(text).unwrap(), Hotkey::Double(modifier), "{text}");
        }
        assert_eq!(Hotkey::Double(Modifier::Ctrl).to_config_string(), "DoubleCtrl");
        assert_eq!(Hotkey::Double(Modifier::Alt).to_config_string(), "DoubleAlt");
        assert_eq!(Hotkey::Double(Modifier::Meta).to_config_string(), "DoubleWin");
        assert!(!Hotkey::Double(Modifier::Ctrl).matches("ctrl", false, false, false, false));
    }

    #[test]
    fn parse_err() {
        assert!(Hotkey::parse("").is_err());
        assert!(Hotkey::parse("Ctrl+").is_err());
        assert!(Hotkey::parse("Foo+Pause").is_err());
        assert!(Hotkey::parse("Ctrl+Banana").is_err());
    }

    #[test]
    fn to_string_roundtrip() {
        for s in [
            "Pause",
            "Shift+Pause",
            "Ctrl+Alt+F12",
            "Alt+Shift+ScrollLock",
            "Win+K",
            "Ctrl+PageUp",
            "Ctrl+5",
            "Ctrl+Minus",
            "Ctrl+Shift+Equals",
            "Alt+Semicolon",
        ] {
            assert_eq!(Hotkey::parse(s).unwrap().to_config_string(), s);
        }
        assert_eq!(all_keys().len(), 33 + 24 + 26 + 10);
        assert!(all_keys().iter().all(|k| canonical(k) == Some(*k)));
    }

    #[test]
    fn punctuation_aliases() {
        for (alias, name) in [
            ("-", "minus"),
            ("=", "equals"),
            ("[", "openbracket"),
            ("]", "closebracket"),
            ("\\", "backslash"),
            (";", "semicolon"),
            ("'", "quote"),
            (",", "comma"),
            (".", "period"),
            ("/", "slash"),
        ] {
            assert_eq!(canonical(alias), Some(name), "{alias}");
        }
    }

    #[test]
    fn exact_modifiers() {
        let h = Hotkey::parse("Pause").unwrap();
        assert!(h.matches("pause", false, false, false, false));
        assert!(!h.matches("pause", false, false, true, false)); // Shift+Pause is a different shortcut
    }

    #[test]
    fn defaults_are_valid_and_distinct() {
        // the defaults differ per OS (Pause-based on Windows/Linux, Ctrl+Alt+letter on macOS)
        let d = HotkeysConfig::default();
        let (b, warns) = Bindings::from_config(&d);
        assert!(warns.is_empty(), "{warns:?}");
        for (text, action) in [
            (&d.convert_word, Action::Word),
            (&d.convert_selection, Action::Selection),
            (&d.toggle_auto, Action::ToggleAuto),
            (&d.toggle_app_auto, Action::ToggleApp),
        ] {
            let h = Hotkey::parse(text).unwrap();
            match h {
                Hotkey::Chord { key, ctrl, alt, shift, meta } => {
                    assert_eq!(b.find(key, ctrl, alt, shift, meta), Some(action), "{text}");
                }
                Hotkey::Double(m) => assert_eq!(b.find_double(m), Some(action), "{text}"),
            }
        }
    }

    #[test]
    fn double_modifier_binding_is_found() {
        let mut c = HotkeysConfig::default();
        c.convert_selection = "DoubleCtrl".into();
        let (b, warns) = Bindings::from_config(&c);
        assert!(warns.is_empty(), "{warns:?}");
        assert_eq!(b.find_double(Modifier::Ctrl), Some(Action::Selection));
        assert_eq!(b.find_double(Modifier::Alt), None);
    }

    #[test]
    fn mac_style_modifier_names() {
        let h = Hotkey::parse("Ctrl+Option+Command+Z").unwrap();
        assert!(h.matches("z", true, true, false, true));
    }

    #[test]
    fn bad_config_falls_back() {
        let mut c = HotkeysConfig::default();
        c.convert_word = "Nope".into();
        let (b, warns) = Bindings::from_config(&c);
        assert_eq!(warns.len(), 1);
        let d = Hotkey::parse(&HotkeysConfig::default().convert_word).unwrap();
        match d {
            Hotkey::Chord { key, ctrl, alt, shift, meta } => {
                assert_eq!(b.find(key, ctrl, alt, shift, meta), Some(Action::Word));
            }
            Hotkey::Double(m) => assert_eq!(b.find_double(m), Some(Action::Word)),
        }
    }
}
