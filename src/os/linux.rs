//! Native Linux backend.
//!
//! Keyboard events are read directly from `/dev/input/event*` (evdev), so no X11 grab or uinput is
//! needed. Layout switching uses the COSMIC Wayland protocol (`zcosmic_keyboard_layout_manager_v1`)
//! when available and falls back to X11 XKB. Text conversion and the characters typed by physical
//! keys are computed with libxkbcommon from the system's real XKB layout configuration. Synthetic
//! input goes through an X11 backend (enigo) or, on Wayland, a uinput virtual keyboard that the
//! compositor treats as a normal keyboard (so the active layout group is preserved); clipboard
//! handling uses arboard.

use super::{caret_plan, AfterConvert, KeyEvent, LayoutId, Step, K};
use crate::{lang::Lang, layout_map};
use anyhow::{anyhow, bail, Result};
use enigo::{Direction, Enigo, Key, Keyboard, Settings};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
        Condvar, Mutex, OnceLock,
    },
    thread::sleep,
    time::{Duration, Instant},
};
use xkbcommon::xkb::{self, Keycode, KeyDirection};

// ───────────────────────── Wayland COSMIC layout protocol ─────────────────────────

mod cosmic_proto {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("src/os/cosmic-keyboard-layout-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("src/os/cosmic-keyboard-layout-unstable-v1.xml");
}

use cosmic_proto::zcosmic_keyboard_layout_manager_v1::ZcosmicKeyboardLayoutManagerV1;
use cosmic_proto::zcosmic_keyboard_layout_v1::{self as cl, ZcosmicKeyboardLayoutV1};
use wayland_client::{
    backend::WaylandError,
    protocol::{wl_keyboard, wl_registry, wl_seat},
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};

static CURRENT_GROUP: AtomicU32 = AtomicU32::new(0);
static PHYS_MODS: AtomicU32 = AtomicU32::new(0);
static QUIT: AtomicBool = AtomicBool::new(false);

/// Set when an action is about to replace text. The input loop grabs the physical keyboard(s)
/// before the next key event, so nothing the user types can land in the middle of the synthetic
/// erase/retype sequence.
static CAPTURE_PRE_REQUEST: AtomicBool = AtomicBool::new(false);
/// True while physical key events are being collected for replay after a replacement.
static CAPTURE_BUFFERING: AtomicBool = AtomicBool::new(false);
/// Write end of the self-pipe that wakes the input loop when a worker requests/ends a capture.
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);

// ───────────────────────── XKB configuration ─────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct XkbConfig {
    rules: String,
    model: String,
    layout: String,
    variant: String,
    options: Option<String>,
}

impl Default for XkbConfig {
    fn default() -> Self {
        Self {
            rules: "evdev".into(),
            model: "pc105".into(),
            layout: "us".into(),
            variant: String::new(),
            options: None,
        }
    }
}

