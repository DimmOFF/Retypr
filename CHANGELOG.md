# Changelog

## 0.4.5
* Fix the first letter of the next word disappearing after automatic correction during fast typing on
  Linux/Wayland (e.g. `грузиться ёрный экран` instead of `грузиться чёрный экран`): the rolled key was
  still held down, so the compositor treated the synthetic press of the same keycode as an auto-repeat
  and dropped it. The keys held when a replacement starts are now released before the synthetic text is
  typed.
* Make Linux/Wayland correction atomic against fast typing by temporarily grabbing the physical
  keyboard during the replacement (`EVIOCGRAB`) and replaying keys typed meanwhile in order after the
  corrected text is inserted; unlike Windows `SendInput`, physical and virtual devices are separate
  event streams, so without this a keystroke could interleave with or overtake the replacement.

## 0.4.4
* Fix automatic correction being skipped completely when typing fast: pressing the first key of the next
  word before releasing Space reset the pending word (`auto_pending` was cleared), so on Space release
  there was nothing left to correct. Characters typed before Space is released are now remembered and the
  pending correction erases and retypes them together with the word (converted to the target layout), so
  the next word is not lost and appears in the right order.
* Restore the 12 ms pause after the compositor acknowledges a layout change before typing keycodes;
  the shortened 2 ms pause could type the converted word in the old layout, making it look untranslated.

## 0.4.3
* Fix fast typing interleaving with automatic correction on Linux/Wayland: the corrected word could be
  inserted into the middle of the next word. Synthetic keystrokes were written to `/dev/uinput` one by
  one with a 2 ms pause per key (tens of milliseconds for a word), so keys typed by the user landed in
  between them. The backspaces, the corrected text (and clipboard shortcuts) are now serialized into a
  single buffer and written in one call, giving the same "atomic batch" behaviour as `SendInput` on
  Windows: the user's next keystrokes can only land before or after the replacement, never inside it.
  The post-switch layout delay is also reduced.

## 0.4.2
* Fix the missing trailing space when auto-correcting **English → Russian**. The synthetic typing map only
  contained keys that xkbcommon reports for every layout group; keys defined in just one group (Space, digits)
  were missing from the Russian map, so the trailing space was silently skipped. Such keys are now available
  in every layout. This also makes digits and other common keys type correctly after conversion.
* The 0.4.1 fix is included: auto-switching waits for the physical Space release, so the synthetic trailing
  space is not dropped as a duplicate of the still-held physical key on Wayland.

## 0.4.1
* Fix the trailing space disappearing after automatic word correction on Linux/Wayland. Auto-switching now
  waits for the physical Space key release before erasing and retyping the word, so the synthetic trailing
  space is not dropped as a duplicate of the still-held physical key.

## 0.4.0
* **Flexible hotkeys**: *Settings > Hotkeys* now has a **Record** button that captures any key combination
  (press `Esc` to cancel) instead of requiring the drop-downs only; the manual modifier chips and key list are
  still available for keys that cannot be captured (such as `Pause`).
* **Double-tap shortcuts**: bind a double press of `Ctrl`, `Shift`, `Alt` or `Win` to any action, either by
  double-tapping the modifier while recording or with the "Or double-tap" selector. Config syntax:
  `DoubleCtrl`, `DoubleShift`, `DoubleAlt`, `DoubleWin` (also accepts `Ctrl+Ctrl`, `Shift+Shift`, etc.).
  Double taps are detected only when the modifier is pressed twice alone within ~400 ms; chords and key repeats
  are ignored.
* Hotkeys now support punctuation keys: `-`, `=`, `[`, `]`, `\`, `;`, `'`, `,`, `.`, `/` and `+`
  (config names: `Minus`, `Equals`, `OpenBracket`, `CloseBracket`, `Backslash`, `Semicolon`, `Quote`,
  `Comma`, `Period`, `Slash`, `Plus`).

## 0.3.0
* **Linux support**: tray icon (StatusNotifierItem), settings window, start at login, and a `.deb` package
  (`packaging/linux/build-deb.sh`). Keyboard input is read from `/dev/input/event*`; layout switching uses the
  COSMIC Wayland protocol (`zcosmic_keyboard_layout_manager_v1`) with X11 XKB fallback.
* Wayland synthetic input now goes through a uinput virtual keyboard (with a udev `uaccess` rule) instead of
  enigo's `zwp_virtual_keyboard_v1` keymap. That keymap reset the compositor's active layout group to 0,
  discarded the first Backspace (`KEY_RESERVED`) and was replaced on the next physical keypress, so
  auto-correction appended the corrected word instead of replacing the mistyped one and never switched the
  system layout to Russian. Both word replacement and layout switching now work in either direction.
* Selection conversion on Wayland pastes via the clipboard and restores the caret/selection; clipboard
  shortcuts temporarily use a Latin layout so Ctrl+C / Ctrl+V work from any layout.
