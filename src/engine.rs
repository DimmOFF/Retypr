use crate::{
    config::Config,
    detector::Detector,
    hotkey::{Action, Bindings, Modifier},
    lang::Lang,
    os::{self, AfterConvert, KeyEvent, LayoutId, K},
    sound::{SoundEvent, Sounds},
    state::{self, AppMode},
};
use std::{
    collections::HashSet,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Maximum time between releasing one modifier tap and pressing it again.
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);
/// A modifier held longer than this is not a tap (it was probably part of a chord).
const DOUBLE_TAP_PRESS: Duration = Duration::from_millis(350);

/// Detects two quick taps of the same modifier without any other key in between.
#[derive(Default)]
struct DoubleTap {
    down: [Option<Instant>; 4],
    /// The modifier was used with another key, so its release must not count as a tap.
    used: [bool; 4],
    /// (modifier, press time, release time) of the last clean tap.
    last: Option<(Modifier, Instant, Instant)>,
}

impl DoubleTap {
    fn modifier_down(&mut self, modifier: Modifier, now: Instant) -> bool {
        let i = modifier.index();
        if self.down[i].is_some() {
            return false; // auto-repeat while the key is held
        }
        self.down[i] = Some(now);
        self.used[i] = false;
        if (0..self.down.len()).any(|j| j != i && self.down[j].is_some()) {
            // A modifier held together with another one is a chord, not a tap.
            for j in 0..self.down.len() {
                if self.down[j].is_some() {
                    self.used[j] = true;
                }
            }
            self.last = None;
            return false;
        }
        // Any modifier press ends the previous tap: either it becomes a double tap, or the
        // sequence is broken by a different modifier.
        let Some((last_modifier, down_at, up_at)) = self.last.take() else {
            return false;
        };
        let fired = last_modifier == modifier
            && now.saturating_duration_since(up_at) <= DOUBLE_TAP_WINDOW
            && up_at.saturating_duration_since(down_at) <= DOUBLE_TAP_PRESS;
        if fired {
            self.used[i] = true; // a third tap must not fire again
        }
        fired
    }

    fn modifier_up(&mut self, modifier: Modifier, now: Instant) {
        let i = modifier.index();
        if let Some(down_at) = self.down[i].take() {
            if !self.used[i] {
                self.last = Some((modifier, down_at, now));
            }
        }
    }

    /// A non-modifier key was pressed: the modifier was used in a chord, not tapped alone.
    fn cancel(&mut self) {
        self.last = None;
        for i in 0..self.down.len() {
            if self.down[i].is_some() {
                self.used[i] = true;
            }
        }
    }
}

struct Rules {
    disabled: HashSet<String>,
    no_auto: HashSet<String>,
    no_switch: HashSet<String>,
}

impl Rules {
    fn from_config(cfg: &Config) -> Self {
        let set = |v: &Vec<String>| v.iter().map(|s| s.trim().to_lowercase()).collect();
        Self {
            disabled: set(&cfg.disabled_apps),
            no_auto: set(&cfg.auto_exclude_apps),
            no_switch: set(&cfg.no_layout_switch_apps),
        }
    }

    /// Should converted text be accompanied by a layout switch in this app?
    fn switches_layout(&self, app: &str) -> bool {
        !self.no_switch.contains(app)
    }

    fn mode_for(&self, app: &str) -> AppMode {
        if app.is_empty() {
            AppMode::Normal
        } else if self.disabled.contains(app) {
            AppMode::Off
        } else if self.no_auto.contains(app) {
            AppMode::NoAuto
        } else {
            AppMode::Normal
        }
    }
}

/// Cycling state for a word. We always convert from the ORIGINAL text, so cycling never accumulates losses.
struct Cycle {
    origin_text: String,
    origin: LayoutId,
    shown: LayoutId,
}

/// The same for selected text.
struct SelCycle {
    origin_text: String,
    origin: LayoutId,
    shown: LayoutId,
    shown_text: String,
}