impl XkbConfig {
    fn normalized(mut self) -> Self {
        self.rules = if self.rules.trim().is_empty() { "evdev".into() } else { self.rules.trim().into() };
        self.model = if self.model.trim().is_empty() { "pc105".into() } else { self.model.trim().into() };
        let layouts: Vec<String> = self
            .layout
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let n = layouts.len().max(1);
        self.layout = if layouts.is_empty() { "us".into() } else { layouts.join(",") };
        let mut variants: Vec<String> = self.variant.split(',').map(|s| s.trim().to_string()).collect();
        while variants.len() < n {
            variants.push(String::new());
        }
        variants.truncate(n);
        self.variant = if variants.iter().all(|s| s.is_empty()) { String::new() } else { variants.join(",") };
        self.options = self.options.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
enum RonValue {
    Str(String),
    Opt(Option<Box<RonValue>>),
    Other,
}

struct RonParser {
    chars: Vec<char>,
    pos: usize,
}

impl RonParser {
    fn new(s: &str) -> Self {
        Self { chars: s.chars().collect(), pos: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn skip_ws(&mut self) {
        loop {
            while self.peek().is_some_and(|c| c.is_whitespace()) {
                self.pos += 1;
            }
            if self.peek() != Some('/') {
                break;
            }
            match self.chars.get(self.pos + 1).copied() {
                Some('/') => {
                    self.pos += 2;
                    while let Some(c) = self.next() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                Some('*') => {
                    self.pos += 2;
                    let mut depth = 1usize;
                    while depth > 0 && self.pos < self.chars.len() {
                        if self.chars[self.pos] == '/' && self.chars.get(self.pos + 1) == Some(&'*') {
                            depth += 1;
                            self.pos += 2;
                        } else if self.chars[self.pos] == '*' && self.chars.get(self.pos + 1) == Some(&'/') {
                            depth -= 1;
                            self.pos += 2;
                        } else {
                            self.pos += 1;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        self.skip_ws();
        if self.next() == Some(c) {
            Ok(())
        } else {
            Err(format!("expected '{c}' at character {}", self.pos))
        }
    }

    fn parse_ident(&mut self) -> String {
        self.skip_ws();
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_') {
            self.pos += 1;
        }
        self.chars[start..self.pos].iter().collect()
    }

    fn skip_string_body(&mut self) -> Result<(), String> {
        loop {
            match self.next() {
                Some('"') => return Ok(()),
                Some('\\') => {
                    if self.next().is_none() {
                        return Err("unterminated escape".into());
                    }
                }
                Some(_) => {}
                None => return Err("unterminated string".into()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect('"')?;
        let mut out = String::new();
        loop {
            let Some(c) = self.next() else { return Err("unterminated string".into()) };
            match c {
                '"' => return Ok(out),
                '\\' => {
                    let Some(e) = self.next() else { return Err("unterminated escape".into()) };
                    match e {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '0' => out.push('\0'),
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        '\'' => out.push('\''),
                        'u' => {
                            let hex = if self.peek() == Some('{') {
                                self.next();
                                let start = self.pos;
                                while self.peek().is_some_and(|c| c != '}') {
                                    self.pos += 1;
                                }
                                let h: String = self.chars[start..self.pos].iter().collect();
                                if self.next() != Some('}') {
                                    return Err("unterminated unicode escape".into());
                                }
                                h
                            } else {
                                let start = self.pos;
                                for _ in 0..4 {
                                    if self.peek().is_some() {
                                        self.pos += 1;
                                    }
                                }
                                self.chars[start..self.pos].iter().collect()
                            };
                            let cp = u32::from_str_radix(hex.trim(), 16).map_err(|_| "bad unicode escape")?;
                            out.push(char::from_u32(cp).ok_or("invalid unicode codepoint")?);
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
    }

    fn skip_balanced(&mut self) -> Result<(), String> {
        self.skip_ws();
        let first = self.next().ok_or("unexpected end of input")?;
        let close = match first {
            '(' => ')',
            '[' => ']',
            '{' => '}',
            _ => return Err("expected an opening bracket".into()),
        };
        let mut stack = vec![close];
        while let Some(top) = stack.last().copied() {
            let Some(c) = self.next() else { return Err("unterminated bracket".into()) };
            match c {
                '"' => self.skip_string_body()?,
                '(' => stack.push(')'),
                '[' => stack.push(']'),
                '{' => stack.push('}'),
                ')' | ']' | '}' => {
                    if c != top {
                        return Err("mismatched brackets".into());
                    }
                    stack.pop();
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn skip_token(&mut self) -> Result<(), String> {
        self.skip_ws();
        let start = self.pos;
        while let Some(c) = self.peek() {
            if matches!(c, ',' | ')' | '}' | ']') {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            Err("expected a value".into())
        } else {
            Ok(())
        }
    }

    fn parse_value(&mut self) -> Result<RonValue, String> {
        self.skip_ws();
        match self.peek() {
            Some('"') => Ok(RonValue::Str(self.parse_string()?)),
            Some('(') | Some('[') | Some('{') => {
                self.skip_balanced()?;
                Ok(RonValue::Other)
            }
            Some(c) if !(c.is_alphanumeric() || c == '_') => {
                self.skip_token()?;
                Ok(RonValue::Other)
            }
            Some(_) => {
                let ident = self.parse_ident();
                match ident.as_str() {
                    "Some" => {
                        self.expect('(')?;
                        let v = self.parse_value()?;
                        self.expect(')')?;
                        Ok(RonValue::Opt(Some(Box::new(v))))
                    }
                    "None" => Ok(RonValue::Opt(None)),
                    "" => {
                        self.skip_token()?;
                        Ok(RonValue::Other)
                    }
                    _ => {
                        // Numbers, booleans, enum variants. Skip optional trailing arguments/fields.
                        self.skip_ws();
                        if matches!(self.peek(), Some('(') | Some('[') | Some('{')) {
                            self.skip_balanced()?;
                        }
                        // A number or identifier can be followed by more characters that the
                        // identifier parser already consumed (e.g. negative numbers are handled
                        // above by the non-alphanumeric branch).
                        Ok(RonValue::Other)
                    }
                }
            }
            None => Err("unexpected end of input".into()),
        }
    }
}

fn parse_ron_record(text: &str) -> Result<HashMap<String, RonValue>, String> {
    let mut p = RonParser::new(text);
    p.skip_ws();
    p.expect('(')?;
    let mut fields = HashMap::new();
    loop {
        p.skip_ws();
        if p.peek() == Some(')') {
            p.next();
            break;
        }
        let name = p.parse_ident();
        if name.is_empty() {
            return Err(format!("expected a field name at character {}", p.pos));
        }
        p.expect(':')?;
        let value = p.parse_value()?;
        fields.insert(name, value);
        p.skip_ws();
        match p.peek() {
            Some(',') => {
                p.next();
            }
            Some(')') => {
                p.next();
                break;
            }
            None => return Err("unterminated record".into()),
            Some(c) => return Err(format!("unexpected '{c}' at character {}", p.pos)),
        }
    }
    p.skip_ws();
    if p.peek().is_some() {
        return Err("trailing characters after the record".into());
    }
    Ok(fields)
}

fn parse_xkb_ron(text: &str) -> Result<XkbConfig, String> {
    let fields = parse_ron_record(text)?;
    let mut cfg = XkbConfig::default();
    if let Some(RonValue::Str(s)) = fields.get("rules") {
        cfg.rules = s.clone();
    }
    if let Some(RonValue::Str(s)) = fields.get("model") {
        cfg.model = s.clone();
    }
    if let Some(RonValue::Str(s)) = fields.get("layout") {
        cfg.layout = s.clone();
    }
    if let Some(RonValue::Str(s)) = fields.get("variant") {
        cfg.variant = s.clone();
    }
    match fields.get("options") {
        Some(RonValue::Opt(None)) => cfg.options = None,
        Some(RonValue::Opt(Some(v))) => {
            if let RonValue::Str(s) = &**v {
                cfg.options = Some(s.clone());
            }
        }
        Some(RonValue::Str(s)) => cfg.options = Some(s.clone()),
        _ => {}
    }
    Ok(cfg.normalized())
}

fn parse_setxkbmap_query(text: &str) -> Option<XkbConfig> {
    let mut cfg = XkbConfig::default();
    let mut found = false;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match key.trim() {
            "rules" if !value.is_empty() => cfg.rules = value.into(),
            "model" if !value.is_empty() => cfg.model = value.into(),
            "layout" if !value.is_empty() => {
                cfg.layout = value.into();
                found = true;
            }
            "variant" => cfg.variant = value.into(),
            "options" if !value.is_empty() && value != "n/a" => cfg.options = Some(value.into()),
            _ => {}
        }
    }
    found.then(|| cfg.normalized())
}

fn cosmic_xkb_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("cosmic/com.system76.CosmicComp/v1/xkb_config"))
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn load_xkb_config() -> XkbConfig {
    if let Some(path) = cosmic_xkb_config_path() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            match parse_xkb_ron(&text) {
                Ok(cfg) => return cfg,
                Err(e) => log::warn!("could not parse {}: {e}", path.display()),
            }
        } else {
            log::debug!("COSMIC xkb config {} is not readable; falling back", path.display());
        }
    }
    if let Some(layout) = env_nonempty("XKB_DEFAULT_LAYOUT") {
        return XkbConfig {
            rules: env_nonempty("XKB_DEFAULT_RULES").unwrap_or_else(|| "evdev".into()),
            model: env_nonempty("XKB_DEFAULT_MODEL").unwrap_or_else(|| "pc105".into()),
            layout,
            variant: env_nonempty("XKB_DEFAULT_VARIANT").unwrap_or_default(),
            options: env_nonempty("XKB_DEFAULT_OPTIONS"),
        }
        .normalized();
    }
    if let Ok(out) = std::process::Command::new("setxkbmap").arg("-query").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(cfg) = parse_setxkbmap_query(&text) {
                return cfg;
            }
        }
    }
    XkbConfig::default()
}

// ───────────────────────── layouts, languages, conversion ─────────────────────────

struct LayoutModel {
    layouts: Vec<String>,
    langs: Vec<Option<Lang>>,
    pairs: Vec<Vec<Option<HashMap<char, char>>>>,
    /// For each layout: character -> (evdev keycode, shift level) for synthetic typing.
    typing: Vec<HashMap<char, (u16, u8)>>,
}

static MODEL: OnceLock<LayoutModel> = OnceLock::new();

fn layout_to_lang(code: &str) -> Option<Lang> {
    let c = code.trim().to_lowercase();
    let lang = match c.as_str() {
        "us" | "gb" | "au" | "nz" | "ie" | "en" => "en",
        "ru" => "ru",
        "ua" | "uk" => "uk",
        "by" => "be",
        "cz" | "cs" => "cs",
        "dk" | "da" => "da",
        "gr" | "el" => "el",
        "se" | "sv" => "sv",
        "de" | "at" | "ch" => "de",
        "fr" => "fr",
        "nl" => "nl",
        "es" => "es",
        "it" => "it",
        "pt" | "br" => "pt",
        "pl" => "pl",
        "ro" => "ro",
        "bg" => "bg",
        "sk" => "sk",
        "hr" => "hr",
        "si" => "sl",
        "mk" => "mk",
        "sq" => "sq",
        "tr" => "tr",
        "az" => "az",
        "ge" | "ka" => "ka",
        "am" | "hy" => "hy",
        "kz" | "kk" => "kk",
        "kg" | "ky" => "ky",
        "mn" => "mn",
        "ara" | "ar" => "ar",
        "ir" | "fa" => "fa",
        "il" | "he" => "he",
        "jp" | "ja" => "ja",
        "kr" | "ko" => "ko",
        "cn" | "tw" | "zh" => "zh",
        "th" => "th",
        "vn" | "vi" => "vi",
        "in" | "hi" => "hi",
        "ca" => "fr",
        "be" => "fr",
        "fi" => "fi",
        "is" => "is",
        "no" => "no",
        "ee" => "et",
        "lv" => "lv",
        "lt" => "lt",
        "hu" => "hu",
        other => other,
    };
    Lang::from_code(lang)
}

fn compile_keymap(ctx: &xkb::Context, cfg: &XkbConfig) -> Option<xkb::Keymap> {
    xkb::Keymap::new_from_names(
        ctx,
        cfg.rules.as_str(),
        cfg.model.as_str(),
        cfg.layout.as_str(),
        cfg.variant.as_str(),
        cfg.options.clone(),
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
}

fn build_model_from_config(cfg: &XkbConfig) -> LayoutModel {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = compile_keymap(&ctx, cfg).or_else(|| {
        log::warn!(
            "could not compile XKB keymap (rules={:?}, model={:?}, layout={:?}, variant={:?}, options={:?}); trying defaults",
            cfg.rules, cfg.model, cfg.layout, cfg.variant, cfg.options
        );
        compile_keymap(&ctx, &XkbConfig::default())
    });
    let Some(keymap) = keymap else {
        log::warn!("could not compile any XKB keymap; text conversion is disabled");
        return LayoutModel {
            layouts: vec!["us".into()],
            langs: vec![Some(Lang::EN)],
            pairs: vec![vec![None]],
            typing: vec![HashMap::new()],
        };
    };
    let n = (keymap.num_layouts() as usize).max(1);
    let names: Vec<String> = cfg.layout.split(',').map(|s| s.trim().to_lowercase()).collect();
    let layouts: Vec<String> = (0..n).map(|i| names.get(i).cloned().unwrap_or_default()).collect();
    let langs: Vec<Option<Lang>> = layouts.iter().map(|s| layout_to_lang(s)).collect();

    let min = keymap.min_keycode().raw();
    let max = keymap.max_keycode().raw();
    let mut slots: Vec<BTreeMap<(u32, u32), char>> = vec![BTreeMap::new(); n];
    for raw in min..=max {
        let kc = Keycode::new(raw);
        let layouts_for_key = keymap.num_layouts_for_key(kc) as usize;
        if layouts_for_key == 0 {
            continue;
        }
        for (l, slot) in slots.iter_mut().enumerate().take(n) {
            // A key may be defined in fewer groups than the keymap has (Space, digits, ...).
            // xkbcommon then uses the first group for the missing layouts, so do the same here:
            // otherwise those characters would be missing from the typing map of the other layouts.
            let group = if l < layouts_for_key { l as u32 } else { 0 };
            let levels = keymap.num_levels_for_key(kc, group).min(4);
            for level in 0..levels {
                let syms = keymap.key_get_syms_by_level(kc, group, level);
                if syms.len() != 1 {
                    continue;
                }
                // xkb_keysym_to_utf8's length includes the trailing NUL, and this binding keeps it.
                let s = xkb::keysym_to_utf8(syms[0]);
                let s = s.trim_end_matches('\0');
                let mut it = s.chars();
                if let (Some(c), None) = (it.next(), it.next()) {
                    if !c.is_control() {
                        slot.entry((raw, level)).or_insert(c);
                    }
                }
            }
        }
    }
    let mut pairs: Vec<Vec<Option<HashMap<char, char>>>> = vec![vec![None; n]; n];
    for from in 0..n {
        for to in 0..n {
            if from == to {
                continue;
            }
            let mut map = HashMap::new();
            for (&key, &c) in &slots[from] {
                if let Some(&target) = slots[to].get(&key) {
                    if target != c {
                        map.entry(c).or_insert(target);
                    }
                }
            }
            pairs[from][to] = Some(map);
        }
    }
    let mut typing: Vec<HashMap<char, (u16, u8)>> = vec![HashMap::new(); n];
    for (l, slot) in slots.iter().enumerate() {
        for (&(raw, level), &c) in slot {
            // X11 keycodes are evdev keycodes + 8 (evdev 0 is KEY_RESERVED).
            if raw >= 9 {
                typing[l].entry(c).or_insert(((raw - 8) as u16, level as u8));
            }
        }
    }
    LayoutModel { layouts, langs, pairs, typing }
}

fn model() -> &'static LayoutModel {
    MODEL.get_or_init(|| build_model_from_config(&load_xkb_config()))
}

pub fn layouts() -> Vec<LayoutId> {
    (0..model().layouts.len()).map(|i| i as LayoutId).collect()
}

pub fn next_layout(id: LayoutId) -> LayoutId {
    let n = model().layouts.len();
    if n <= 1 {
        return id;
    }
    if id < 0 {
        return 0;
    }
    (((id as usize % n) + 1) % n) as isize
}

pub fn layout_lang(id: LayoutId) -> Option<Lang> {
    if id < 0 {
        return None;
    }
    model().langs.get(id as usize).copied().flatten()
}

pub fn installed_languages() -> Vec<Lang> {
    let mut out = Vec::new();
    for l in model().langs.iter().flatten() {
        if !out.contains(l) {
            out.push(*l);
        }
    }
    out
}

pub fn convert(text: &str, from: LayoutId, to: LayoutId) -> String {
    if from == to || from < 0 || to < 0 {
        return text.to_string();
    }
    let m = model();
    let (f, t) = (from as usize, to as usize);
    if let Some(Some(map)) = m.pairs.get(f).and_then(|row| row.get(t)) {
        return text.chars().map(|c| *map.get(&c).unwrap_or(&c)).collect();
    }
    match (m.langs.get(f).copied().flatten(), m.langs.get(t).copied().flatten()) {
        (Some(lf), Some(lt)) => layout_map::convert_between(text, lf, lt),
        _ => text.to_string(),
    }
}

// ───────────────────────── layout backend (COSMIC Wayland / X11) ─────────────────────────

enum Cmd {
    Switch { group: u32, ack: Sender<bool> },
}

struct X11Conn {
    display: *mut x11::xlib::Display,
}

unsafe impl Send for X11Conn {}

impl Drop for X11Conn {
    fn drop(&mut self) {
        unsafe { x11::xlib::XCloseDisplay(self.display) };
    }
}

impl X11Conn {
    fn open() -> Result<Self, String> {
        let display = unsafe { x11::xlib::XOpenDisplay(std::ptr::null()) };
        if display.is_null() {
            Err("cannot open the X11 display".into())
        } else {
            Ok(Self { display })
        }
    }

    fn group(&self) -> Option<u32> {
        const XKB_USE_CORE_KBD: std::os::raw::c_uint = 0x0100;
        let mut state: x11::xlib::XkbStateRec = unsafe { std::mem::zeroed() };
        let ok = unsafe { x11::xlib::XkbGetState(self.display, XKB_USE_CORE_KBD, &mut state) };
        (ok == 0).then_some(state.group as u32)
    }

    fn set_group(&self, group: u32) -> Result<(), String> {
        const XKB_USE_CORE_KBD: std::os::raw::c_uint = 0x0100;
        unsafe {
            x11::xlib::XkbLockGroup(self.display, XKB_USE_CORE_KBD, group as std::os::raw::c_uint);
            x11::xlib::XSync(self.display, 0);
        }
        if self.group() == Some(group) {
            Ok(())
        } else {
            Err(format!("X11 did not accept keyboard group {group}"))
        }
    }
}

enum Backend {
    None,
    Cosmic(Mutex<Sender<Cmd>>),
    X11(Mutex<X11Conn>),
}

static BACKEND: OnceLock<Backend> = OnceLock::new();

struct CosmicState {
    manager: Option<ZcosmicKeyboardLayoutManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    layout: Option<ZcosmicKeyboardLayoutV1>,
    group: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CosmicState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(1), qh, ()));
                }
                "zcosmic_keyboard_layout_manager_v1" if state.manager.is_none() => {
                    state.manager = Some(registry.bind::<ZcosmicKeyboardLayoutManagerV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for CosmicState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for CosmicState {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        _: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZcosmicKeyboardLayoutManagerV1, ()> for CosmicState {
    fn event(
        _: &mut Self,
        _: &ZcosmicKeyboardLayoutManagerV1,
        _: cosmic_proto::zcosmic_keyboard_layout_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZcosmicKeyboardLayoutV1, ()> for CosmicState {
    fn event(
        state: &mut Self,
        _: &ZcosmicKeyboardLayoutV1,
        event: cl::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let cl::Event::Group { group } = event;
        state.group = Some(group);
        CURRENT_GROUP.store(group, Ordering::SeqCst);
    }
}

fn watch_group(
    conn: &Connection,
    queue: &mut EventQueue<CosmicState>,
    state: &mut CosmicState,
    target: Option<u32>,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let _ = queue.dispatch_pending(state);
        if let Some(target) = target {
            if CURRENT_GROUP.load(Ordering::SeqCst) == target {
                return true;
            }
        } else if state.group.is_some() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let ms = deadline.saturating_duration_since(now).as_millis().clamp(1, 50) as i32;
        let _ = conn.flush();
        if let Some(guard) = conn.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let r = unsafe { libc::poll(&mut pfd, 1, ms) };
            if r > 0 && (pfd.revents & libc::POLLIN) != 0 {
                if let Err(e) = guard.read() {
                    if let WaylandError::Io(io) = &e {
                        if io.kind() == ErrorKind::WouldBlock {
                            continue;
                        }
                    }
                    log::warn!("COSMIC layout connection closed: {e}");
                    return false;
                }
            }
        }
        if let Err(e) = queue.dispatch_pending(state) {
            log::warn!("COSMIC layout event dispatch failed: {e:?}");
            return false;
        }
        if let Some(target) = target {
            if CURRENT_GROUP.load(Ordering::SeqCst) == target {
                return true;
            }
        } else if state.group.is_some() {
            return true;
        }
    }
}

fn cosmic_layout_thread(rx: Receiver<Cmd>, ready: &Sender<Result<u32, String>>) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect to Wayland: {e}"))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let display = conn.display();
    let _registry = display.get_registry(&qh, ());
    let mut state = CosmicState {
        manager: None,
        seat: None,
        keyboard: None,
        layout: None,
        group: None,
    };
    queue.roundtrip(&mut state).map_err(|e| format!("Wayland roundtrip failed: {e:?}"))?;
    // The seat is bound during the first roundtrip; its capabilities (keyboard) arrive in the next.
    queue.roundtrip(&mut state).map_err(|e| format!("Wayland roundtrip failed: {e:?}"))?;
    if state.seat.is_none() {
        return Err("compositor has no wl_seat".into());
    }
    if state.keyboard.is_none() {
        // Give a slow compositor one more chance to announce the keyboard capability.
        queue.roundtrip(&mut state).map_err(|e| format!("Wayland roundtrip failed: {e:?}"))?;
    }
    let Some(manager) = state.manager.as_ref() else {
        return Err("compositor does not advertise zcosmic_keyboard_layout_manager_v1".into());
    };
    let Some(keyboard) = state.keyboard.as_ref() else {
        return Err("seat has no keyboard".into());
    };
    let layout = manager.get_keyboard_layout(keyboard, &qh, ());
    state.layout = Some(layout);
    if !watch_group(&conn, &mut queue, &mut state, None, Duration::from_millis(700)) {
        return Err("compositor did not send the current keyboard layout group".into());
    }
    let group = state.group.unwrap_or(0);
    if ready.send(Ok(group)).is_err() {
        return Ok(());
    }
    let _ = conn.flush();
    loop {
        loop {
            match rx.try_recv() {
                Ok(Cmd::Switch { group, ack }) => {
                    let ok = if CURRENT_GROUP.load(Ordering::SeqCst) == group {
                        true
                    } else {
                        if let Some(layout) = state.layout.as_ref() {
                            layout.set_group(group);
                        }
                        let _ = conn.flush();
                        watch_group(&conn, &mut queue, &mut state, Some(group), Duration::from_millis(400))
                    };
                    let _ = ack.send(ok);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let _ = conn.flush();
        if let Some(guard) = conn.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let r = unsafe { libc::poll(&mut pfd, 1, 20) };
            if r > 0 && (pfd.revents & libc::POLLIN) != 0 {
                if let Err(e) = guard.read() {
                    if let WaylandError::Io(io) = &e {
                        if io.kind() == ErrorKind::WouldBlock {
                            continue;
                        }
                    }
                    log::warn!("COSMIC layout connection closed: {e}");
                    return Ok(());
                }
            }
        }
        if let Err(e) = queue.dispatch_pending(&mut state) {
            log::warn!("COSMIC layout event dispatch failed: {e:?}");
            return Ok(());
        }
    }
}

fn spawn_cosmic_backend() -> Result<(Sender<Cmd>, u32), String> {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("retypr-cosmic-layout".into())
        .spawn(move || {
            if let Err(e) = cosmic_layout_thread(cmd_rx, &ready_tx) {
                let _ = ready_tx.send(Err(e));
            }
        })
        .map_err(|e| format!("could not start layout thread: {e}"))?;
    match ready_rx.recv_timeout(Duration::from_millis(1500)) {
        Ok(Ok(group)) => {
            CURRENT_GROUP.store(group, Ordering::SeqCst);
            Ok((cmd_tx, group))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err("timed out waiting for the COSMIC keyboard layout protocol".into()),
    }
}

fn init_backend() -> Backend {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        match spawn_cosmic_backend() {
            Ok((tx, group)) => {
                log::info!("keyboard layout backend: COSMIC Wayland protocol (group {group})");
                return Backend::Cosmic(Mutex::new(tx));
            }
            Err(e) => log::info!("COSMIC keyboard layout protocol is not available: {e}"),
        }
    }
    if std::env::var_os("DISPLAY").is_some() {
        match X11Conn::open() {
            Ok(conn) => {
                let group = conn.group().unwrap_or(0);
                CURRENT_GROUP.store(group, Ordering::SeqCst);
                log::info!("keyboard layout backend: X11 XKB (group {group})");
                return Backend::X11(Mutex::new(conn));
            }
            Err(e) => log::warn!("X11 keyboard layout backend unavailable: {e}"),
        }
    }
    log::warn!("no supported keyboard layout backend (COSMIC Wayland or X11); layout switching is disabled");
    Backend::None
}

fn ensure_backend() -> &'static Backend {
    BACKEND.get_or_init(init_backend)
}

fn refresh_x11_group() {
    if let Some(Backend::X11(conn)) = BACKEND.get() {
        if let Ok(conn) = conn.lock() {
            if let Some(group) = conn.group() {
                CURRENT_GROUP.store(group, Ordering::SeqCst);
            }
        }
    }
}

pub fn current_layout() -> LayoutId {
    match ensure_backend() {
        Backend::Cosmic(_) => CURRENT_GROUP.load(Ordering::SeqCst) as LayoutId,
        Backend::X11(conn) => {
            let guard = conn.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(group) = guard.group() {
                CURRENT_GROUP.store(group, Ordering::SeqCst);
                group as LayoutId
            } else {
                0
            }
        }
        Backend::None => 0,
    }
}

pub fn switch_to(id: LayoutId) -> Result<()> {
    if id < 0 {
        bail!("invalid layout id {id}");
    }
    let group = id as u32;
    match ensure_backend() {
        Backend::None => bail!("no supported keyboard layout backend (COSMIC Wayland or X11)"),
        Backend::Cosmic(tx) => {
            if CURRENT_GROUP.load(Ordering::SeqCst) == group {
                return Ok(());
            }
            let (ack_tx, ack_rx) = mpsc::channel();
            {
                let sender = tx.lock().unwrap_or_else(|p| p.into_inner());
                sender
                    .send(Cmd::Switch { group, ack: ack_tx })
                    .map_err(|_| anyhow!("the COSMIC keyboard layout connection is closed"))?;
            }
            match ack_rx.recv_timeout(Duration::from_millis(800)) {
                Ok(true) => Ok(()),
                Ok(false) => bail!("the compositor did not accept keyboard layout group {group}"),
                Err(_) => bail!("timed out waiting for the keyboard layout switch to group {group}"),
            }
        }
        Backend::X11(conn) => {
            let guard = conn.lock().unwrap_or_else(|p| p.into_inner());
            if guard.group() == Some(group) {
                CURRENT_GROUP.store(group, Ordering::SeqCst);
                return Ok(());
            }
            guard.set_group(group).map_err(|e| anyhow!(e))?;
            CURRENT_GROUP.store(group, Ordering::SeqCst);
            Ok(())
        }
    }
}

// ───────────────────────── input injection & clipboard ─────────────────────────

static ENIGO: OnceLock<Mutex<Option<Enigo>>> = OnceLock::new();

fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn new_enigo() -> Result<Enigo> {
    let mut settings = Settings::default();
    settings.linux_delay = 2;
    settings.release_keys_when_dropped = true;
    if wayland_session() {
        // Do not let enigo try X11 (and inject events twice). None uses $WAYLAND_DISPLAY.
        settings.x11_display = Some(":retypr-disabled".into());
        settings.wayland_display = None;
    } else {
        settings.wayland_display = Some("retypr-disabled".into());
        settings.x11_display = None;
    }
    let mut enigo = Enigo::new(&settings).map_err(|e| anyhow!("could not connect to the display for input injection: {e:?}"))?;
    if wayland_session() {
        // Enigo's Wayland keymap starts at xkb keycode 8 (evdev 0, KEY_RESERVED) and assigns it
        // to the first keysym it needs. COSMIC drops evdev keycode 0, so the first key (usually
        // Backspace when replacing a word) would be lost. Reserve that slot with NoSymbol first.
        let _ = enigo.key(Key::Other(0), Direction::Click);
    }
    Ok(enigo)
}

fn with_enigo<F>(mut f: F) -> Result<()>
where
    F: FnMut(&mut Enigo) -> enigo::InputResult<()>,
{
    let slot_mutex = ENIGO.get_or_init(|| Mutex::new(None));
    let mut slot = slot_mutex.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_none() {
        *slot = Some(new_enigo()?);
    }
    match f(slot.as_mut().expect("initialized above")) {
        Ok(()) => Ok(()),
        Err(first) => {
            *slot = None;
            let mut enigo = new_enigo()?;
            f(&mut enigo).map_err(|second| anyhow!("input injection failed: {first}; retry: {second}"))?;
            *slot = Some(enigo);
            Ok(())
        }
    }
}

// uinput virtual keyboard for Wayland: an ordinary keyboard device for the compositor, unlike
// zwp_virtual_keyboard_v1 (enigo), whose single-group keymap resets COSMIC's active layout group
// and gets replaced whenever a physical key is pressed.
const UINPUT_DEV_NAME: &str = "Retypr Virtual Keyboard";
const UINPUT_KEY_MAX: u32 = 0x2ff;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;

const EV_SYN: u16 = 0;
const KEY_BACKSPACE: u16 = 14;
const KEY_TAB: u16 = 15;
const KEY_ENTER: u16 = 28;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTALT: u16 = 100;
const KEY_LEFT: u16 = 105;
const KEY_RIGHT: u16 = 106;

#[repr(C)]
struct UInputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UInputSetup {
    id: UInputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct UInputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

struct UInputKeyboard {
    file: File,
}

impl UInputKeyboard {
    fn create() -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")
            .map_err(|e| anyhow!("cannot open /dev/uinput for synthetic keyboard input: {e}"))?;
        let fd = file.as_raw_fd();
        unsafe {
            let set_bit = |request: libc::c_ulong, bit: libc::c_ulong| -> Result<()> {
                if libc::ioctl(fd, request, bit) < 0 {
                    return Err(anyhow!(
                        "uinput ioctl {request:#x} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                Ok(())
            };
            set_bit(UI_SET_EVBIT, EV_KEY as libc::c_ulong)?;
            for code in 1..=UINPUT_KEY_MAX {
                set_bit(UI_SET_KEYBIT, code as libc::c_ulong)?;
            }
            let mut setup: UInputSetup = std::mem::zeroed();
            setup.id = UInputId { bustype: 0x03, vendor: 0x1234, product: 0x5678, version: 1 };
            let name = UINPUT_DEV_NAME.as_bytes();
            setup.name[..name.len()].copy_from_slice(name);
            if libc::ioctl(fd, UI_DEV_SETUP, &setup) < 0 {
                return Err(anyhow!("uinput UI_DEV_SETUP failed: {}", std::io::Error::last_os_error()));
            }
            if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                return Err(anyhow!("uinput UI_DEV_CREATE failed: {}", std::io::Error::last_os_error()));
            }
        }
        let keyboard = Self { file };
        keyboard.wait_ready();
        Ok(keyboard)
    }

    /// Wait until udev created the event node and libinput/compositor picked the new keyboard up.
    fn wait_ready(&self) {
        let started = Instant::now();
        let mut found = false;
        while started.elapsed() < Duration::from_millis(1500) {
            let sys = Path::new("/sys/class/input");
            if std::fs::read_dir(sys).ok().into_iter().flatten().filter_map(|e| e.ok()).any(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !name.strip_prefix("event").is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_digit())) {
                    return false;
                }
                let path = sys.join(name.as_ref()).join("device/name");
                std::fs::read_to_string(path).ok().is_some_and(|s| s.trim_end() == UINPUT_DEV_NAME)
            }) {
                found = true;
                break;
            }
            sleep(Duration::from_millis(10));
        }
        if !found {
            log::warn!("synthetic uinput keyboard node did not appear in time");
        }
        // Give libinput a moment to finish adding the device before the first key event.
        sleep(Duration::from_millis(120));
    }

    /// Append one raw event to a batch (see `send_batch`).
    fn push_event(out: &mut Vec<u8>, type_: u16, code: u16, value: i32) {
        let event = UInputEvent {
            time: libc::timeval { tv_sec: 0, tv_usec: 0 },
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&event as *const UInputEvent).cast::<u8>(),
                std::mem::size_of::<UInputEvent>(),
            )
        };
        out.extend_from_slice(bytes);
    }

    /// Append a press or release together with its `SYN_REPORT`.
    fn push_key(out: &mut Vec<u8>, code: u16, down: bool) {
        Self::push_event(out, EV_KEY, code, i32::from(down));
        Self::push_event(out, EV_SYN, 0, 0);
    }

    /// Write a whole key sequence in ONE write. The kernel queues these events together, so the
    /// compositor receives them as an uninterrupted burst and a physical key cannot land in the
    /// middle of it. Writing every key separately (with a pause) left a window of tens of
    /// milliseconds in which fast typing got interleaved with the replacement; this is the same
    /// "one atomic batch" behaviour that `SendInput` gives the Windows backend.
    fn send_batch(&self, events: &[u8]) -> Result<()> {
        (&self.file)
            .write_all(events)
            .map_err(|e| anyhow!("uinput write failed: {e}"))
    }

    fn key_event(&self, code: u16, down: bool) -> Result<()> {
        let mut bytes = Vec::with_capacity(2 * std::mem::size_of::<UInputEvent>());
        Self::push_key(&mut bytes, code, down);
        self.send_batch(&bytes)?;
        sleep(Duration::from_millis(2));
        Ok(())
    }

    fn click(&self, code: u16) -> Result<()> {
        self.key_event(code, true)?;
        self.key_event(code, false)
    }
}

impl Drop for UInputKeyboard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

static UINPUT: OnceLock<Mutex<Option<UInputKeyboard>>> = OnceLock::new();

fn with_uinput<F>(f: F) -> Result<()>
where
    F: FnOnce(&UInputKeyboard) -> Result<()>,
{
    let slot_mutex = UINPUT.get_or_init(|| Mutex::new(None));
    let mut slot = slot_mutex.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_none() {
        *slot = Some(UInputKeyboard::create()?);
    }
    let result = f(slot.as_ref().expect("initialized above"));
    if result.is_err() {
        // The kernel may have dropped the device (e.g. after sleep); recreate it on the next use.
        *slot = None;
    }
    result
}

/// (evdev keycode, shift level 0..3) that produces `c` in `layout`.
fn typing_key(layout: LayoutId, c: char) -> Option<(u16, u8)> {
    if layout < 0 {
        return None;
    }
    model().typing.get(layout as usize).and_then(|m| m.get(&c).copied())
}

fn layout_types_text(layout: LayoutId, text: &str) -> bool {
    if layout < 0 {
        return false;
    }
    let Some(map) = model().typing.get(layout as usize) else { return false };
    text.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
        .all(|c| map.contains_key(&c))
}

fn layout_for_text(text: &str) -> Option<LayoutId> {
    (0..model().typing.len())
        .map(|l| l as LayoutId)
        .find(|&l| layout_types_text(l, text))
}

/// Append the key presses that type `text` in `layout` to a uinput batch.
fn uinput_type_text(out: &mut Vec<u8>, text: &str, layout: LayoutId) {
    for c in text.chars() {
        match c {
            '\r' => continue,
            '\n' => {
                UInputKeyboard::push_key(out, KEY_ENTER, true);
                UInputKeyboard::push_key(out, KEY_ENTER, false);
                continue;
            }
            '\t' => {
                UInputKeyboard::push_key(out, KEY_TAB, true);
                UInputKeyboard::push_key(out, KEY_TAB, false);
                continue;
            }
            _ => {}
        }
        let Some((code, level)) = typing_key(layout, c) else {
            log::warn!("no key position for {c:?} in layout {layout}; skipping it");
            continue;
        };
        let shift = level & 1 != 0;
        let altgr = level & 2 != 0;
        if altgr {
            UInputKeyboard::push_key(out, KEY_RIGHTALT, true);
        }
        if shift {
            UInputKeyboard::push_key(out, KEY_LEFTSHIFT, true);
        }
        UInputKeyboard::push_key(out, code, true);
        UInputKeyboard::push_key(out, code, false);
        if shift {
            UInputKeyboard::push_key(out, KEY_LEFTSHIFT, false);
        }
        if altgr {
            UInputKeyboard::push_key(out, KEY_RIGHTALT, false);
        }
    }
}

/// Layout with Latin c/v on the plain level, for Ctrl+C / Ctrl+V shortcuts.
fn shortcut_layout() -> Option<LayoutId> {
    (0..model().typing.len())
        .map(|l| l as LayoutId)
        .find(|&l| matches!(typing_key(l, 'c'), Some((_, 0))) && matches!(typing_key(l, 'v'), Some((_, 0))))
}

fn uinput_shortcut_chord(kb: &UInputKeyboard, modifier: u16, c: char, layout: LayoutId) -> Result<()> {
    let (code, _) = typing_key(layout, c)
        .or_else(|| shortcut_layout().and_then(|sl| typing_key(sl, c)))
        .or_else(|| match c {
            'c' => Some((46, 0)),
            'v' => Some((47, 0)),
            _ => None,
        })
        .ok_or_else(|| anyhow!("no key position for {c:?} in layout {layout}"))?;
    let _ = layout;
    // One batch, so the chord cannot be split by a physical key or modifier.
    let mut batch = Vec::with_capacity(4 * 2 * std::mem::size_of::<UInputEvent>());
    UInputKeyboard::push_key(&mut batch, modifier, true);
    UInputKeyboard::push_key(&mut batch, code, true);
    UInputKeyboard::push_key(&mut batch, code, false);
    UInputKeyboard::push_key(&mut batch, modifier, false);
    kb.send_batch(&batch)
}

fn wait_physical_mods_released(max: Duration) {
    let started = Instant::now();
    while PHYS_MODS.load(Ordering::SeqCst) != 0 && started.elapsed() < max {
        sleep(Duration::from_millis(3));
    }
}

fn type_text(e: &mut Enigo, text: &str) -> enigo::InputResult<()> {
    for c in text.chars() {
        match c {
            '\r' => continue,
            '\n' => e.key(Key::Return, Direction::Click)?,
            '\t' => e.key(Key::Tab, Direction::Click)?,
            c => e.key(Key::Unicode(c), Direction::Click)?,
        }
    }
    Ok(())
}

pub fn replace_typed(erase: usize, text: &str, to: Option<LayoutId>) -> Result<()> {
    // A hotkey like Shift+Pause is still held for a few ms; don't let the held modifier affect the
    // synthetic backspaces/characters.
    wait_physical_mods_released(Duration::from_millis(300));
    if wayland_session() {
        // From here on, physical keys are buffered by the input loop instead of reaching the
        // application in the middle of the erase/switch/retype sequence.
        capture_start();
    }
    // Let the key that triggered the conversion (Space for auto-switching, or the hotkey itself) be
    // processed by the focused application before we erase and retype the word. Keep this tiny.
    sleep(Duration::from_millis(1));
    if wayland_session() {
        with_uinput(|kb| {
            // Release the keys that are still physically held. The application already saw their
            // key-down; without this release the synthetic press of the same keycode (the rolled
            // first letter of the next word) is ignored as an auto-repeat. This is done in the same
            // atomic batch as the backspaces.
            let held = capture_preheld();
            let mut batch =
                Vec::with_capacity((held.len() + erase * 2) * std::mem::size_of::<UInputEvent>());
            for code in held {
                UInputKeyboard::push_key(&mut batch, code, false);
            }
            for _ in 0..erase {
                UInputKeyboard::push_key(&mut batch, KEY_BACKSPACE, true);
                UInputKeyboard::push_key(&mut batch, KEY_BACKSPACE, false);
            }
            kb.send_batch(&batch)?;
            capture_mark_preheld_reset();

            let cur = current_layout();
            let (layout, restore) = match to {
                Some(target) => (target, None),
                None if layout_types_text(cur, text) => (cur, None),
                None => match layout_for_text(text) {
                    Some(l) if l != cur => (l, Some(cur)),
                    _ => (cur, None),
                },
            };
            if layout != cur {
                // Target layout for the corrected text (or, in `no_layout_switch_apps`, a temporary
                // matching layout with the user's layout restored afterwards).
                if let Err(e) = switch_to(layout) {
                    log::warn!("layout switch failed: {e:#}");
                } else {
                    // The compositor has acknowledged the group change; give its input state a
                    // moment to pick the new group up before keycodes are resolved through it.
                    sleep(Duration::from_millis(12));
                }
            }
            // Type the corrected word in ONE write as well, so the user's next keystrokes can only
            // land before or after it - never inside it. (On Windows a single SendInput call gives
            // the same guarantee.)
            let mut batch = Vec::with_capacity(text.len() * 4 * std::mem::size_of::<UInputEvent>());
            uinput_type_text(&mut batch, text, layout);
            let typed = kb.send_batch(&batch);
            if let Some(orig) = restore {
                if let Err(e) = switch_to(orig) {
                    log::warn!("layout restore failed: {e:#}");
                }
            }
            typed
        })
    } else {
        with_enigo(|e| {
            for _ in 0..erase {
                e.key(Key::Backspace, Direction::Click)?;
            }
            type_text(e, text)
        })?;
        if let Some(to) = to {
            if let Err(e) = switch_to(to) {
                log::warn!("layout switch failed: {e:#}");
            }
        }
        Ok(())
    }
}

fn chord(e: &mut Enigo, modifier: Key, c: char) -> enigo::InputResult<()> {
    e.key(modifier, Direction::Press)?;
    e.key(Key::Unicode(c), Direction::Click)?;
    e.key(modifier, Direction::Release)
}

pub fn convert_selection<F>(after: AfterConvert, f: F) -> Result<()>
where
    F: FnOnce(&str, LayoutId) -> Option<(String, LayoutId)>,
{
    // The selection hotkey is normally Shift+Pause: wait until the physical modifiers are released,
    // otherwise the app would see Ctrl+Shift+C / Ctrl+Shift+V.
    wait_physical_mods_released(Duration::from_millis(300));

    let wayland = wayland_session();
    // Layout in which the selected text was typed (must be read before touching the layout).
    let orig_layout = current_layout();
    // On Wayland, temporarily switch to a Latin layout so Ctrl+C / Ctrl+V are seen as Latin shortcuts.
    let shortcut = if wayland { shortcut_layout() } else { None };
    let mut shortcut_active = orig_layout;
    if let Some(sl) = shortcut {
        if sl != orig_layout {
            match switch_to(sl) {
                Ok(()) => {
                    shortcut_active = sl;
                    sleep(Duration::from_millis(12));
                }
                Err(e) => log::warn!("layout switch for clipboard shortcut failed: {e:#}"),
            }
        }
    }

    let mut cb = arboard::Clipboard::new()?;
    let saved = cb.get_text().ok();
    cb.set_text("")?;

    if wayland {
        with_uinput(|kb| uinput_shortcut_chord(kb, KEY_LEFTCTRL, 'c', shortcut_active))?;
    } else {
        with_enigo(|e| chord(e, Key::Control, 'c'))?;
    }

    // Wait for the copy. A normal selection is on the clipboard within a few ms, so poll quickly at
    // first and then more slowly; a huge selection can take a while to render (up to 3 s).
    let mut sel = String::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        if let Ok(t) = cb.get_text() {
            if !t.is_empty() {
                sel = t;
                break;
            }
        }
        let fast = started.elapsed() < Duration::from_millis(150);
        sleep(Duration::from_millis(if fast { 4 } else { 20 }));
    }

    let mut restore_after_ms = 0u64;
    let mut target_layout = None;
    if !sel.is_empty() {
        let cur = orig_layout;
        if let Some((conv, target)) = f(&sel, cur) {
            let n = conv.replace("\r\n", "\n").chars().count();
            cb.set_text(conv)?;
            if after.switch_layout {
                target_layout = Some(target);
            }
            if wayland {
                with_uinput(|kb| {
                    uinput_shortcut_chord(kb, KEY_LEFTCTRL, 'v', shortcut_active)?;
                    let steps = caret_plan(after, n);
                    if !steps.is_empty() {
                        sleep(Duration::from_millis(40));
                        for step in &steps {
                            match step {
                                Step::ShiftDown => kb.key_event(KEY_LEFTSHIFT, true)?,
                                Step::ShiftUp => kb.key_event(KEY_LEFTSHIFT, false)?,
                                Step::Left => kb.click(KEY_LEFT)?,
                                Step::Right => kb.click(KEY_RIGHT)?,
                            }
                        }
                    }
                    Ok(())
                })?;
            } else {
                with_enigo(|e| chord(e, Key::Control, 'v'))?;
                let steps = caret_plan(after, n);
                if !steps.is_empty() {
                    sleep(Duration::from_millis(40));
                    with_enigo(|e| {
                        for step in &steps {
                            match step {
                                Step::ShiftDown => e.key(Key::Shift, Direction::Press)?,
                                Step::ShiftUp => e.key(Key::Shift, Direction::Release)?,
                                Step::Left => e.key(Key::LeftArrow, Direction::Click)?,
                                Step::Right => e.key(Key::RightArrow, Direction::Click)?,
                            }
                        }
                        Ok(())
                    })?;
                }
            }
            restore_after_ms = (400 + n as u64 / 20).min(3000);
        }
    }
    if wayland {
        if target_layout.is_some() || shortcut_active != orig_layout {
            let desired = target_layout.unwrap_or(orig_layout);
            if let Err(e) = switch_to(desired) {
                log::warn!("layout switch failed: {e:#}");
            }
        }
    } else if let Some(target) = target_layout {
        if let Err(e) = switch_to(target) {
            log::warn!("layout switch failed: {e:#}");
        }
    }

    // Put the user's clipboard back. After a paste this happens in the background: the app needs a
    // moment (longer for big texts) to read what we pasted.
    if let Some(s) = saved {
        if restore_after_ms == 0 {
            cb.set_text(s)?;
        } else {
            std::thread::spawn(move || {
                sleep(Duration::from_millis(restore_after_ms));
                if let Ok(mut c) = arboard::Clipboard::new() {
                    let _ = c.set_text(s);
                }
            });
        }
    }
    Ok(())
}

pub fn foreground_app() -> String {
    String::new()
}

pub fn mask_menu() {}

pub fn quit() {
    QUIT.store(true, Ordering::SeqCst);
}

pub fn fatal(_msg: &str) {
    // main() already prints the error to stderr.
}

pub fn warn(msg: &str) {
    eprintln!("Retypr: {msg}");
}

// ───────────────────────── evdev keyboard input ─────────────────────────

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    tv_sec: libc::c_long,
    tv_usec: libc::c_long,
    type_: u16,
    code: u16,
    value: i32,
}

struct Device {
    name: String,
    path: PathBuf,
    file: File,
    buf: Vec<u8>,
    pressed: HashSet<u16>,
}

// ───────────────────────── temporary keyboard capture ─────────────────────────

const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;

#[derive(Clone)]
struct BufferedKey {
    dev: String,
    code: u16,
    value: i32,
    /// False for an event generated just before the grab: the compositor already received it, so
    /// it must update our state but must not be sent through uinput again.
    replay: bool,
}

#[derive(Default)]
struct CaptureState {
    /// A worker is waiting for the input loop to grab the devices.
    start_req: bool,
    /// The current replacement owns the capture (it may have been grabbed early).
    accepted: bool,
    grabbed: bool,
    /// A worker has finished replacing and waits for the buffered keys to be replayed.
    release_req: bool,
    /// Keys that were already held down when the capture began. Their key state in the focused
    /// application is reset before the synthetic text is typed, and their captured key-up is not
    /// sent a second time.
    preheld: Vec<u16>,
    preheld_reset: bool,
    /// Monotonic time of the grab. Events generated before it were also delivered to the
    /// compositor; only events after it are exclusively ours and must be replayed.
    grabbed_at_ns: u128,
    buffered: Vec<BufferedKey>,
}

fn capture_shared() -> &'static (Mutex<CaptureState>, Condvar) {
    static CAPTURE: OnceLock<(Mutex<CaptureState>, Condvar)> = OnceLock::new();
    CAPTURE.get_or_init(|| (Mutex::new(CaptureState::default()), Condvar::new()))
}

fn wake_input_loop() {
    let fd = WAKE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [1u8];
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

fn monotonic_ns() -> u128 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        let _ = libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec.max(0) as u128) * 1_000_000_000 + (ts.tv_nsec.max(0) as u128)
}

fn event_ns(ev: &InputEvent) -> u128 {
    (ev.tv_sec.max(0) as u128) * 1_000_000_000 + (ev.tv_usec.max(0) as u128) * 1_000
}

fn is_typing_key(code: u16, value: i32) -> bool {
    (0..=2).contains(&value) && !(0x100..=0x15f).contains(&code)
}

/// Ask the input loop to grab the physical keyboard(s) as soon as possible. Called while the
/// action is still handled in the input loop (before the worker thread starts), so the next key
/// event is already captured instead of reaching the application in the middle of the replacement.
pub fn prepare_input_capture() {
    // A held modifier means a hotkey is still being released (and the replacement has to wait for
    // it anyway); let the worker request the capture after that instead.
    if wayland_session() && PHYS_MODS.load(Ordering::SeqCst) == 0 {
        CAPTURE_PRE_REQUEST.store(true, Ordering::SeqCst);
    }
}

/// Grab the physical devices and start buffering their events. Returns true if the grab succeeded.
fn begin_capture(devs: &mut [Device]) -> bool {
    let (shared, cv) = capture_shared();
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    if st.accepted {
        return st.grabbed;
    }
    if !wayland_session() || devs.is_empty() {
        return false;
    }

    let before = monotonic_ns();
    let mut grabbed = 0usize;
    for d in devs.iter() {
        let r = unsafe { libc::ioctl(d.file.as_raw_fd(), EVIOCGRAB, 1) };
        if r < 0 {
            log::warn!("cannot grab {}: {}", d.name, std::io::Error::last_os_error());
            break;
        }
        grabbed += 1;
    }
    if grabbed != devs.len() {
        for d in devs.iter().take(grabbed) {
            unsafe {
                let _ = libc::ioctl(d.file.as_raw_fd(), EVIOCGRAB, 0);
            }
        }
        st.accepted = true;
        st.grabbed = false;
        st.start_req = false;
        cv.notify_all();
        return false;
    }

    let mut preheld = Vec::new();
    for d in devs.iter() {
        for &code in &d.pressed {
            if !preheld.contains(&code) {
                preheld.push(code);
            }
        }
    }
    st.preheld = preheld;
    st.preheld_reset = false;
    st.grabbed_at_ns = before;
    st.buffered.clear();
    st.accepted = true;
    st.grabbed = true;
    st.start_req = false;
    CAPTURE_BUFFERING.store(true, Ordering::SeqCst);
    cv.notify_all();
    true
}

/// Worker side: wait until the input loop has grabbed the devices.
fn capture_start() -> bool {
    if !wayland_session() {
        return false;
    }
    let (shared, cv) = capture_shared();
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    if st.accepted {
        return st.grabbed;
    }
    st.start_req = true;
    drop(st);
    wake_input_loop();

    let deadline = Instant::now() + Duration::from_millis(1000);
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    while !st.accepted {
        let now = Instant::now();
        if now >= deadline {
            st.start_req = false;
            return false;
        }
        let (guard, timeout) = cv.wait_timeout(st, deadline - now).unwrap_or_else(|p| p.into_inner());
        st = guard;
        if timeout.timed_out() && !st.accepted {
            st.start_req = false;
            return false;
        }
    }
    st.grabbed
}

fn capture_preheld() -> Vec<u16> {
    let (shared, _) = capture_shared();
    shared.lock().unwrap_or_else(|p| p.into_inner()).preheld.clone()
}

fn capture_mark_preheld_reset() {
    let (shared, _) = capture_shared();
    shared.lock().unwrap_or_else(|p| p.into_inner()).preheld_reset = true;
}

/// Worker side: after the synthetic text has been sent, let the input loop replay everything the
/// user typed meanwhile. The engine is no longer busy at this point, so replayed events update its
/// word state in the same order the application receives them.
pub fn finish_input_capture() {
    let (shared, cv) = capture_shared();
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    if !st.accepted {
        return;
    }
    if st.grabbed {
        st.release_req = true;
        drop(st);
        wake_input_loop();
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = Instant::now() + Duration::from_millis(2000);
        while st.accepted {
            let now = Instant::now();
            if now >= deadline {
                // The input loop is stuck; never leave the keyboard grabbed.
                CAPTURE_BUFFERING.store(false, Ordering::SeqCst);
                st.accepted = false;
                st.grabbed = false;
                st.start_req = false;
                st.release_req = false;
                st.preheld.clear();
                st.buffered.clear();
                cv.notify_all();
                return;
            }
            let (guard, _) = cv.wait_timeout(st, deadline - now).unwrap_or_else(|p| p.into_inner());
            st = guard;
        }
    } else {
        st.accepted = false;
        st.start_req = false;
        st.release_req = false;
        st.buffered.clear();
        CAPTURE_BUFFERING.store(false, Ordering::SeqCst);
        cv.notify_all();
    }
}

const EV_KEY: u16 = 1;

const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 2;
const MOD_ALT: u32 = 4;
const MOD_META: u32 = 8;

fn mod_bit(code: u16) -> Option<u32> {
    match code {
        42 | 54 => Some(MOD_SHIFT),
        29 | 97 => Some(MOD_CTRL),
        56 | 100 => Some(MOD_ALT),
        125 | 126 => Some(MOD_META),
        _ => None,
    }
}

fn mod_index(bit: u32) -> usize {
    match bit {
        MOD_SHIFT => 0,
        MOD_CTRL => 1,
        MOD_ALT => 2,
        _ => 3,
    }
}

fn update_phys_mods(counts: &[u32; 4]) {
    let mut mask = 0u32;
    for (i, &c) in counts.iter().enumerate() {
        if c > 0 {
            mask |= 1 << i;
        }
    }
    PHYS_MODS.store(mask, Ordering::SeqCst);
}

fn key_class(code: u16) -> K {
    match code {
        42 | 54 => K::Shift,
        29 | 97 => K::Ctrl,
        56 | 100 => K::Alt,
        125 | 126 => K::Meta,
        14 => K::Backspace,
        57 => K::Space,
        15 | 28 | 96 | 1 | 111 | 102 | 107 | 104 | 109 | 105 | 106 | 103 | 108 | 110 => K::Reset,
        _ => K::Char,
    }
}

fn key_name(code: u16) -> &'static str {
    match code {
        119 => "pause",
        411 => "break",
        70 => "scrolllock",
        58 => "capslock",
        110 => "insert",
        111 => "delete",
        102 => "home",
        107 => "end",
        104 => "pageup",
        109 => "pagedown",
        99 => "printscreen",
        139 => "menu",
        57 => "space",
        14 => "backspace",
        15 => "tab",
        28 | 96 => "enter",
        1 => "escape",
        105 => "left",
        106 => "right",
        103 => "up",
        108 => "down",
        41 => "grave",
        12 => "minus",
        13 => "equals",
        26 => "openbracket",
        27 => "closebracket",
        43 | 86 => "backslash",
        39 => "semicolon",
        40 => "quote",
        51 => "comma",
        52 => "period",
        53 | 98 => "slash",
        78 => "plus",
        // letters
        16 => "q",
        17 => "w",
        18 => "e",
        19 => "r",
        20 => "t",
        21 => "y",
        22 => "u",
        23 => "i",
        24 => "o",
        25 => "p",
        30 => "a",
        31 => "s",
        32 => "d",
        33 => "f",
        34 => "g",
        35 => "h",
        36 => "j",
        37 => "k",
        38 => "l",
        44 => "z",
        45 => "x",
        46 => "c",
        47 => "v",
        48 => "b",
        49 => "n",
        50 => "m",
        // digits
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        // function keys
        59 => "f1",
        60 => "f2",
        61 => "f3",
        62 => "f4",
        63 => "f5",
        64 => "f6",
        65 => "f7",
        66 => "f8",
        67 => "f9",
        68 => "f10",
        87 => "f11",
        88 => "f12",
        183 => "f13",
        184 => "f14",
        185 => "f15",
        186 => "f16",
        187 => "f17",
        188 => "f18",
        189 => "f19",
        190 => "f20",
        191 => "f21",
        192 => "f22",
        193 => "f23",
        194 => "f24",
        _ => "",
    }
}

fn parse_key_capabilities(text: &str) -> bool {
    // Linux prints the key bitmap as hex words, most significant word first.
    let mut words: Vec<u64> = Vec::new();
    for w in text.split_whitespace().rev() {
        match u64::from_str_radix(w, 16) {
            Ok(v) => words.push(v),
            Err(_) => return false,
        }
    }
    [30u16, 57, 28, 42].iter().all(|&code| {
        let idx = (code / 64) as usize;
        let bit = (code % 64) as u32;
        words.get(idx).is_some_and(|w| (w >> bit) & 1 == 1)
    })
}

fn sysfs_device_name(event_name: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/class/input/{event_name}/device/name"))
        .ok()
        .map(|s| s.trim_end().to_string())
}

fn sysfs_keyboard_capable(name: &str) -> Option<bool> {
    let path = format!("/sys/class/input/{name}/device/capabilities/key");
    let text = std::fs::read_to_string(path).ok()?;
    Some(parse_key_capabilities(&text))
}

fn evdev_keyboard_capable(fd: RawFd) -> bool {
    // EVIOCGBIT(0x20 + EV_KEY, 64) reads 64 bytes = 512 key bits.
    const EV_KEY: u64 = 1;
    const LEN: usize = 64;
    let request = ((2u64 << 30) | ((LEN as u64) << 16) | ((b'E' as u64) << 8) | (0x20 + EV_KEY)) as _;
    let mut bits = [0u8; LEN];
    let r = unsafe { libc::ioctl(fd, request, bits.as_mut_ptr()) };
    if r < 0 {
        return false;
    }
    let has = |code: u16| -> bool {
        let byte = (code / 8) as usize;
        bits.get(byte).is_some_and(|b| (b >> (code % 8)) & 1 == 1)
    };
    has(30) && has(57) && has(28) && has(42)
}

fn scan_for_new_devices(devs: &mut Vec<Device>, denied_seen: &mut HashSet<String>) -> Result<(), String> {
    let entries = std::fs::read_dir("/dev/input").map_err(|e| format!("cannot read /dev/input: {e}"))?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.strip_prefix("event").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())))
        .collect();
    names.sort_by_key(|n| n[5..].parse::<u32>().unwrap_or(u32::MAX));
    for name in names {
        if devs.iter().any(|d| d.name == name) {
            continue;
        }
        // Never treat our own synthetic keyboard as a physical one.
        if sysfs_device_name(&name).as_deref() == Some(UINPUT_DEV_NAME) {
            continue;
        }
        let sysfs = sysfs_keyboard_capable(&name);
        if sysfs == Some(false) {
            continue;
        }
        let path = Path::new("/dev/input").join(&name);
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                if sysfs == Some(true) {
                    if e.kind() == ErrorKind::PermissionDenied {
                        if denied_seen.insert(name.clone()) {
                            log::warn!("cannot open /dev/input/{name}: permission denied");
                        }
                    } else if denied_seen.insert(format!("err:{name}")) {
                        log::debug!("cannot open /dev/input/{name}: {e}");
                    }
                }
                continue;
            }
        };
        let capable = match sysfs {
            Some(v) => v,
            None => evdev_keyboard_capable(file.as_raw_fd()),
        };
        if !capable {
            continue;
        }
        // Event timestamps must use the same clock as `monotonic_ns()`, so the input loop can
        // tell events generated before the grab (already sent to the compositor) from events
        // generated while the device is grabbed (only we see them, and they must be replayed).
        let clock = libc::CLOCK_MONOTONIC as libc::c_uint;
        unsafe {
            let _ = libc::ioctl(file.as_raw_fd(), EVIOCSCLOCKID, &clock);
        }
        log::info!("keyboard device: {name}");
        devs.push(Device { name, path, file, buf: Vec::new(), pressed: HashSet::new() });
    }
    Ok(())
}

fn sync_xkb_group(state: &mut xkb::State, last_group: &mut u32) {
    let group = CURRENT_GROUP.load(Ordering::SeqCst);
    if group == *last_group {
        return;
    }
    let dep = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
    let lat = state.serialize_mods(xkb::STATE_MODS_LATCHED);
    let lock = state.serialize_mods(xkb::STATE_MODS_LOCKED);
    state.update_mask(dep, lat, lock, 0, 0, group);
    *last_group = group;
}

fn xkb_text(state: &xkb::State, code: u16, in_xkb: bool) -> String {
    if !in_xkb {
        return String::new();
    }
    let text = state.key_get_utf8(Keycode::new(code as u32 + 8));
    if !text.is_empty() && text.chars().all(|c| !c.is_control()) {
        text
    } else {
        String::new()
    }
}

fn dispatch_input_event<F: Fn(KeyEvent) -> bool>(
    devs: &mut [Device],
    idx: usize,
    ev: &InputEvent,
    state: &mut xkb::State,
    xkb_min: u32,
    xkb_max: u32,
    last_group: &mut u32,
    mod_counts: &mut [u32; 4],
    handler: &F,
) -> bool {
    if ev.type_ != EV_KEY {
        return true;
    }
    if !(0..=2).contains(&ev.value) {
        return true;
    }
    let code = ev.code;
    // Mouse buttons on composite devices are irrelevant for typing.
    if (0x100..=0x15f).contains(&code) {
        return true;
    }
    if CAPTURE_BUFFERING.load(Ordering::SeqCst) {
        let (shared, _) = capture_shared();
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        // Events generated before the grab were also delivered to the compositor: they are
        // already on screen and must not be replayed. Only events produced while the device was
        // grabbed are exclusively ours.
        if st.grabbed && event_ns(ev) + 1_000 >= st.grabbed_at_ns {
            st.buffered.push(BufferedKey {
                dev: devs[idx].name.clone(),
                code,
                value: ev.value,
                replay: true,
            });
            return true;
        }
    }
    sync_xkb_group(state, last_group);
    let kc_raw = code as u32 + 8;
    let in_xkb = kc_raw >= xkb_min && kc_raw <= xkb_max;
    let class = key_class(code);
    let name = key_name(code);
    match ev.value {
        1 => {
            let new_press = devs[idx].pressed.insert(code);
            if in_xkb && new_press {
                state.update_key(Keycode::new(kc_raw), KeyDirection::Down);
            }
            if let Some(bit) = mod_bit(code) {
                if new_press {
                    let i = mod_index(bit);
                    mod_counts[i] += 1;
                    update_phys_mods(mod_counts);
                }
                let down = mod_counts[mod_index(bit)] > 0;
                let _ = handler(KeyEvent { down, key: class, text: String::new(), name: "" });
            } else {
                let text = if class == K::Char { xkb_text(state, code, in_xkb) } else { String::new() };
                let _ = handler(KeyEvent { down: true, key: class, text, name });
            }
        }
        2 => {
            if mod_bit(code).is_none() {
                let text = if class == K::Char { xkb_text(state, code, in_xkb) } else { String::new() };
                let _ = handler(KeyEvent { down: true, key: class, text, name });
            }
        }
        0 => {
            let was_pressed = devs[idx].pressed.remove(&code);
            if in_xkb && was_pressed {
                state.update_key(Keycode::new(kc_raw), KeyDirection::Up);
            }
            if let Some(bit) = mod_bit(code) {
                let i = mod_index(bit);
                if was_pressed {
                    mod_counts[i] = mod_counts[i].saturating_sub(1);
                }
                update_phys_mods(mod_counts);
                let down = mod_counts[i] > 0;
                let _ = handler(KeyEvent { down, key: class, text: String::new(), name: "" });
            } else {
                let _ = handler(KeyEvent { down: false, key: class, text: String::new(), name });
            }
        }
        _ => {}
    }
    true
}

fn release_device_keys<F: Fn(KeyEvent) -> bool>(
    dev: Device,
    state: &mut xkb::State,
    xkb_min: u32,
    xkb_max: u32,
    mod_counts: &mut [u32; 4],
    handler: &F,
) {
    for code in dev.pressed {
        let kc_raw = code as u32 + 8;
        if kc_raw >= xkb_min && kc_raw <= xkb_max {
            state.update_key(Keycode::new(kc_raw), KeyDirection::Up);
        }
        let class = key_class(code);
        if let Some(bit) = mod_bit(code) {
            let i = mod_index(bit);
            mod_counts[i] = mod_counts[i].saturating_sub(1);
            update_phys_mods(mod_counts);
            let down = mod_counts[i] > 0;
            let _ = handler(KeyEvent { down, key: class, text: String::new(), name: "" });
        } else {
            let _ = handler(KeyEvent { down: false, key: class, text: String::new(), name: key_name(code) });
        }
    }
}

fn read_device<F: Fn(KeyEvent) -> bool>(
    devs: &mut [Device],
    idx: usize,
    state: &mut xkb::State,
    xkb_min: u32,
    xkb_max: u32,
    last_group: &mut u32,
    mod_counts: &mut [u32; 4],
    handler: &F,
) -> bool {
    let mut raw = [0u8; 4096];
    loop {
        let n = match devs[idx].file.read(&mut raw) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                log::info!("input device {} disconnected: {e}", devs[idx].name);
                return false;
            }
        };
        let mut events = Vec::new();
        {
            let dev = &mut devs[idx];
            dev.buf.extend_from_slice(&raw[..n]);
            let size = std::mem::size_of::<InputEvent>();
            let mut off = 0usize;
            while dev.buf.len() - off >= size {
                let ev = unsafe {
                    std::ptr::read_unaligned(dev.buf[off..].as_ptr().cast::<InputEvent>())
                };
                off += size;
                events.push(ev);
            }
            if off > 0 {
                dev.buf.drain(..off);
            }
        }
        for ev in &events {
            let alive =
                dispatch_input_event(devs, idx, ev, state, xkb_min, xkb_max, last_group, mod_counts, handler);
            if CAPTURE_PRE_REQUEST.swap(false, Ordering::SeqCst) {
                begin_capture(devs);
            }
            if !alive {
                return false;
            }
        }
    }
    true
}

// ───────────────────────── main loop ─────────────────────────

/// Read everything currently available from the grabbed devices without dispatching it. Used while
/// releasing a capture, so the events stay in the buffer until they have been replayed in order.
fn drain_capture_keys(devs: &mut [Device]) {
    let mut raw = [0u8; 4096];
    let mut found: Vec<(String, u16, i32, u128)> = Vec::new();
    for dev in devs.iter_mut() {
        loop {
            let n = match dev.file.read(&mut raw) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            dev.buf.extend_from_slice(&raw[..n]);
            let size = std::mem::size_of::<InputEvent>();
            let mut off = 0usize;
            while dev.buf.len() - off >= size {
                let ev = unsafe {
                    std::ptr::read_unaligned(dev.buf[off..].as_ptr().cast::<InputEvent>())
                };
                off += size;
                if ev.type_ == EV_KEY && is_typing_key(ev.code, ev.value) {
                    found.push((dev.name.clone(), ev.code, ev.value, event_ns(&ev)));
                }
            }
            if off > 0 {
                dev.buf.drain(..off);
            }
        }
    }
    if found.is_empty() {
        return;
    }
    let (shared, _) = capture_shared();
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    let grabbed_at = st.grabbed_at_ns;
    for (dev, code, value, ns) in found {
        st.buffered.push(BufferedKey { dev, code, value, replay: ns + 1_000 >= grabbed_at });
    }
}

/// Decide whether a buffered physical key event still has to be sent to the application.
/// Pre-grab events were already delivered to the compositor. A key that was held when the capture
/// began was explicitly released before typing the replacement, so its physical key-up must not
/// be sent a second time.
fn should_forward_replay(
    raw: &BufferedKey,
    preheld_reset: bool,
    preheld_remaining: &mut HashSet<u16>,
) -> bool {
    if !raw.replay {
        return false;
    }
    if preheld_reset && raw.value == 0 && preheld_remaining.remove(&raw.code) {
        return false;
    }
    true
}

/// Replay everything the user typed while the replacement was running, then ungrab the devices.
/// The uinput events are sent first (still grabbed, so no new physical event can overtake them);
/// after the ungrab the same events are fed to the engine in the same order.
fn release_capture<F: Fn(KeyEvent) -> bool>(
    devs: &mut [Device],
    state: &mut xkb::State,
    xkb_min: u32,
    xkb_max: u32,
    last_group: &mut u32,
    mod_counts: &mut [u32; 4],
    handler: &F,
) {
    let (shared, cv) = capture_shared();
    let (preheld_reset, mut preheld_remaining): (bool, HashSet<u16>) = {
        let st = shared.lock().unwrap_or_else(|p| p.into_inner());
        (st.preheld_reset, st.preheld.iter().copied().collect())
    };

    let mut replay_events: Vec<BufferedKey> = Vec::new();
    loop {
        let batch = {
            let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut st.buffered)
        };
        if !batch.is_empty() {
            let mut out = Vec::new();
            for raw in batch {
                if should_forward_replay(&raw, preheld_reset, &mut preheld_remaining) {
                    UInputKeyboard::push_event(&mut out, EV_KEY, raw.code, raw.value);
                    UInputKeyboard::push_event(&mut out, EV_SYN, 0, 0);
                }
                replay_events.push(raw);
            }
            if !out.is_empty() {
                if let Err(e) = with_uinput(|kb| kb.send_batch(&out)) {
                    log::warn!("replaying buffered keystrokes failed: {e:#}");
                }
            }
        }

        drain_capture_keys(devs);
        let empty = {
            let st = shared.lock().unwrap_or_else(|p| p.into_inner());
            st.buffered.is_empty()
        };
        if empty {
            // Give the compositor a moment to consume the synthetic uinput events before the
            // physical devices are released, so a key pressed right after the ungrab cannot be
            // processed before the replacement we just sent.
            sleep(Duration::from_millis(2));
            drain_capture_keys(devs);
            let still_empty = {
                let st = shared.lock().unwrap_or_else(|p| p.into_inner());
                st.buffered.is_empty()
            };
            if still_empty {
                break;
            }
        }
    }

    for d in devs.iter() {
        unsafe {
            let _ = libc::ioctl(d.file.as_raw_fd(), EVIOCGRAB, 0);
        }
    }
    CAPTURE_BUFFERING.store(false, Ordering::SeqCst);
    {
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        st.accepted = false;
        st.grabbed = false;
        st.start_req = false;
        st.release_req = false;
        st.preheld.clear();
        st.preheld_reset = false;
        st.buffered.clear();
        cv.notify_all();
    }

    // Feed the same events to the engine. The application has already received them through
    // uinput; updating the word buffer here keeps the next correction in sync with the screen.
    for raw in replay_events {
        if let Some(idx) = devs.iter().position(|d| d.name == raw.dev) {
            let ev = InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_: EV_KEY,
                code: raw.code,
                value: raw.value,
            };
            dispatch_input_event(devs, idx, &ev, state, xkb_min, xkb_max, last_group, mod_counts, handler);
        }
    }
}