* App icon installed in all hicolor sizes (16-1024 px); the package install refreshes icon, desktop and udev
  caches.

## 0.2.6
* **Freeze of winit-based apps (e.g. PhotoCraft) found and worked around.** Apps built on winit 0.30 freeze for good
  when the keyboard layout is switched from outside (a known winit bug fixed in winit 0.31, rust-windowing/winit#4582);
  any layout switcher triggers it. On Windows, Retypr no longer sends layout-change requests to windows of class
  `Window Class` (winit's default class name) - the text is still corrected. Setting
  `skip_layout_switch_for_winit_apps` (on by default, *Settings > Apps*).
* Safety net: if the window that received a layout-change request stops responding for ~10 s, its app is added to
  `no_layout_switch_apps` automatically and a message explains why.

## 0.2.5
* Be gentler with sensitive applications (one reported a hard freeze when auto-correction fired):
  * a layout-change request is sent only when the layout really has to change, to the window that owns the keyboard
    focus (a second request only if the focus belongs to another thread), and repeated at most once;
  * corrected text is typed in small paced batches instead of one burst.
* New per-app list **Don't switch the layout** (`no_layout_switch_apps`, Settings > Apps): the text is still
  corrected but the layout is left alone - a quick way to find out whether an app dislikes layout-change requests.

## 0.2.4
* Fix sounds that sometimes stopped playing until Retypr was restarted. The audio thread used to give up for good
  if no output device existed at start-up, and it never noticed a changed default device or a stream that had died
  (sleep/resume, a Bluetooth headset powering down, an audio-service restart). The output is now opened lazily,
  re-checked before every sound, reopened when the default device changes or after 30 s of idleness, and retried once
  on failure. Sound problems are written to the log instead of being swallowed.

## 0.2.3
* The selection option is positive again: **Select after converting** (`select_after_convert`), **off by default**.
  It replaces `deselect_after_convert` (the old key is ignored). With it off, converted text is left unselected and
  pressing the hotkey again no longer cycles through the layouts; turn it on to get the cycling back.

## 0.2.2
* macOS: fix the start-up error "single-instance: Read-only file system". Apps started from Finder have the read-only
  root `/` as their working directory, and the crate we used wrote its lock file there. The guard is now an `flock`
  on a file in the per-user temp folder (macOS and Linux); Windows keeps the named mutex.

## 0.2.1
* macOS: fix the build against `tao 0.30` (the activation policy is set on the event loop, not on its builder).

## 0.2.0

### macOS (new)
* Native macOS backend: global keys through an event tap, switching and converting between the **input sources
  installed in the system** (Text Input Sources + UCKeyTranslate), typing through CGEvents, selection conversion
  through the clipboard, focused-app detection for per-app rules.
* Menu bar icon with the same menu as the Windows tray, the settings window, and "Start at login" (a LaunchAgent).
* Default hotkeys for Mac keyboards (no Pause key): `Ctrl+Alt+Z`, `Ctrl+Alt+Shift+Z`, `Ctrl+Alt+A`, `Ctrl+Alt+Shift+A`.
* `build-macos.sh` builds a universal `.app` and `.dmg`.

### Added
* **Portable mode**: settings, dictionaries and sounds live in a `data` folder next to the executable; config paths may
  be relative; the folder can be moved anywhere.
* **Any layouts**: auto-switching works with whatever keyboard layouts are installed in the system, not a fixed
  language pair. Per-language dictionaries (`dict/<code>.txt`).
* **Dictionary manager** in *Settings > Dictionaries*: download or update a word list per installed layout, enable or
  disable each language, or all of them at once.
* **Tray icon states**: blue, gray, and a diagonal blue/gray split when auto-switching is paused for the focused app.
* **Default sounds** (shipped as files in `data/sounds`) and a default volume of 30%.
* Absolute sound paths in the settings; *Browse* opens the folder of the current sound.
* Selection conversion options: remove the selection afterwards, caret position, and a size limit for restoring it.
* Settings window, hotkey editor, per-app rules, themes; `Retypr.exe` (capital R); GitHub link in *About*.
* GitHub Actions for CI and releases; English documentation.

### Changed
* Faster conversion of long selections (memoized layout conversion, fast clipboard polling, no fixed pause,
  background clipboard restore).
* Minimum word length defaults to 2; two-letter words are converted only when a dictionary confirms it.

### Fixed
* Crash when clicking *Auto-switching*, *Sounds* or *Start with Windows* in the tray menu.
* The layout was not always switched after auto-correction (it is now switched first, targets the window that has the
  keyboard focus, and is verified in the background).
* The settings window is brought to the front instead of being ignored, and closes when Retypr exits.

## 0.1.0
* Initial version: automatic layout correction, hotkeys, tray icon, settings file.