pub struct Engine {
    det: Arc<Detector>,
    sounds: Arc<Sounds>,
    busy: Arc<AtomicBool>,
    after: AfterConvert,
    rules: Rules,
    mode: AppMode,
    /// false in apps listed in `no_layout_switch_apps`
    switch_layout: bool,
    keys: Bindings,
    /// languages that do not take part in auto-switching
    disabled_langs: HashSet<Lang>,
    /// keys whose press we swallowed as a hotkey (so the release / auto-repeat is swallowed as well)
    swallowed: HashSet<&'static str>,
    /// double taps of Ctrl / Alt / Shift / Win
    taps: DoubleTap,
    word: Vec<char>, // the current / last word, as it is on screen right now
    tail: String,    // spaces after the word
    /// Auto-switching is waiting for the Space release: typing the corrected word while the physical
    /// Space is still held makes the compositor/app drop the synthetic trailing space as a duplicate.
    auto_pending: bool,
    /// Characters the user typed after that Space went down but before it was released (fast typing
    /// rollover). They are on screen after the word and its space, so the pending correction must
    /// erase and retype them too instead of cancelling.
    auto_rolled: Vec<char>,
    cycle: Option<Cycle>,
    sel: Arc<Mutex<Option<SelCycle>>>,
    shift: bool,
    ctrl: bool,
    alt: bool,
    meta: bool,
}

/// Run an action on another thread (the keyboard hook must return quickly).
fn run_busy<F>(busy: &Arc<AtomicBool>, f: F)
where
    F: FnOnce() -> anyhow::Result<()> + Send + 'static,
{
    busy.store(true, Ordering::SeqCst);
    let b = busy.clone();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        match result {
            Ok(Err(e)) => log::error!("action failed: {e:#}"),
            Err(_) => log::error!("action panicked"),
            Ok(Ok(())) => {}
        }
        // On Linux the physical keyboard stays captured until the input loop has replayed the
        // keys typed during the replacement. Those replayed events must update the engine, so it
        // has to accept them right now (no busy tail).
        #[cfg(target_os = "linux")]
        {
            b.store(false, Ordering::SeqCst);
            os::finish_input_capture();
        }
        #[cfg(not(target_os = "linux"))]
        {
            thread::sleep(Duration::from_millis(30));
            b.store(false, Ordering::SeqCst);
        }
    });
}

fn parse_disabled(cfg: &Config) -> HashSet<Lang> {
    cfg.disabled_languages.iter().filter_map(|c| Lang::from_code(c)).collect()
}

/// Split on-screen text into the current/last word and the trailing spaces after it.
fn split_word_tail(text: &str) -> (Vec<char>, String) {
    let trimmed = text.trim_end_matches(' ');
    let tail = text[trimmed.len()..].to_string();
    let last = trimmed.rsplit(' ').next().unwrap_or("");
    (last.chars().collect(), tail)
}

impl Engine {
    /// Apply a re-read config on the fly (the caller loads the heavy part - dictionaries - beforehand).
    pub fn reconfigure(&mut self, cfg: &Config, keys: Bindings, det: Detector) {
        self.rules = Rules::from_config(cfg);
        self.keys = keys;
        self.det = Arc::new(det);
        self.sounds = Arc::new(Sounds::new(cfg.sounds.clone()));
        self.after = AfterConvert::from_config(cfg);
        self.disabled_langs = parse_disabled(cfg);
        self.swallowed.clear();
        self.taps = DoubleTap::default();
        self.reset();
        self.refresh_app();
    }

    pub fn new(cfg: Config, keys: Bindings) -> Self {
        let rules = Rules::from_config(&cfg);
        let app = os::foreground_app();
        let mode = rules.mode_for(&app);
        let switch_layout = rules.switches_layout(&app);
        state::set_app_mode(mode);
        Self {
            det: Arc::new(Detector::new(&cfg)),
            sounds: Arc::new(Sounds::new(cfg.sounds.clone())),
            after: AfterConvert::from_config(&cfg),
            busy: Arc::new(AtomicBool::new(false)),
            rules,
            mode,
            switch_layout,
            keys,
            disabled_langs: parse_disabled(&cfg),
            swallowed: HashSet::new(),
            taps: DoubleTap::default(),
            word: vec![],
            tail: String::new(),
            auto_pending: false,
            auto_rolled: Vec::new(),
            cycle: None,
            sel: Arc::new(Mutex::new(None)),
            shift: false,
            ctrl: false,
            alt: false,
            meta: false,
        }
    }