pub fn run<F, I>(handler: F, init: I, tick: fn(), on_exit: fn()) -> Result<()>
where
    F: Fn(KeyEvent) -> bool + Send + Sync + 'static,
    I: FnOnce() -> Result<()>,
{
    ensure_backend();
    if wayland_session() {
        // Create the synthetic keyboard early, so the first correction does not have to wait for the
        // compositor to pick up the new input device.
        std::thread::spawn(|| {
            if let Err(e) = with_uinput(|_| Ok(())) {
                log::warn!("could not prepare synthetic uinput keyboard: {e:#}");
            }
        });
    }

    let cfg = load_xkb_config();
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = compile_keymap(&ctx, &cfg).or_else(|| {
        log::warn!("could not compile XKB keymap from the system configuration; falling back to us/pc105");
        compile_keymap(&ctx, &XkbConfig::default())
    });
    let Some(keymap) = keymap else {
        bail!("could not compile an XKB keymap for reading keyboard input");
    };
    let xkb_min = keymap.min_keycode().raw();
    let xkb_max = keymap.max_keycode().raw();
    let mut xkb_state = xkb::State::new(&keymap);
    let mut last_group = u32::MAX;

    let mut devs: Vec<Device> = Vec::new();
    let mut denied_seen: HashSet<String> = HashSet::new();
    let scan_result = scan_for_new_devices(&mut devs, &mut denied_seen);

    if devs.is_empty() {
        let mut denied: Vec<String> =
            denied_seen.iter().filter(|s| !s.starts_with("err:")).cloned().collect();
        if !denied.is_empty() {
            denied.sort();
            bail!(
                "no permission to read the keyboard device(s) {}\n\
                 Retypr needs read access to /dev/input/event*.\n\
                 Install/upgrade the Retypr package (it provides a udev rule), or add your user to the 'input' group:\n  \
                   sudo usermod -aG input $USER\n\
                 Then log out and log back in (or reboot) so the new permissions take effect.",
                denied.join(", ")
            );
        }
        if let Err(e) = scan_result {
            bail!("{e}. No keyboard devices are available for Retypr.");
        }
        bail!(
            "no keyboard devices found in /dev/input (Retypr needs a keyboard with EV_KEY events accessible via /dev/input/event*)"
        );
    }

    init()?;
    let mut mod_counts = [0u32; 4];
    update_phys_mods(&mod_counts);
    let mut last_scan = Instant::now();
    log::info!(
        "listening to {} keyboard device(s); layouts: {}",
        devs.len(),
        model().layouts.join(",")
    );

    // Self-pipe: workers use it to wake the input loop for capture start/release. Without it the
    // 150 ms poll timeout would make every correction wait needlessly.
    let mut wake = [0i32; 2];
    let wake_ok = unsafe { libc::pipe2(wake.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0;
    let wake_read = if wake_ok {
        WAKE_WRITE.store(wake[1], Ordering::SeqCst);
        wake[0]
    } else {
        log::warn!("could not create the input wake pipe: {}", std::io::Error::last_os_error());
        -1
    };

    loop {
        if QUIT.load(Ordering::SeqCst) {
            on_exit();
            if wake_ok {
                WAKE_WRITE.store(-1, Ordering::SeqCst);
                unsafe {
                    libc::close(wake[0]);
                    libc::close(wake[1]);
                }
            }
            return Ok(());
        }
        refresh_x11_group();

        if wake_read >= 0 {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(wake_read, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
        }

        let release = {
            let (shared, _) = capture_shared();
            let st = shared.lock().unwrap_or_else(|p| p.into_inner());
            st.release_req && st.accepted && st.grabbed
        };
        if release {
            release_capture(
                &mut devs,
                &mut xkb_state,
                xkb_min,
                xkb_max,
                &mut last_group,
                &mut mod_counts,
                &handler,
            );
            tick();
            continue;
        }

        let start = {
            let (shared, _) = capture_shared();
            let st = shared.lock().unwrap_or_else(|p| p.into_inner());
            if st.accepted {
                CAPTURE_PRE_REQUEST.store(false, Ordering::SeqCst);
                false
            } else {
                st.start_req || CAPTURE_PRE_REQUEST.swap(false, Ordering::SeqCst)
            }
        };
        if start {
            begin_capture(&mut devs);
        }

        let mut fds: Vec<libc::pollfd> = devs
            .iter()
            .map(|d| libc::pollfd { fd: d.file.as_raw_fd(), events: libc::POLLIN, revents: 0 })
            .collect();
        if wake_read >= 0 {
            fds.push(libc::pollfd { fd: wake_read, events: libc::POLLIN, revents: 0 });
        }
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 150) };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != ErrorKind::Interrupted {
                log::warn!("poll on input devices failed: {e}");
                sleep(Duration::from_millis(50));
            }
        }
        let mut remove: Vec<usize> = Vec::new();
        if r > 0 {
            for (i, pfd) in fds.iter().enumerate().take(devs.len()) {
                if pfd.revents == 0 {
                    continue;
                }
                if pfd.revents & libc::POLLIN != 0
                    && !read_device(
                        &mut devs,
                        i,
                        &mut xkb_state,
                        xkb_min,
                        xkb_max,
                        &mut last_group,
                        &mut mod_counts,
                        &handler,
                    )
                {
                    remove.push(i);
                }
                if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    remove.push(i);
                }
            }
        }
        remove.sort_unstable();
        remove.dedup();
        for &i in remove.iter().rev() {
            if i < devs.len() {
                let dev = devs.remove(i);
                log::info!("keyboard device {} removed", dev.name);
                release_device_keys(dev, &mut xkb_state, xkb_min, xkb_max, &mut mod_counts, &handler);
            }
        }
        if last_scan.elapsed() >= Duration::from_secs(2) {
            last_scan = Instant::now();
            let mut i = devs.len();
            while i > 0 {
                i -= 1;
                if !devs[i].path.exists() {
                    let dev = devs.remove(i);
                    log::info!("keyboard device {} removed", dev.name);
                    release_device_keys(dev, &mut xkb_state, xkb_min, xkb_max, &mut mod_counts, &handler);
                }
            }
            if let Err(e) = scan_for_new_devices(&mut devs, &mut denied_seen) {
                log::debug!("{e}");
            }
        }
        tick();
    }
}

