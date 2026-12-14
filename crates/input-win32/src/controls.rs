use crate::inject::ZAPMOUSE_INJECT_TAG;
use std::mem::size_of;
use std::net::Ipv4Addr;
use windows::Win32::NetworkManagement::IpHelper::SendARP;
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_ESCAPE,
};

pub fn lock_workstation() {
    unsafe {
        let _ = LockWorkStation();
    }
}

pub fn sleep_workstation() {
    unsafe {
        let _ = SetSuspendState(0, 0, 0);
    }
}

pub fn inject_media_vk(vk_code: u16) {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk_code),
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: ZAPMOUSE_INJECT_TAG,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk_code),
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: ZAPMOUSE_INJECT_TAG,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Cancels an in-progress local Explorer OLE drag operation cleanly via synthetic Escape key
/// (tagged with `ZAPMOUSE_INJECT_TAG` so our keyboard hook ignores it).
pub fn send_cancel_escape() {
    inject_media_vk(VK_ESCAPE.0);
}

/// Resolves a LAN IPv4 peer's Ethernet/Wi-Fi MAC address via Win32 `SendARP` so Wake-on-LAN
/// works automatically without manual MAC configuration.
pub fn resolve_peer_mac_arp(ip: Ipv4Addr) -> Option<[u8; 6]> {
    let dest_ip = u32::from_ne_bytes(ip.octets());
    let mut mac = [0u8; 6];
    let mut mac_len: u32 = 6;
    let status = unsafe { SendARP(dest_ip, 0, mac.as_mut_ptr().cast(), &mut mac_len) };
    if status == 0 && mac_len == 6 && mac.iter().any(|&b| b != 0) {
        Some(mac)
    } else {
        None
    }
}
