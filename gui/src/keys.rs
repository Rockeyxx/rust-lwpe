//! Keyboard navigation of the app: which keys do what, saved as `keys` in settings.json.

use eframe::egui::{Event, Key, Modifiers};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    NextArea,
    PrevArea,
    Up,
    Down,
    Left,
    Right,
    Enter,
    Back,
    StartDaemon,
    StopDaemon,
}

impl Action {
    pub const ALL: [Action; 10] = [Self::NextArea, Self::PrevArea, Self::Up, Self::Down, Self::Left, Self::Right, Self::Enter, Self::Back, Self::StartDaemon, Self::StopDaemon];

    fn json_name(self) -> &'static str {
        match self {
            Self::NextArea => "next_area",
            Self::PrevArea => "previous_area",
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
            Self::Enter => "enter",
            Self::Back => "back",
            Self::StartDaemon => "start_daemon",
            Self::StopDaemon => "stop_daemon",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NextArea => "Next area",
            Self::PrevArea => "Previous area",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Enter => "Choose / go inside",
            Self::Back => "Back / Settings",
            Self::StartDaemon => "Start wallpaper",
            Self::StopDaemon => "Stop wallpaper",
        }
    }

    fn defaults(self) -> &'static [&'static str] {
        match self {
            Self::NextArea => &["Tab"],
            Self::PrevArea => &["Shift+Tab"],
            Self::Up => &["Up", "W"],
            Self::Down => &["Down", "S"],
            Self::Left => &["Left", "A"],
            Self::Right => &["Right", "D"],
            Self::Enter => &["Enter"],
            Self::Back => &["Escape"],
            Self::StartDaemon | Self::StopDaemon => &[],
        }
    }

    /// The egui key a movement action stands for, so egui's own focus movement and widgets handle it.
    fn egui_key(self) -> Option<Key> {
        match self {
            Self::Up => Some(Key::ArrowUp),
            Self::Down => Some(Key::ArrowDown),
            Self::Left => Some(Key::ArrowLeft),
            Self::Right => Some(Key::ArrowRight),
            Self::Enter => Some(Key::Enter),
            _ => None,
        }
    }
}

/// A key with the modifiers that must be held, written like `Ctrl+Shift+S`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub key: Key,
}

impl Shortcut {
    pub fn new(key: Key, m: Modifiers) -> Self {
        Self { ctrl: m.ctrl, shift: m.shift, alt: m.alt, key }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let mut parts: Vec<&str> = s.split('+').collect();
        let key = Key::from_name(parts.pop()?)?;
        let mut out = Self { ctrl: false, shift: false, alt: false, key };
        for m in parts {
            match m {
                "Ctrl" => out.ctrl = true,
                "Shift" => out.shift = true,
                "Alt" => out.alt = true,
                _ => return None,
            }
        }
        Some(out)
    }

    pub fn text(&self) -> String {
        let mods = [(self.ctrl, "Ctrl+"), (self.shift, "Shift+"), (self.alt, "Alt+")];
        mods.iter().filter(|m| m.0).map(|m| m.1).collect::<String>() + self.key.name()
    }

    fn matches(&self, key: Key, m: Modifiers) -> bool {
        *self == Self::new(key, m)
    }

    /// Whether the key would type into or edit a text field, so it must reach the field instead of acting.
    fn types(&self) -> bool {
        let name = self.key.name();
        let function_key = name.len() > 1 && name.starts_with('F') && name[1..].bytes().all(|b| b.is_ascii_digit());
        !self.ctrl && !self.alt && !matches!(self.key, Key::Tab | Key::Escape) && !function_key
    }
}

/// Modifier names a global hotkey can use, by the one settings.json keeps.
const GLOBAL_MODIFIERS: [(&str, &[&str]); 4] = [("Ctrl", &["ctrl", "control"]), ("Shift", &["shift"]), ("Alt", &["alt"]), ("Super", &["super", "logo", "meta", "win"])];

/// A global hotkey's keys as settings.json keeps them, such as `Ctrl+Super+P`. None without a key or
/// without a modifier, which Wallpaper Engine asks for too. The daemon makes the same check.
pub fn global_trigger(text: &str) -> Option<String> {
    let (modifiers, key) = text.rsplit_once('+')?;
    let name = key.trim_matches(' ');
    let key = Key::ALL.iter().copied().find(|k| k.name().eq_ignore_ascii_case(name)).or_else(|| Key::from_name(name))?;
    if matches!(key, Key::Copy | Key::Cut | Key::Paste) {
        return None;
    }
    let mut held = [false; GLOBAL_MODIFIERS.len()];
    for name in modifiers.split('+') {
        let name = name.trim_matches(' ');
        held[GLOBAL_MODIFIERS.iter().position(|(_, names)| names.iter().any(|n| n.eq_ignore_ascii_case(name)))?] = true;
    }
    let held = GLOBAL_MODIFIERS.iter().zip(held).filter(|m| m.1).map(|((name, _), _)| *name);
    Some(held.chain([key.name()]).collect::<Vec<_>>().join("+"))
}

