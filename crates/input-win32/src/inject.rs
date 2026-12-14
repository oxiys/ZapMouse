use std::mem::size_of;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
    VK_NUMLOCK, VK_PAUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos, XBUTTON1, XBUTTON2};
use zapmouse_core::PressedKey;
use zapmouse_protocol::{KeyFlags, MouseButton, WheelAxis};

/// Signature stored in `dwExtraInfo` on every injected input event as defense-in-depth
/// alongside `LLMHF_INJECTED` / `LLKHF_INJECTED`.
pub const ZAPMOUSE_INJECT_TAG: usize = 0x5A41_504D;

pub fn get_cursor_pos() -> (i32, i32) {
    let mut pt = POINT::default();
    unsafe {
        if GetCursorPos(&mut pt).is_ok() {
            (pt.x, pt.y)
        } else {
            (0, 0)
        }
    }
}

pub fn set_cursor_pos(x: i32, y: i32) {
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

pub fn inject_mouse_delta(dx: i32, dy: i32) {
    if dx == 0 && dy == 0 {
        return;
    }
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: ZAPMOUSE_INJECT_TAG,
            },
        },
    };
    send_inputs(&[input]);
}

pub fn inject_mouse_button(button: MouseButton, pressed: bool) {
    send_inputs(&[build_mouse_button_input(button, pressed)]);
}

pub fn inject_mouse_wheel(axis: WheelAxis, delta: i16) {
    if delta == 0 {
        return;
    }
    let flags = match axis {
        WheelAxis::Vertical => MOUSEEVENTF_WHEEL,
        WheelAxis::Horizontal => MOUSEEVENTF_HWHEEL,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: (delta as i32) as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: ZAPMOUSE_INJECT_TAG,
            },
        },
    };
    send_inputs(&[input]);
}

pub fn inject_key(scancode: u16, vk_code: u16, flags: KeyFlags, pressed: bool) {
    send_inputs(&[build_key_input(scancode, vk_code, flags, pressed)]);
}

/// Atomically releases all tracked pressed keys and mouse buttons in a single `SendInput` batch.
pub fn release_inputs(keys: &[PressedKey], buttons: &[MouseButton]) {
    if keys.is_empty() && buttons.is_empty() {
        return;
    }
    let mut batch = Vec::with_capacity(keys.len() + buttons.len());
    for key in keys {
        batch.push(build_key_input(key.scancode, key.vk_code, key.flags, false));
    }
    for &btn in buttons {
        batch.push(build_mouse_button_input(btn, false));
    }
    send_inputs(&batch);
}

fn build_mouse_button_input(button: MouseButton, pressed: bool) -> INPUT {
    let (flags, mouse_data): (MOUSE_EVENT_FLAGS, u32) = match (button, pressed) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as u32),
        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1 as u32),
        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as u32),
        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2 as u32),
    };

    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: ZAPMOUSE_INJECT_TAG,
            },
        },
    }
}

/// Builds a Win32 hardware-scancode `INPUT_KEYBOARD` record handling all Windows edge cases:
/// - `Pause` (`E1 1D 45`): must be injected via `VK_PAUSE` because Win32 `KEYEVENTF_SCANCODE`
///   cannot represent `E1`-prefixed scancodes and confuses `0x45` with `NumLock`.
/// - `NumLock` (`0x45`): requires `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY`.
/// - `Right Shift` (`0x36`): must NOT carry `KEYEVENTF_EXTENDEDKEY`.
/// - Extended `E0` keys (Arrows, Insert/Delete/Home/End/PgUp/PgDn, RCtrl, RAlt/AltGr, LWin,
///   RWin, PrintScreen, Numpad Enter, Numpad `/`): `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY`.
/// - Standard & ISO keys (including Italian `< >` scancode `0x56` and `AltGr` `LCtrl+RAlt`):
///   pure `KEYEVENTF_SCANCODE` with `wVk = 0`.
fn build_key_input(scancode: u16, vk_code: u16, flags: KeyFlags, pressed: bool) -> INPUT {
    let keyup_flag = if pressed {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };

    if flags.is_pause_e1() || vk_code == VK_PAUSE.0 {
        return INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_PAUSE,
                    wScan: 0,
                    dwFlags: keyup_flag,
                    time: 0,
                    dwExtraInfo: ZAPMOUSE_INJECT_TAG,
                },
            },
        };
    }

    let scan_low = scancode & 0x00FF;
    let is_numlock = vk_code == VK_NUMLOCK.0 || (scan_low == 0x45 && !flags.is_pause_e1());
    let is_rshift = scan_low == 0x36 && !flags.is_extended_e0();

    let mut dw_flags = KEYEVENTF_SCANCODE | keyup_flag;
    if is_numlock || (flags.is_extended_e0() && !is_rshift) {
        dw_flags |= KEYEVENTF_EXTENDEDKEY;
    }

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan_low,
                dwFlags: dw_flags,
                time: 0,
                dwExtraInfo: ZAPMOUSE_INJECT_TAG,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    unsafe {
        let _ = SendInput(inputs, size_of::<INPUT>() as i32);
    }
}
