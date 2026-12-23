//! Hotkey parsing and evaluation engine for evdev input events.

use manguesechee_core::config::HotkeyConfig;
use manguesechee_core::events::KeyCode;
use manguesechee_core::protocol::Edge;

/// Action triggered by a recognized hotkey combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    /// Toggle cursor locking on/off on the current screen.
    ToggleCursorLock,
    /// Instantly switch active screen focus between controller and peer.
    SwitchScreen,
    /// Directional jump across spatial grid topology (e.g. Ctrl+Alt+Arrow).
    DirectionalJump(Edge),
    /// Emergency abort: force-ungrab hardware and drop remote holds.
    EmergencyEscape,
}

/// Parsed keyboard shortcut combination (modifiers + trigger key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyCombo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: KeyCode,
}

impl HotkeyCombo {
    /// Parse a string shortcut like "Ctrl+Alt+Right", "ScrollLock", "Pause", or "Ctrl+Alt+Escape".
    /// Returns `None` if disabled, empty, or unparseable.
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("disabled")
        {
            return None;
        }

        let parts: Vec<&str> = trimmed.split('+').map(|p| p.trim()).collect();
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut meta = false;
        let mut trigger_key: Option<KeyCode> = None;

        for part in parts {
            match part.to_lowercase().as_str() {
                "ctrl" | "control" | "lctrl" | "rctrl" => ctrl = true,
                "alt" | "lalt" | "ralt" | "altgr" => alt = true,
                "shift" | "lshift" | "rshift" => shift = true,
                "super" | "meta" | "win" | "cmd" => meta = true,
                other => {
                    if let Some(kc) = KeyCode::from_name(other) {
                        trigger_key = Some(kc);
                    }
                }
            }
        }

        trigger_key.map(|key| Self {
            ctrl,
            alt,
            shift,
            meta,
            key,
        })
    }

    /// Check if this combination matches the given key event and active modifiers.
    pub fn matches(&self, key: KeyCode, ctrl: bool, alt: bool, shift: bool, meta: bool) -> bool {
        self.key == key
            && self.ctrl == ctrl
            && self.alt == alt
            && self.shift == shift
            && self.meta == meta
    }
}

/// Real-time hotkey matcher tracking modifier states and firing actions.
#[derive(Debug, Clone)]
pub struct HotkeyMatcher {
    pub enabled: bool,
    pub toggle_lock: Option<HotkeyCombo>,
    pub switch_screen: Option<HotkeyCombo>,
    pub emergency_escape: Option<HotkeyCombo>,

    /// Physical modifiers currently held, per device: releasing Ctrl on one
    /// keyboard must not forget the Ctrl still held on another.
    held: std::collections::BTreeSet<(u64, u16)>,
}

impl HotkeyMatcher {
    /// Create a matcher configured with user settings.
    pub fn from_config(config: &HotkeyConfig) -> Self {
        Self {
            enabled: config.enabled,
            toggle_lock: HotkeyCombo::parse(&config.toggle_cursor_lock),
            switch_screen: HotkeyCombo::parse(&config.switch_screen),
            emergency_escape: HotkeyCombo::parse(&config.emergency_escape),
            held: Default::default(),
        }
    }

    fn any(&self, keys: [KeyCode; 2]) -> bool {
        self.held
            .iter()
            .any(|(_, code)| keys.iter().any(|k| k.0 == *code))
    }

    #[inline]
    pub fn ctrl_held(&self) -> bool {
        self.any([KeyCode::KEY_LEFTCTRL, KeyCode::KEY_RIGHTCTRL])
    }

    #[inline]
    pub fn alt_held(&self) -> bool {
        self.any([KeyCode::KEY_LEFTALT, KeyCode::KEY_RIGHTALT])
    }

    #[inline]
    pub fn shift_held(&self) -> bool {
        self.any([KeyCode::KEY_LEFTSHIFT, KeyCode::KEY_RIGHTSHIFT])
    }

    #[inline]
    pub fn meta_held(&self) -> bool {
        self.any([KeyCode::KEY_LEFTMETA, KeyCode::KEY_RIGHTMETA])
    }

    /// Modifiers to replay on a newly controlled peer.
    pub fn held_modifiers(&self) -> Vec<KeyCode> {
        let mut codes: Vec<u16> = self.held.iter().map(|(_, code)| *code).collect();
        codes.sort_unstable();
        codes.dedup();
        codes.into_iter().map(KeyCode).collect()
    }

