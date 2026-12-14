use zapmouse_core::{HotkeySettings, PressedKey};
use zapmouse_protocol::KeyFlags;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u16,
}

impl HotkeyBinding {
    pub fn parse(spec: &str) -> Option<Self> {
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut vk: Option<u16> = None;

        for raw_token in spec.split('+') {
            let token = raw_token.trim().to_ascii_uppercase();
            match token.as_str() {
                "" => {}
                "CTRL" | "CONTROL" => ctrl = true,
                "ALT" => alt = true,
                "SHIFT" => shift = true,
                "WIN" | "SUPER" | "META" => win = true,
                other => {
                    vk = parse_vk_name(other);
                }
            }
        }

        Some(Self {
            ctrl,
            alt,
            shift,
            win,
            vk: vk?,
        })
    }

    pub fn matches(&self, mods: &ModifierState, vk: u16) -> bool {
        self.vk == vk
            && self.ctrl == mods.ctrl()
            && self.alt == mods.alt()
            && self.shift == mods.shift()
            && self.win == mods.win()
    }
}

fn parse_vk_name(name: &str) -> Option<u16> {
    if name.len() == 1 {
        let b = name.as_bytes()[0];
        if b.is_ascii_digit() || b.is_ascii_uppercase() {
            return Some(b as u16);
        }
    }
    match name {
        "PAUSE" | "BREAK" => Some(0x13),
        "SCROLLLOCK" | "SCROLL" => Some(0x91),
        "ESCAPE" | "ESC" => Some(0x1B),
        "SPACE" => Some(0x20),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "PRINTSCREEN" | "PRTSC" => Some(0x2C),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        _ => None,
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ModifierState {
    pub lctrl: bool,
    pub rctrl: bool,
    pub lalt: bool,
    pub ralt: bool,
    pub lshift: bool,
    pub rshift: bool,
    pub lwin: bool,
    pub rwin: bool,
}

impl ModifierState {
    pub fn ctrl(&self) -> bool {
        self.lctrl || self.rctrl
    }

    pub fn alt(&self) -> bool {
        self.lalt || self.ralt
    }

    pub fn shift(&self) -> bool {
        self.lshift || self.rshift
    }

    pub fn win(&self) -> bool {
        self.lwin || self.rwin
    }

    pub fn update(&mut self, vk: u16, scancode: u16, extended: bool, pressed: bool) {
        match (vk, scancode, extended) {
            (0xA2, _, _) | (0x11, 0x1D, false) => self.lctrl = pressed,
            (0xA3, _, _) | (0x11, 0x1D, true) => self.rctrl = pressed,
            (0xA4, _, _) | (0x12, 0x38, false) => self.lalt = pressed,
            (0xA5, _, _) | (0x12, 0x38, true) => self.ralt = pressed,
            (0xA0, _, _) | (0x10, 0x2A, false) => self.lshift = pressed,
            (0xA1, _, _) | (0x10, 0x36, false) => self.rshift = pressed,
            (0x5B, _, _) => self.lwin = pressed,
            (0x5C, _, _) => self.rwin = pressed,
            _ => {}
        }
    }

    pub fn held_modifier_keys(&self) -> Vec<PressedKey> {
        let mut out = Vec::new();
        if self.lctrl {
            out.push(PressedKey {
                scancode: 0x1D,
                vk_code: 0xA2,
                flags: KeyFlags::NONE,
            });
        }
        if self.rctrl {
            out.push(PressedKey {
                scancode: 0x1D,
                vk_code: 0xA3,
                flags: KeyFlags::EXTENDED_E0,
            });
        }
        if self.lalt {
            out.push(PressedKey {
                scancode: 0x38,
                vk_code: 0xA4,
                flags: KeyFlags::NONE,
            });
        }
        if self.ralt {
            out.push(PressedKey {
                scancode: 0x38,
                vk_code: 0xA5,
                flags: KeyFlags::EXTENDED_E0,
            });
        }
        if self.lshift {
            out.push(PressedKey {
                scancode: 0x2A,
                vk_code: 0xA0,
                flags: KeyFlags::NONE,
            });
        }
        if self.rshift {
            out.push(PressedKey {
                scancode: 0x36,
                vk_code: 0xA1,
                flags: KeyFlags::NONE,
            });
        }
        if self.lwin {
            out.push(PressedKey {
                scancode: 0x5B,
                vk_code: 0x5B,
                flags: KeyFlags::EXTENDED_E0,
            });
        }
        if self.rwin {
            out.push(PressedKey {
                scancode: 0x5C,
                vk_code: 0x5C,
                flags: KeyFlags::EXTENDED_E0,
            });
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalHotkeyAction {
    EmergencyFailsafe,
    SwitchLocal,
    SwitchPeer(usize),
    ToggleLock,
}

pub struct LocalHotkeyTracker {
    pub emergency: Option<HotkeyBinding>,
    pub switch_local: Option<HotkeyBinding>,
    pub switch_peer_1: Option<HotkeyBinding>,
    pub toggle_lock: Option<HotkeyBinding>,
    pub gaming_lock: Option<HotkeyBinding>,
    pub mods: ModifierState,
    suppressed_until_up: [bool; 512],
}

impl LocalHotkeyTracker {
    pub fn from_settings(settings: &HotkeySettings) -> Self {
        Self {
            emergency: HotkeyBinding::parse(&settings.emergency_release)
                .or_else(|| HotkeyBinding::parse("Ctrl+Alt+Pause")),
            switch_local: HotkeyBinding::parse(&settings.switch_local)
                .or_else(|| HotkeyBinding::parse("Ctrl+Alt+1")),
            switch_peer_1: HotkeyBinding::parse(&settings.switch_peer_1)
                .or_else(|| HotkeyBinding::parse("Ctrl+Alt+2")),
            toggle_lock: HotkeyBinding::parse(&settings.toggle_lock)
                .or_else(|| HotkeyBinding::parse("Ctrl+Alt+L")),
            gaming_lock: HotkeyBinding::parse(&settings.gaming_lock)
                .or_else(|| HotkeyBinding::parse("ScrollLock")),
            mods: ModifierState::default(),
            suppressed_until_up: [false; 512],
        }
    }

    fn slot(scancode: u16, extended: bool) -> usize {
        ((scancode as usize) & 0xFF) | (if extended { 0x100 } else { 0 })
    }

    pub fn mark_suppressed(&mut self, scancode: u16, extended: bool) {
        self.suppressed_until_up[Self::slot(scancode, extended)] = true;
    }

    pub fn consume_suppressed_up(&mut self, scancode: u16, extended: bool) -> bool {
        let idx = Self::slot(scancode, extended);
        if self.suppressed_until_up[idx] {
            self.suppressed_until_up[idx] = false;
            true
        } else {
            false
        }
    }

    pub fn check_keydown(&self, vk: u16) -> Option<LocalHotkeyAction> {
        if self.emergency.is_some_and(|b| b.matches(&self.mods, vk)) {
            return Some(LocalHotkeyAction::EmergencyFailsafe);
        }
        if self.switch_local.is_some_and(|b| b.matches(&self.mods, vk)) {
            return Some(LocalHotkeyAction::SwitchLocal);
        }
        if self.switch_peer_1.is_some_and(|b| b.matches(&self.mods, vk)) {
            return Some(LocalHotkeyAction::SwitchPeer(0));
        }
        if self.toggle_lock.is_some_and(|b| b.matches(&self.mods, vk))
            || self.gaming_lock.is_some_and(|b| b.matches(&self.mods, vk))
        {
            return Some(LocalHotkeyAction::ToggleLock);
        }
        None
    }

    pub fn reset_modifiers(&mut self) {
        self.mods = ModifierState::default();
        self.suppressed_until_up.fill(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_hotkeys_and_match() {
        let mut tracker = LocalHotkeyTracker::from_settings(&HotkeySettings::default());
        tracker.mods.update(0xA2, 0x1D, false, true); // LCtrl down
        tracker.mods.update(0xA4, 0x38, false, true); // LAlt down

        assert_eq!(
            tracker.check_keydown(0x13),
            Some(LocalHotkeyAction::EmergencyFailsafe)
        );
        assert_eq!(
            tracker.check_keydown(b'1' as u16),
            Some(LocalHotkeyAction::SwitchLocal)
        );
        assert_eq!(
            tracker.check_keydown(b'2' as u16),
            Some(LocalHotkeyAction::SwitchPeer(0))
        );
        assert_eq!(
            tracker.check_keydown(b'L' as u16),
            Some(LocalHotkeyAction::ToggleLock)
        );
    }
}