    fn reset(&mut self) {
        self.word.clear();
        self.tail.clear();
        self.auto_pending = false;
        self.auto_rolled.clear();
        self.cycle = None;
        if let Ok(mut g) = self.sel.try_lock() {
            *g = None;
        }
    }

    fn set_mode(&mut self, mode: AppMode) {
        self.mode = mode;
        state::set_app_mode(mode); // the tray icon follows (see state.rs)
    }

    fn refresh_app(&mut self) {
        let app = os::foreground_app();
        let mode = self.rules.mode_for(&app);
        self.switch_layout = self.rules.switches_layout(&app);
        self.set_mode(mode);
        log::debug!("app: {app:?}, mode: {mode:?}, switch layout: {}", self.switch_layout);
    }

    /// Is this a hotkey? Some(true): the event was swallowed; None: not our key.
    fn hotkey(&mut self, ev: &KeyEvent) -> Option<bool> {
        if ev.name.is_empty() {
            return None;
        }
        if !ev.down {
            return if self.swallowed.remove(ev.name) { Some(true) } else { None };
        }
        if self.swallowed.contains(ev.name) {
            return Some(true); // auto-repeat of a held hotkey
        }
        let action = self.keys.find(ev.name, self.ctrl, self.alt, self.shift, self.meta)?;
        self.swallowed.insert(ev.name);
        if self.alt || self.meta {
            os::mask_menu();
        }
        if !self.busy.load(Ordering::SeqCst) {
            self.run_action(action);
        }
        Some(true)
    }

    fn run_action(&mut self, a: Action) {
        match a {
            Action::Word => {
                if !self.word.is_empty() {
                    self.cycle_word();
                }
            }
            Action::Selection => self.cycle_selection(),
            Action::ToggleAuto => state::set_auto(!state::auto()), // the tray refreshes itself
            Action::ToggleApp => self.toggle_app_auto(),
        }
    }

    /// true = swallow the event (the application will not see it).
    fn fire_double(&mut self, modifier: Modifier) {
        if self.mode == AppMode::Off || self.busy.load(Ordering::SeqCst) {
            return;
        }
        let Some(action) = self.keys.find_double(modifier) else { return };
        if matches!(modifier, Modifier::Alt | Modifier::Meta) {
            os::mask_menu();
        }
        self.run_action(action);
    }