/// The key as global hotkeys name it, without what Shift makes of it: Shift+1 is `1`, not `!`.
pub fn unshifted(key: Key, physical: Option<Key>, m: Modifiers) -> Key {
    let letter = matches!(key.name().as_bytes(), [c] if c.is_ascii_alphabetic());
    if m.shift && !letter { physical.unwrap_or(key) } else { key }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Keymap(Vec<(Action, Vec<Shortcut>)>);

impl Default for Keymap {
    fn default() -> Self {
        Self(Action::ALL.iter().map(|&a| (a, a.defaults().iter().filter_map(|s| Shortcut::parse(s)).collect())).collect())
    }
}

impl Keymap {
    pub fn from_json(v: Option<&Value>) -> Self {
        let mut k = Self::default();
        for (a, list) in &mut k.0 {
            if let Some(arr) = v.and_then(|v| v.get(a.json_name())).and_then(Value::as_array) {
                *list = arr.iter().filter_map(Value::as_str).filter_map(Shortcut::parse).collect();
            }
        }
        k
    }

    pub fn to_json(&self) -> Value {
        Value::Object(self.0.iter().map(|(a, l)| (a.json_name().to_string(), json!(l.iter().map(Shortcut::text).collect::<Vec<_>>()))).collect::<Map<_, _>>())
    }

    pub fn keys(&self, a: Action) -> &[Shortcut] {
        self.0.iter().find(|e| e.0 == a).map_or(&[], |e| &e.1)
    }

    pub fn action(&self, key: Key, m: Modifiers) -> Option<(Action, Shortcut)> {
        self.0.iter().find_map(|(a, l)| l.iter().find(|s| s.matches(key, m)).map(|s| (*a, *s)))
    }

    /// Gives `s` to `a`, taking it from any action that had it.
    pub fn bind(&mut self, a: Action, s: Shortcut) {
        for (_, l) in &mut self.0 {
            l.retain(|x| *x != s);
        }
        if let Some(e) = self.0.iter_mut().find(|e| e.0 == a) {
            e.1.push(s);
        }
    }

    pub fn unbind(&mut self, a: Action, s: Shortcut) {
        if let Some(e) = self.0.iter_mut().find(|e| e.0 == a) {
            e.1.retain(|x| *x != s);
        }
    }
}

/// What the app knows about focus when keys arrive (from the previous frame).
#[derive(Clone, Copy, Debug, Default)]
pub struct Focus {
    /// A text field or number field is being edited.
    pub typing: bool,
    /// The focused widget is a slider.
    pub on_slider: bool,
    /// The user pressed Enter on the focused slider, so Left and Right change it.
    pub inside: bool,
}

/// Rewrites this frame's input: movement keys become egui's arrow keys and Enter, app actions are taken out
/// and returned. Returns the actions and whether the focused slider is now entered.
pub fn translate(events: &mut Vec<Event>, keys: &Keymap, f: Focus) -> (Vec<Action>, bool) {
    let (mut acts, mut inside) = (vec![], f.inside);
    for e in std::mem::take(events) {
        let Event::Key { key, pressed, repeat, modifiers, .. } = e else {
            // without a text field nothing takes text, and one focused by this frame's keys must not get the letter
            if f.typing || !matches!(e, Event::Text(_)) {
                events.push(e);
            }
            continue;
        };
        let Some((a, _)) = keys.action(key, modifiers).filter(|(_, s)| !(f.typing && s.types())) else {
            events.push(e);
            continue;
        };
        let Some(k) = a.egui_key() else {
            if pressed {
                acts.push(a);
            }
            continue;
        };
        if f.on_slider && a == Action::Enter {
            if pressed && !repeat {
                inside = !inside;
            }
            continue;
        }
        if f.on_slider && !inside && matches!(a, Action::Left | Action::Right) {
            continue;
        }
        events.push(Event::Key { key: k, physical_key: None, pressed, repeat, modifiers: Modifiers::NONE });
    }
    (acts, inside)
}

/// What Back (Esc) does, from the innermost thing outward.
#[derive(Debug, PartialEq, Eq)]
pub enum BackStep {
    LeaveControl,
    StopTyping,
    ClosePopup,
    ClosePanel,
    CloseSettings,
    OpenSettings,
}

pub fn back_step(inside: bool, typing: bool, popup: bool, panel: bool, settings: bool) -> BackStep {
    match () {
        _ if inside => BackStep::LeaveControl,
        _ if typing => BackStep::StopTyping,
        _ if popup => BackStep::ClosePopup,
        _ if panel => BackStep::ClosePanel,
        _ if settings => BackStep::CloseSettings,
        _ => BackStep::OpenSettings,
    }
}

/// The area Tab (or Shift+Tab with `back`) moves to, skipping areas not on screen.
pub fn next_area(present: &[bool], current: Option<usize>, back: bool) -> Option<usize> {
    let n = present.len();
    let cur = current.unwrap_or(if back { 0 } else { n.saturating_sub(1) });
    (1..=n).map(|k| if back { (cur + n - k) % n } else { (cur + k) % n }).find(|&i| present[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: Key, m: Modifiers) -> Event {
        Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: m }
    }

    #[test]
    fn defaults_bind_tab_arrows_wasd_enter_and_escape_but_not_the_daemon() {
        let k = Keymap::default();
        assert_eq!(k.action(Key::Tab, Modifiers::NONE).map(|a| a.0), Some(Action::NextArea));
        assert_eq!(k.action(Key::Tab, Modifiers::SHIFT).map(|a| a.0), Some(Action::PrevArea));
        assert_eq!(k.action(Key::W, Modifiers::NONE).map(|a| a.0), Some(Action::Up));
        assert_eq!(k.action(Key::ArrowUp, Modifiers::NONE).map(|a| a.0), Some(Action::Up));
        assert_eq!(k.action(Key::D, Modifiers::NONE).map(|a| a.0), Some(Action::Right));
        assert_eq!(k.action(Key::Escape, Modifiers::NONE).map(|a| a.0), Some(Action::Back));
        assert_eq!(k.action(Key::W, Modifiers::CTRL), None);
        assert!(k.keys(Action::StartDaemon).is_empty() && k.keys(Action::StopDaemon).is_empty());
    }

    #[test]
    fn shortcuts_read_and_write_as_text_with_modifiers() {
        let s = Shortcut::parse("Ctrl+Shift+F5").unwrap();
        assert_eq!(s, Shortcut { ctrl: true, shift: true, alt: false, key: Key::F5 });
        assert_eq!(s.text(), "Ctrl+Shift+F5");
        assert_eq!(Shortcut::parse("Alt+Up").unwrap().text(), "Alt+Up");
        assert_eq!(Shortcut::parse("Hyper+X"), None);
        assert_eq!(Shortcut::parse("Ctrl+"), None);
    }

    #[test]
    fn global_hotkeys_need_a_modifier_and_are_written_one_way() {
        for (text, want) in [("Ctrl+Alt+P", "Ctrl+Alt+P"), ("alt + ctrl + p", "Ctrl+Alt+P"), ("LOGO+enter", "Super+Enter"), ("win+shift+f5", "Shift+Super+F5"), ("Ctrl+-", "Ctrl+Minus"), ("Ctrl+pageup", "Ctrl+PageUp")] {
            assert_eq!(global_trigger(text).as_deref(), Some(want), "{text}");
            assert_eq!(global_trigger(want).as_deref(), Some(want));
        }
        for bad in ["", "P", "F1", "Ctrl", "Ctrl+", "Ctrl++", "+P", "Ctrl++P", "Hyper+P", "Ctrl+Copy", "Ctrl+P\n", "Ctrl+PP"] {
            assert_eq!(global_trigger(bad), None, "{bad:?}");
        }
        for key in Key::ALL.iter().filter(|k| !matches!(k, Key::Copy | Key::Cut | Key::Paste)) {
            let text = Shortcut::new(*key, Modifiers::CTRL).text();
            assert_eq!(global_trigger(&text), Some(text));
        }
    }

    #[test]
    fn shift_does_not_rename_a_hotkeys_key() {
        assert_eq!(unshifted(Key::Exclamationmark, Some(Key::Num1), Modifiers::SHIFT), Key::Num1);
        assert_eq!(unshifted(Key::Exclamationmark, None, Modifiers::SHIFT), Key::Exclamationmark);
        // On an AZERTY keyboard the key that types A is where Q is.
        assert_eq!(unshifted(Key::A, Some(Key::Q), Modifiers::SHIFT), Key::A);
        assert_eq!(unshifted(Key::Minus, Some(Key::Slash), Modifiers::CTRL), Key::Minus);
    }

    #[test]
    fn a_reused_key_moves_to_the_new_action() {
        let mut k = Keymap::default();
        let w = Shortcut::parse("W").unwrap();
        k.bind(Action::StartDaemon, w);
        assert_eq!(k.action(Key::W, Modifiers::NONE).map(|a| a.0), Some(Action::StartDaemon));
        assert_eq!(k.keys(Action::Up), &[Shortcut::parse("Up").unwrap()]);
        k.bind(Action::StartDaemon, w);
        assert_eq!(k.keys(Action::StartDaemon).len(), 1);
        k.unbind(Action::StartDaemon, w);
        assert_eq!(k.action(Key::W, Modifiers::NONE), None);
    }

    #[test]
    fn keymap_round_trips_and_missing_or_bad_entries_fall_back_to_defaults() {
        let mut k = Keymap::default();
        k.bind(Action::StopDaemon, Shortcut::parse("Ctrl+Q").unwrap());
        assert_eq!(Keymap::from_json(Some(&k.to_json())), k);
        let partial = json!({"up": ["K"], "down": "S", "back": ["Nope"]});
        let p = Keymap::from_json(Some(&partial));
        assert_eq!(p.keys(Action::Up), &[Shortcut::parse("K").unwrap()]);
        assert_eq!(p.keys(Action::Down), Keymap::default().keys(Action::Down));
        assert!(p.keys(Action::Back).is_empty());
        assert_eq!(Keymap::from_json(None), Keymap::default());
    }

    #[test]
    fn movement_keys_become_egui_arrows_and_app_actions_leave_the_input() {
        let k = Keymap::default();
        let mut ev = vec![key(Key::W, Modifiers::NONE), Event::Text("w".into()), key(Key::Tab, Modifiers::NONE), key(Key::D, Modifiers::NONE)];
        let (acts, inside) = translate(&mut ev, &k, Focus::default());
        assert_eq!(acts, vec![Action::NextArea]);
        assert!(!inside);
        assert_eq!(ev, vec![key(Key::ArrowUp, Modifiers::NONE), key(Key::ArrowRight, Modifiers::NONE)]);
    }

    #[test]
    fn letters_type_into_text_fields_but_tab_escape_and_combos_still_act() {
        let mut k = Keymap::default();
        k.bind(Action::StartDaemon, Shortcut::parse("Ctrl+S").unwrap());
        let mut ev = vec![key(Key::W, Modifiers::NONE), Event::Text("w".into()), key(Key::Escape, Modifiers::NONE), key(Key::S, Modifiers::CTRL)];
        let (acts, _) = translate(&mut ev, &k, Focus { typing: true, ..Default::default() });
        assert_eq!(acts, vec![Action::Back, Action::StartDaemon]);
        assert_eq!(ev, vec![key(Key::W, Modifiers::NONE), Event::Text("w".into())]);
    }

    #[test]
    fn enter_goes_inside_a_slider_and_only_then_left_right_change_it() {
        let k = Keymap::default();
        let on = Focus { on_slider: true, ..Default::default() };
        let mut ev = vec![key(Key::A, Modifiers::NONE)];
        assert_eq!(translate(&mut ev, &k, on), (vec![], false));
        assert!(ev.is_empty(), "Left on a slider not entered is dropped");
        let mut ev = vec![key(Key::Enter, Modifiers::NONE)];
        assert_eq!(translate(&mut ev, &k, on), (vec![], true));
        assert!(ev.is_empty(), "Enter on a slider does not click it");
        let mut ev = vec![key(Key::A, Modifiers::NONE)];
        assert_eq!(translate(&mut ev, &k, Focus { inside: true, ..on }), (vec![], true));
        assert_eq!(ev, vec![key(Key::ArrowLeft, Modifiers::NONE)]);
        let mut ev = vec![key(Key::Enter, Modifiers::NONE)];
        assert_eq!(translate(&mut ev, &k, Focus { inside: true, ..on }), (vec![], false));
    }

    #[test]
    fn back_leaves_controls_then_closes_the_panel_then_toggles_settings() {
        use BackStep::*;
        assert_eq!(back_step(true, false, true, true, true), LeaveControl);
        assert_eq!(back_step(false, true, false, true, true), StopTyping);
        assert_eq!(back_step(false, false, true, true, true), ClosePopup);
        assert_eq!(back_step(false, false, false, true, true), ClosePanel);
        assert_eq!(back_step(false, false, false, false, true), CloseSettings);
        assert_eq!(back_step(false, false, false, false, false), OpenSettings);
    }

    #[test]
    fn tab_cycles_through_areas_on_screen_in_both_directions() {
        let p = [true, true, false, true];
        assert_eq!(next_area(&p, None, false), Some(0));
        assert_eq!(next_area(&p, None, true), Some(3));
        assert_eq!(next_area(&p, Some(1), false), Some(3));
        assert_eq!(next_area(&p, Some(3), false), Some(0));
        assert_eq!(next_area(&p, Some(0), true), Some(3));
        assert_eq!(next_area(&p, Some(3), true), Some(1));
        assert_eq!(next_area(&[false, false], Some(0), false), None);
    }
}
