use std::collections::HashMap;
use zapmouse_protocol::{KeyFlags, MouseButton};

/// Key identity independent of transient modifier flags (such as `ALT_DOWN`), so key releases
/// always match their corresponding key presses even if Alt is released mid-chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyId {
    pub scancode: u16,
    pub extended_e0: bool,
    pub pause_e1: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PressedKey {
    pub scancode: u16,
    pub vk_code: u16,
    pub flags: KeyFlags,
}

impl PressedKey {
    pub fn id(self) -> KeyId {
        KeyId {
            scancode: self.scancode,
            extended_e0: self.flags.is_extended_e0(),
            pause_e1: self.flags.is_pause_e1(),
        }
    }

    /// True if this scancode corresponds to Shift, Ctrl, Alt, or Win modifier keys.
    pub fn is_modifier(self) -> bool {
        matches!(
            (self.scancode, self.flags.is_extended_e0()),
            (0x2A, false) // LShift
                | (0x36, false) // RShift
                | (0x1D, false) // LCtrl
                | (0x1D, true) // RCtrl
                | (0x38, false) // LAlt
                | (0x38, true) // RAlt / AltGr
                | (0x5B, true) // LWin
                | (0x5C, true) // RWin
        )
    }
}

/// Tracks every currently held hardware key and mouse button to guarantee zero stuck inputs
/// across Leave, Disconnect, Heartbeat Timeout, Standby, or Emergency Failsafe.
#[derive(Debug, Default, Clone)]
pub struct PressedInputTracker {
    keys: HashMap<KeyId, PressedKey>,
    mouse_buttons_mask: u8,
}

impl PressedInputTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_key(&mut self, scancode: u16, vk_code: u16, flags: KeyFlags, pressed: bool) {
        let entry = PressedKey {
            scancode,
            vk_code,
            flags,
        };
        let id = entry.id();
        if pressed {
            self.keys.insert(id, entry);
        } else {
            self.keys.remove(&id);
        }
    }

    pub fn record_mouse_button(&mut self, button: MouseButton, pressed: bool) {
        if pressed {
            self.mouse_buttons_mask |= button.bit();
        } else {
            self.mouse_buttons_mask &= !button.bit();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.mouse_buttons_mask == 0
    }

    pub fn pressed_key_count(&self) -> usize {
        self.keys.len()
    }

    pub fn pressed_button_mask(&self) -> u8 {
        self.mouse_buttons_mask
    }

    /// Drains all currently held keys and mouse buttons in a clean release order:
    /// non-modifier keys first, modifier keys last, plus all held mouse buttons.
    pub fn drain_all(&mut self) -> (Vec<PressedKey>, Vec<MouseButton>) {
        let mut regular = Vec::new();
        let mut modifiers = Vec::new();
        for (_, key) in self.keys.drain() {
            if key.is_modifier() {
                modifiers.push(key);
            } else {
                regular.push(key);
            }
        }
        regular.extend(modifiers);

        let mut buttons = Vec::new();
        let mask = self.mouse_buttons_mask;
        self.mouse_buttons_mask = 0;
        for btn in MouseButton::ALL {
            if (mask & btn.bit()) != 0 {
                buttons.push(btn);
            }
        }

        (regular, buttons)
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.mouse_buttons_mask = 0;
    }
}