    pub fn handle(&mut self, ev: &KeyEvent) -> bool {
        // Always track the modifiers
        let now = Instant::now();
        match ev.key {
            K::Shift => {
                let fire = if ev.down {
                    self.taps.modifier_down(Modifier::Shift, now)
                } else {
                    self.taps.modifier_up(Modifier::Shift, now);
                    false
                };
                self.shift = ev.down;
                if fire {
                    self.fire_double(Modifier::Shift);
                }
                return false;
            }
            K::Ctrl => {
                let fire = if ev.down {
                    self.taps.modifier_down(Modifier::Ctrl, now)
                } else {
                    self.taps.modifier_up(Modifier::Ctrl, now);
                    false
                };
                self.ctrl = ev.down;
                if fire {
                    self.fire_double(Modifier::Ctrl);
                }
                return false;
            }
            K::Alt => {
                let fire = if ev.down {
                    self.taps.modifier_down(Modifier::Alt, now)
                } else {
                    self.taps.modifier_up(Modifier::Alt, now);
                    false
                };
                self.alt = ev.down;
                if fire {
                    self.fire_double(Modifier::Alt);
                }
                return false;
            }
            K::Meta => {
                let fire = if ev.down {
                    self.taps.modifier_down(Modifier::Meta, now)
                } else {
                    self.taps.modifier_up(Modifier::Meta, now);
                    false
                };
                self.meta = ev.down;
                if fire {
                    self.fire_double(Modifier::Meta);
                }
                return false;
            }
            _ => {}
        }
        if ev.down {
            self.taps.cancel();
        }
        // Synthetic event: the focused window changed / a mouse click - drop the word, recompute the mode
        if ev.key == K::Reset && ev.down && ev.name.is_empty() {
            self.refresh_app();
            self.reset();
            return false;
        }
        if self.mode == AppMode::Off {
            self.auto_pending = false;
            return false;
        }
        if let Some(swallow) = self.hotkey(ev) {
            return swallow;
        }
        // Auto-correction runs when the Space is released, not while it is still held: a synthetic
        // Space press sent while the physical one is down is treated as a duplicate and dropped,
        // which used to make the corrected word lose its trailing space.
        if ev.key == K::Space && !ev.down {
            if std::mem::take(&mut self.auto_pending) {
                let rolled = std::mem::take(&mut self.auto_rolled);
                if self.busy.load(Ordering::SeqCst) {
                    self.fold_rolled(rolled);
                } else {
                    self.try_auto(rolled);
                }
            } else {
                self.auto_rolled.clear();
            }
            return false;
        }
        if ev.key == K::Reset && ev.down {
            self.reset(); // Enter, Tab, arrows, Esc...
            return false;
        }
        if !ev.down || self.busy.load(Ordering::SeqCst) {
            return false;
        }
        if self.ctrl || self.alt || self.meta {
            self.reset(); // Ctrl+V, Alt+Tab and the like
            return false;
        }
        match ev.key {
            K::Backspace => {
                self.cycle = None;
                if self.auto_pending && !self.auto_rolled.is_empty() {
                    self.auto_rolled.pop();
                } else if !self.tail.is_empty() {
                    self.tail.pop();
                    if self.tail.is_empty() {
                        self.auto_pending = false;
                    }
                } else {
                    self.word.pop();
                }
            }
            K::Space => {
                if self.auto_pending && !self.auto_rolled.is_empty() {
                    // An extra space after the rolled characters: keep their screen order.
                    self.auto_rolled.push(' ');
                } else if !self.word.is_empty() {
                    self.tail.push(' ');
                    if state::auto() && self.mode == AppMode::Normal && self.tail.len() == 1 {
                        self.auto_pending = true;
                    }
                }
            }
            K::Char => {
                if !ev.text.is_empty() && ev.text.chars().all(|c| !c.is_control()) {
                    if self.auto_pending {
                        // Fast typing: the next word started before Space was released. Keep the
                        // pending correction and remember these characters; it will erase and retype
                        // them together with the word.
                        self.auto_rolled.extend(ev.text.chars());
                    } else {
                        if !self.tail.is_empty() { self.reset(); }
                        self.cycle = None;
                        self.word.extend(ev.text.chars());
                    }
                }
            }
            _ => {}
        }
        false
    }

    /// Auto-switching: the word has just been finished with a space.
    /// Among the installed layouts (languages not disabled in the settings) the detector picks the right one.
    /// `rolled` are characters typed after the Space went down but before it was released.
    fn try_auto(&mut self, rolled: Vec<char>) {
        if self.cycle.is_some() {
            self.fold_rolled(rolled);
            return; // the user already converted this word by hand
        }
        let cur = os::current_layout();
        let Some(cl) = os::layout_lang(cur) else {
            self.fold_rolled(rolled);
            return;
        };
        if self.disabled_langs.contains(&cl) {
            self.fold_rolled(rolled);
            return;
        }
        let mut cands: Vec<(LayoutId, Lang)> = vec![];
        for l in os::layouts() {
            if l == cur {
                continue;
            }
            if let Some(g) = os::layout_lang(l) {
                if g != cl && !self.disabled_langs.contains(&g) && !cands.iter().any(|(_, x)| *x == g) {
                    cands.push((l, g));
                }
            }
        }
        if cands.is_empty() {
            self.fold_rolled(rolled);
            return;
        }
        let w: String = self.word.iter().collect();
        match self.det.pick_target(&w, (cur, cl), &cands, |t, f, to| os::convert(t, f, to)) {
            Some(to) => self.apply(w, cur, to, SoundEvent::Auto, rolled),
            None => self.fold_rolled(rolled),
        }
    }

    /// No automatic correction replaces the pending word: the rolled characters are just the
    /// current word being typed.
    fn fold_rolled(&mut self, rolled: Vec<char>) {
        if rolled.is_empty() {
            return;
        }
        let text: String = rolled.into_iter().collect();
        self.set_current_word(&text);
        self.cycle = None;
    }