    /// Forget the keys of a device that disappeared.
    pub fn remove_device(&mut self, device: u64) {
        self.held.retain(|(d, _)| *d != device);
    }

    /// Record a key that was already down when its device was opened.
    pub fn track(&mut self, device: u64, key: KeyCode, pressed: bool) {
        let modifier = matches!(
            key,
            KeyCode::KEY_LEFTCTRL
                | KeyCode::KEY_RIGHTCTRL
                | KeyCode::KEY_LEFTALT
                | KeyCode::KEY_RIGHTALT
                | KeyCode::KEY_LEFTSHIFT
                | KeyCode::KEY_RIGHTSHIFT
                | KeyCode::KEY_LEFTMETA
                | KeyCode::KEY_RIGHTMETA
        );
        if modifier && pressed {
            self.held.insert((device, key.0));
        } else if modifier {
            self.held.remove(&(device, key.0));
        }
    }

    pub fn process_key(&mut self, key: KeyCode, pressed: bool) -> Option<HotkeyAction> {
        self.process(0, key, pressed)
    }

    /// Feed a key event into the matcher.
    /// Updates internal modifier key tracking.
    /// Returns `Some(HotkeyAction)` if this event triggered a configured hotkey.
    pub fn process(&mut self, device: u64, key: KeyCode, pressed: bool) -> Option<HotkeyAction> {
        // 1. Maintain modifier states
        self.track(device, key, pressed);

        // Shortcuts only trigger on key-down
        if !pressed {
            return None;
        }

        let ctrl = self.ctrl_held();
        let alt = self.alt_held();
        let shift = self.shift_held();
        let meta = self.meta_held();

        // Built-in hardwired emergency escape: Ctrl + Alt + Escape is ALWAYS active for safety
        if ctrl && alt && key == KeyCode::KEY_ESC {
            return Some(HotkeyAction::EmergencyEscape);
        }

        if !self.enabled {
            return None;
        }

        // 2. Emergency escape (highest priority)
        if let Some(ref combo) = self.emergency_escape {
            if combo.matches(key, ctrl, alt, shift, meta) {
                return Some(HotkeyAction::EmergencyEscape);
            }
        }

        // 3. Switch screen (teleport jump)
        if let Some(ref combo) = self.switch_screen {
            if combo.matches(key, ctrl, alt, shift, meta) {
                return Some(HotkeyAction::SwitchScreen);
            }
        }

        // 4. Toggle cursor lock
        if let Some(ref combo) = self.toggle_lock {
            if combo.matches(key, ctrl, alt, shift, meta) {
                return Some(HotkeyAction::ToggleCursorLock);
            }
        }

        // 5. Directional spatial grid navigation: Ctrl + Alt + Arrow keys, after
        // the configured shortcuts so that one of them may use an arrow
        if ctrl && alt {
            match key {
                KeyCode::KEY_UP => return Some(HotkeyAction::DirectionalJump(Edge::Top)),
                KeyCode::KEY_DOWN => return Some(HotkeyAction::DirectionalJump(Edge::Bottom)),
                KeyCode::KEY_LEFT => return Some(HotkeyAction::DirectionalJump(Edge::Left)),
                KeyCode::KEY_RIGHT => return Some(HotkeyAction::DirectionalJump(Edge::Right)),
                _ => {}
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hotkey_combo() {
        let scroll = HotkeyCombo::parse("ScrollLock").unwrap();
        assert_eq!(scroll.key, KeyCode::KEY_SCROLLLOCK);
        assert!(!scroll.ctrl && !scroll.alt && !scroll.shift && !scroll.meta);

        let pause = HotkeyCombo::parse("Pause / Break").unwrap();
        assert_eq!(pause.key, KeyCode::KEY_PAUSE);

        let ctrl_alt_right = HotkeyCombo::parse("Ctrl + Alt + Right").unwrap();
        assert_eq!(ctrl_alt_right.key, KeyCode::KEY_RIGHT);
        assert!(ctrl_alt_right.ctrl);
        assert!(ctrl_alt_right.alt);
        assert!(!ctrl_alt_right.shift);

        let disabled = HotkeyCombo::parse("Disabled");
        assert!(disabled.is_none());

        let none = HotkeyCombo::parse("None");
        assert!(none.is_none());
    }

    #[test]
    fn emergency_escape_works_with_configurable_hotkeys_disabled() {
        let cfg = HotkeyConfig {
            enabled: false,
            ..HotkeyConfig::default()
        };
        let mut matcher = HotkeyMatcher::from_config(&cfg);
        matcher.process_key(KeyCode::KEY_LEFTCTRL, true);
        matcher.process_key(KeyCode::KEY_LEFTALT, true);
        assert_eq!(matcher.process_key(KeyCode::KEY_RIGHT, true), None);
        assert_eq!(
            matcher.process_key(KeyCode::KEY_ESC, true),
            Some(HotkeyAction::EmergencyEscape)
        );
    }

    #[test]
    fn test_hotkey_matcher_triggers() {
        let cfg = HotkeyConfig {
            enabled: true,
            toggle_cursor_lock: "ScrollLock".into(),
            switch_screen: "Ctrl+Alt+Tab".into(),
            emergency_escape: "Ctrl+Alt+Escape".into(),
        };

        let mut matcher = HotkeyMatcher::from_config(&cfg);

        // Standalone ScrollLock triggers cursor lock toggle
        assert_eq!(
            matcher.process_key(KeyCode::KEY_SCROLLLOCK, true),
            Some(HotkeyAction::ToggleCursorLock)
        );
        assert_eq!(matcher.process_key(KeyCode::KEY_SCROLLLOCK, false), None);

        // Hold LeftCtrl, then LeftAlt, then Right Arrow -> DirectionalJump
        assert_eq!(matcher.process_key(KeyCode::KEY_LEFTCTRL, true), None);
        assert!(matcher.ctrl_held());
        assert_eq!(matcher.process_key(KeyCode::KEY_LEFTALT, true), None);
        assert!(matcher.alt_held());

        assert_eq!(
            matcher.process_key(KeyCode::KEY_RIGHT, true),
            Some(HotkeyAction::DirectionalJump(Edge::Right))
        );

        // Switch screen via Tab while Ctrl+Alt are held
        assert_eq!(
            matcher.process_key(KeyCode::KEY_TAB, true),
            Some(HotkeyAction::SwitchScreen)
        );

        // Emergency escape via Escape while Ctrl and Alt are still held
        assert_eq!(
            matcher.process_key(KeyCode::KEY_ESC, true),
            Some(HotkeyAction::EmergencyEscape)
        );

        // Release Ctrl and Alt
        matcher.process_key(KeyCode::KEY_LEFTCTRL, false);
        matcher.process_key(KeyCode::KEY_LEFTALT, false);
        assert!(!matcher.ctrl_held());
        assert!(!matcher.alt_held());

        // Pressing Right Arrow alone should not trigger switch
        assert_eq!(matcher.process_key(KeyCode::KEY_RIGHT, true), None);
    }

    #[test]
    fn a_configured_arrow_shortcut_wins_over_the_grid_jump() {
        let cfg = HotkeyConfig {
            switch_screen: "Ctrl+Alt+Right".into(),
            ..HotkeyConfig::default()
        };
        let mut matcher = HotkeyMatcher::from_config(&cfg);
        matcher.process_key(KeyCode::KEY_LEFTCTRL, true);
        matcher.process_key(KeyCode::KEY_LEFTALT, true);
        assert_eq!(
            matcher.process_key(KeyCode::KEY_RIGHT, true),
            Some(HotkeyAction::SwitchScreen)
        );
    }

    #[test]
    fn modifiers_are_tracked_per_keyboard() {
        let mut matcher = HotkeyMatcher::from_config(&HotkeyConfig::default());
        matcher.process(1, KeyCode::KEY_LEFTCTRL, true);
        matcher.process(2, KeyCode::KEY_LEFTCTRL, true);
        matcher.process(2, KeyCode::KEY_LEFTCTRL, false);
        matcher.process(2, KeyCode::KEY_LEFTALT, true);
        assert_eq!(
            matcher.process(2, KeyCode::KEY_ESC, true),
            Some(HotkeyAction::EmergencyEscape)
        );
        matcher.remove_device(1);
        assert!(!matcher.ctrl_held());
    }
}