// ───────────────────────── tests ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosmic_ron_config_is_parsed() {
        let text = r#"(
            rules: "",
            model: "pc105",
            layout: "us,ru",
            variant: ",",
            options: None,
            repeat_delay: 600,
            repeat_rate: 25,
        )"#;
        let cfg = parse_xkb_ron(text).unwrap();
        assert_eq!(cfg.rules, "evdev");
        assert_eq!(cfg.model, "pc105");
        assert_eq!(cfg.layout, "us,ru");
        assert_eq!(cfg.variant, "");
        assert_eq!(cfg.options, None);
    }

    #[test]
    fn cosmic_ron_variants_options_and_comments() {
        let text = r#"// comment
        (
            layout: "us,de",
            variant: ", nodeadkeys",
            options: Some("grp:alt_shift_toggle"),
            /* nested */
        )"#;
        let cfg = parse_xkb_ron(text).unwrap();
        assert_eq!(cfg.layout, "us,de");
        assert_eq!(cfg.variant, ",nodeadkeys");
        assert_eq!(cfg.options.as_deref(), Some("grp:alt_shift_toggle"));
        let cfg = parse_xkb_ron(r#"(layout: "us,ru", variant: ",", options: Some(""))"#).unwrap();
        assert_eq!(cfg.variant, "");
        assert_eq!(cfg.options, None);
    }

    #[test]
    fn setxkbmap_output_is_parsed() {
        let text = "WARNING: Running setxkbmap against an Xwayland server\n\
                    rules:      evdev\n\
                    model:      pc105\n\
                    layout:     us,ru\n\
                    variant:    ,\n";
        let cfg = parse_setxkbmap_query(text).unwrap();
        assert_eq!(cfg.rules, "evdev");
        assert_eq!(cfg.model, "pc105");
        assert_eq!(cfg.layout, "us,ru");
        assert_eq!(cfg.variant, "");
        assert!(parse_setxkbmap_query("WARNING\nrules: evdev\n").is_none());
    }

    #[test]
    fn layout_codes_map_to_languages() {
        assert_eq!(layout_to_lang("us"), Some(Lang::EN));
        assert_eq!(layout_to_lang("ru"), Some(Lang::RU));
        assert_eq!(layout_to_lang("ua"), Some(Lang::UK));
        assert_eq!(layout_to_lang("by"), Lang::from_code("be"));
        assert_eq!(layout_to_lang("be"), Lang::from_code("fr"));
        assert_eq!(layout_to_lang("de"), Lang::from_code("de"));
        assert_eq!(layout_to_lang("gr"), Lang::from_code("el"));
        assert_eq!(layout_to_lang("unknown"), None);
    }

    #[test]
    fn key_capability_bitmap() {
        // KEY_A=30, KEY_SPACE=57, KEY_ENTER=28, KEY_LEFTSHIFT=42 all in word 0.
        let word = (1u64 << 30) | (1u64 << 57) | (1u64 << 28) | (1u64 << 42);
        assert!(parse_key_capabilities(&format!("{word:x}")));
        // Only KEY_A: not a keyboard (missing space/enter/shift).
        assert!(!parse_key_capabilities(&format!("{:x}", 1u64 << 30)));
        // The real layout of the bitmap printed by sysfs has the highest word first:
        // a key in word 1 (code 64+8) must be found after reversing the words.
        let high = 1u64 << 8; // bit 72 = 64 + 8
        assert!(parse_key_capabilities(&format!("{high:x} {word:x}")));
        assert!(!parse_key_capabilities("not-hex"));
    }

    #[test]
    fn uinput_batch_is_one_contiguous_buffer() {
        // Every key (press/release) is serialized as EV_KEY + SYN_REPORT into the same buffer, so
        // the whole sequence can be written to /dev/uinput in a single write().
        let ev = std::mem::size_of::<UInputEvent>();
        let mut out = Vec::new();
        UInputKeyboard::push_key(&mut out, KEY_BACKSPACE, true);
        UInputKeyboard::push_key(&mut out, KEY_BACKSPACE, false);
        UInputKeyboard::push_key(&mut out, KEY_TAB, true);
        assert_eq!(out.len(), 6 * ev);
        let read = |i: usize| -> (u16, u16, i32) {
            let off = i * ev;
            let e = unsafe { std::ptr::read_unaligned(out.as_ptr().add(off).cast::<UInputEvent>()) };
            (e.type_, e.code, e.value)
        };
        assert_eq!(read(0), (EV_KEY, KEY_BACKSPACE, 1));
        assert_eq!(read(1), (EV_SYN, 0, 0));
        assert_eq!(read(2), (EV_KEY, KEY_BACKSPACE, 0));
        assert_eq!(read(3), (EV_SYN, 0, 0));
        assert_eq!(read(4), (EV_KEY, KEY_TAB, 1));
        assert_eq!(read(5), (EV_SYN, 0, 0));
    }

    #[test]
    fn evdev_key_names_and_classes() {
        assert_eq!(key_name(119), "pause");
        assert_eq!(key_name(411), "break");
        assert_eq!(key_name(99), "printscreen");
        assert_eq!(key_name(183), "f13");
        assert_eq!(key_name(194), "f24");
        assert_eq!(key_name(38), "l");
        assert_eq!(key_name(11), "0");
        assert_eq!(key_class(42), K::Shift);
        assert_eq!(key_class(57), K::Space);
        assert_eq!(key_class(14), K::Backspace);
        assert_eq!(key_class(28), K::Reset);
        assert_eq!(key_class(105), K::Reset);
        assert_eq!(key_class(41), K::Char);
        assert_eq!(mod_bit(54), Some(MOD_SHIFT));
        assert_eq!(mod_bit(126), Some(MOD_META));
    }

    #[test]
    fn xkb_conversion_us_ru() {
        let cfg = XkbConfig { rules: "evdev".into(), model: "pc105".into(), layout: "us,ru".into(), variant: String::new(), options: None };
        let m = build_model_from_config(&cfg);
        assert_eq!(m.layouts, vec!["us", "ru"]);
        assert_eq!(m.langs, vec![Some(Lang::EN), Some(Lang::RU)]);
        let map = m.pairs[0][1].as_ref().expect("us->ru map");
        let convert_with = |text: &str, from: usize, to: usize| -> String {
            let map = m.pairs[from][to].as_ref().unwrap();
            text.chars().map(|c| *map.get(&c).unwrap_or(&c)).collect()
        };
        assert_eq!(convert_with("ghbdtn", 0, 1), "привет");
        assert_eq!(convert_with("Ghbdtn", 0, 1), "Привет");
        assert_eq!(convert_with("Руддщ", 1, 0), "Hello");
        assert_eq!(convert_with("`", 0, 1), "ё");
        assert!(map.contains_key(&'a'));
    }

    #[test]
    fn xkb_typing_positions_us_ru() {
        let cfg = XkbConfig { rules: "evdev".into(), model: "pc105".into(), layout: "us,ru".into(), variant: String::new(), options: None };
        let m = build_model_from_config(&cfg);
        assert_eq!(m.typing[0].get(&'a'), Some(&(30, 0)));
        assert_eq!(m.typing[0].get(&'A'), Some(&(30, 1)));
        assert_eq!(m.typing[0].get(&' '), Some(&(57, 0)));
        assert_eq!(m.typing[1].get(&' '), Some(&(57, 0)));
        assert_eq!(m.typing[1].get(&'ф'), Some(&(30, 0)));
        assert_eq!(m.typing[1].get(&'Ф'), Some(&(30, 1)));
        assert_eq!(m.typing[1].get(&'ч'), Some(&(45, 0)));
        assert_eq!(m.typing[1].get(&'Ч'), Some(&(45, 1)));
        assert_eq!(m.typing[1].get(&'ё'), Some(&(41, 0)));
        assert_eq!(m.typing[1].get(&'Ё'), Some(&(41, 1)));
        assert!(!m.typing[0].contains_key(&'ф'));
        assert!(!m.typing[1].contains_key(&'a'));
    }

    #[test]
    fn xkb_state_text_and_group_switching() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let cfg = XkbConfig { rules: "evdev".into(), model: "pc105".into(), layout: "us,ru".into(), variant: String::new(), options: None };
        let keymap = compile_keymap(&ctx, &cfg).expect("us,ru keymap");
        let mut state = xkb::State::new(&keymap);
        let a = Keycode::new(30 + 8);
        let shift = Keycode::new(42 + 8);
        // US group
        state.update_mask(0, 0, 0, 0, 0, 0);
        assert_eq!(state.key_get_utf8(a), "a");
        // Shift press
        state.update_key(shift, KeyDirection::Down);
        assert_eq!(state.key_get_utf8(a), "A");
        // Switch to group 1 while Shift is held, preserving modifiers via update_mask
        let dep = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        state.update_mask(dep, 0, 0, 0, 0, 1);
        assert_eq!(state.key_get_utf8(a), "Ф");
        assert_eq!(state.key_get_utf8(Keycode::new(57 + 8)), " ");
        state.update_key(shift, KeyDirection::Up);
        assert_eq!(state.key_get_utf8(a), "ф");
        // Back to US
        let dep = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        state.update_mask(dep, 0, 0, 0, 0, 0);
        assert_eq!(state.key_get_utf8(a), "a");
    }

    #[test]
    fn replay_skips_pre_grab_events_and_reset_keyups() {
        let mut preheld: HashSet<u16> = [45].into_iter().collect();
        let pre = BufferedKey { dev: "event0".into(), code: 45, value: 0, replay: false };
        assert!(!should_forward_replay(&pre, true, &mut preheld));
        assert_eq!(preheld, [45].into_iter().collect());

        let held_up = BufferedKey { dev: "event0".into(), code: 45, value: 0, replay: true };
        assert!(!should_forward_replay(&held_up, true, &mut preheld));
        assert!(preheld.is_empty());

        let again = BufferedKey { dev: "event0".into(), code: 45, value: 1, replay: true };
        assert!(should_forward_replay(&again, true, &mut preheld));

        // Without the reset batch (replacement failed before sending it), the key-up is replayed.
        let mut preheld: HashSet<u16> = [45].into_iter().collect();
        assert!(should_forward_replay(&held_up, false, &mut preheld));
    }

    #[test]
    fn typing_key_filter_ignores_mouse_and_non_key_values() {
        assert!(is_typing_key(45, 1));
        assert!(is_typing_key(45, 0));
        assert!(is_typing_key(45, 2));
        assert!(!is_typing_key(0x110, 1)); // mouse button
        assert!(!is_typing_key(45, 3));
    }
}