    fn set_current_word(&mut self, text: &str) {
        let (word, tail) = split_word_tail(text);
        self.word = word;
        self.tail = tail;
    }

    /// Replace the word with `origin_text` as if it had been typed in layout `target`.
    /// `rolled` are characters typed after the trailing Space went down (fast typing rollover);
    /// they are erased and retyped together with the word.
    fn apply(&mut self, origin_text: String, origin: LayoutId, target: LayoutId, snd: SoundEvent, rolled: Vec<char>) {
        let text = os::convert(&origin_text, origin, target);
        let rolled_text: String = rolled.iter().collect();
        let rolled_out = if self.switch_layout { os::convert(&rolled_text, origin, target) } else { rolled_text };
        let erase = self.word.len() + self.tail.chars().count() + rolled.len();
        let out = format!("{text}{}{}", self.tail, rolled_out);
        if rolled.is_empty() {
            self.word = text.chars().collect();
            self.cycle = Some(Cycle { origin_text, origin, shown: target });
        } else {
            // The next word is already in progress on screen: after the replacement it is the
            // current word, already in the layout selected for the correction.
            self.set_current_word(&rolled_out);
            self.cycle = None;
        }

        let sounds = self.sounds.clone();
        let to = if self.switch_layout { Some(target) } else { None };
        // Ask the Linux input loop to capture the physical keyboard(s) before the worker sends
        // anything; events typed during the replacement are replayed afterwards in order.
        #[cfg(target_os = "linux")]
        os::prepare_input_capture();
        run_busy(&self.busy, move || {
            os::replace_typed(erase, &out, to)?;
            sounds.play(snd);
            Ok(())
        });
    }

    /// Action `toggle_app_auto` (Alt+Shift+Pause by default): auto-switching for the current app (saved to config.toml).
    fn toggle_app_auto(&mut self) {
        let app = os::foreground_app();
        if app.is_empty() {
            return;
        }
        let excluded = if self.rules.no_auto.remove(&app) {
            false
        } else {
            self.rules.no_auto.insert(app.clone());
            true
        };
        let mode = self.rules.mode_for(&app);
        self.set_mode(mode);
        println!("{app}: auto-switching {}", if excluded { "OFF" } else { "ON" });
        self.sounds.play(SoundEvent::Rule);

        thread::spawn(move || {
            if let Ok(mut c) = Config::load_or_create() {
                c.auto_exclude_apps.retain(|x| !x.eq_ignore_ascii_case(&app));
                if excluded {
                    c.auto_exclude_apps.push(app);
                }
                if let Err(e) = c.save() {
                    log::warn!("could not save config: {e:#}");
                }
            }
        });
    }

    /// convert_word: the next layout in the cycle for the last word.
    fn cycle_word(&mut self) {
        // If fast typing already started the next word before Space was released, that is the
        // current word now.
        if !self.auto_rolled.is_empty() {
            let rolled = std::mem::take(&mut self.auto_rolled);
            self.fold_rolled(rolled);
        }
        self.auto_pending = false;
        let (origin_text, origin, shown) = match &self.cycle {
            Some(c) => (c.origin_text.clone(), c.origin, c.shown),
            None => {
                let cur = os::current_layout();
                (self.word.iter().collect(), cur, cur)
            }
        };
        let target = os::next_layout(shown);
        if target == shown {
            return; // only one layout is installed
        }
        self.apply(origin_text, origin, target, SoundEvent::Manual, Vec::new());
    }

    /// convert_selection: the next layout in the cycle for the selected text.
    fn cycle_selection(&mut self) {
        let st = self.sel.clone();
        let sounds = self.sounds.clone();
        let mut after = self.after;
        after.switch_layout = self.switch_layout;
        run_busy(&self.busy, move || {
            os::convert_selection(after, move |sel, cur| {
                let mut g = st.lock().unwrap_or_else(|p| p.into_inner());
                // Continue the cycle only if exactly the text we pasted is selected
                let (origin_text, origin, shown) = match g.as_ref() {
                    Some(c) if c.shown_text == sel => (c.origin_text.clone(), c.origin, c.shown),
                    _ => (sel.to_string(), cur, cur),
                };
                let target = os::next_layout(shown);
                if target == shown {
                    return None;
                }
                let text = os::convert(&origin_text, origin, target);
                *g = Some(SelCycle { origin_text, origin, shown: target, shown_text: text.clone() });
                Some((text, target))
            })?;
            sounds.play(SoundEvent::Selection);
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_modes() {
        let mut cfg = Config::default();
        cfg.disabled_apps = vec!["Game.exe".into()];
        let r = Rules::from_config(&cfg);
        assert_eq!(r.mode_for("game.exe"), AppMode::Off);
        assert_eq!(r.mode_for("code.exe"), AppMode::NoAuto);
        assert_eq!(r.mode_for("notepad.exe"), AppMode::Normal);
        assert_eq!(r.mode_for(""), AppMode::Normal);
    }

    #[test]
    fn layout_switching_can_be_turned_off_per_app() {
        let mut cfg = Config::default();
        cfg.no_layout_switch_apps = vec!["PhotoCraft.exe".into()];
        let r = Rules::from_config(&cfg);
        assert!(!r.switches_layout("photocraft.exe"));
        assert!(r.switches_layout("notepad.exe"));
        assert!(r.switches_layout(""));
    }

    #[test]
    fn disabled_languages_parse() {
        let mut cfg = Config::default();
        cfg.disabled_languages = vec!["de".into(), "bogus".into()];
        let s = parse_disabled(&cfg);
        assert!(s.contains(&Lang(0x07)));
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn split_word_tail_handles_rollover_text() {
        assert_eq!(split_word_tail("ghbdtn "), ("ghbdtn".chars().collect(), " ".into()));
        assert_eq!(split_word_tail("ghbdtn w"), ("w".chars().collect(), String::new()));
        assert_eq!(split_word_tail("ghbdtn wo "), ("wo".chars().collect(), " ".into()));
        assert_eq!(split_word_tail("ghbdtn a b "), ("b".chars().collect(), " ".into()));
        assert_eq!(split_word_tail("   "), (vec![], "   ".into()));
        assert_eq!(split_word_tail(""), (vec![], String::new()));
    }

    #[test]
    fn double_tap_detection() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let mut d = DoubleTap::default();
        assert!(!d.modifier_down(Modifier::Ctrl, at(0)));
        d.modifier_up(Modifier::Ctrl, at(40));
        assert!(d.modifier_down(Modifier::Ctrl, at(200)));
        d.modifier_up(Modifier::Ctrl, at(240));
        // A third quick tap must not fire again
        assert!(!d.modifier_down(Modifier::Ctrl, at(300)));
    }

    #[test]
    fn double_tap_ignores_chords_and_slow_taps() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);

        // Ctrl+C breaks the double tap
        let mut d = DoubleTap::default();
        assert!(!d.modifier_down(Modifier::Ctrl, at(0)));
        d.cancel();
        d.modifier_up(Modifier::Ctrl, at(40));
        assert!(!d.modifier_down(Modifier::Ctrl, at(150)));

        // Ctrl+Shift chords never look like taps
        let mut d = DoubleTap::default();
        assert!(!d.modifier_down(Modifier::Ctrl, at(0)));
        assert!(!d.modifier_down(Modifier::Shift, at(20)));
        d.modifier_up(Modifier::Ctrl, at(60));
        d.modifier_up(Modifier::Shift, at(70));
        assert!(!d.modifier_down(Modifier::Ctrl, at(120)));

        // Too long between taps
        let mut d = DoubleTap::default();
        assert!(!d.modifier_down(Modifier::Alt, at(0)));
        d.modifier_up(Modifier::Alt, at(50));
        assert!(!d.modifier_down(Modifier::Alt, at(600)));

        // A long hold is not a tap
        let mut d = DoubleTap::default();
        assert!(!d.modifier_down(Modifier::Shift, at(0)));
        d.modifier_up(Modifier::Shift, at(1000));
        assert!(!d.modifier_down(Modifier::Shift, at(1100)));

        // Different modifiers are independent
        let mut d = DoubleTap::default();
        assert!(!d.modifier_down(Modifier::Ctrl, at(0)));
        d.modifier_up(Modifier::Ctrl, at(30));
        assert!(!d.modifier_down(Modifier::Alt, at(100)));
    }
}
