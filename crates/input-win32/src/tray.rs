use crate::popup_menu::{FluentTrayPopup, apply_fluent_dark_frame};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DEFAULT_GUI_FONT, DeleteObject, GetStockObject, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
    ES_AUTOHSCROLL, GetWindowLongPtrW, GetWindowTextW, HICON, HMENU, ICONINFO, RegisterClassW,
    SW_SHOW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_EX_TOPMOST, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::PCWSTR;
use zapmouse_protocol::Edge;

pub const WM_APP_TRAY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 10;
const TRAY_ICON_UID: u32 = 1;

// Native PIN dialog child control IDs
const IDC_PIN_EDIT: usize = 2001;
const IDC_ADDR_EDIT: usize = 2002;
const IDC_BTN_OK: usize = 2003;
const IDC_BTN_CANCEL: usize = 2004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Idle,
    Connected,
    ActiveRemote,
    Locked,
}

#[derive(Debug, Clone)]
pub struct TrayStatusSnapshot {
    pub visual: TrayVisualState,
    pub status_line: String,
    pub ping_label: String,
    pub tooltip: String,
    pub peer_name: Option<String>,
    pub peer_connected: bool,
    pub peer_edge: Edge,
    pub locked_local: bool,
    pub fullscreen_locked: bool,
    pub edge_resistance_px: u32,
    pub ignore_corners: bool,
    pub clipboard_sync: bool,
    pub edge_drag_drop: bool,
    pub auto_lock_fullscreen: bool,
    pub has_peer_mac: bool,
    pub autostart_enabled: bool,
    pub active_pairing_pin: Option<String>,
    pub discovered_pairing_addr: Option<String>,
}

impl Default for TrayStatusSnapshot {
    fn default() -> Self {
        Self {
            visual: TrayVisualState::Idle,
            status_line: "Stato: In attesa di peer LAN...".to_string(),
            ping_label: "-- ms".to_string(),
            tooltip: "ZapMouse — In attesa di peer".to_string(),
            peer_name: None,
            peer_connected: false,
            peer_edge: Edge::Right,
            locked_local: false,
            fullscreen_locked: false,
            edge_resistance_px: 16,
            ignore_corners: true,
            clipboard_sync: true,
            edge_drag_drop: true,
            auto_lock_fullscreen: true,
            has_peer_mac: false,
            autostart_enabled: false,
            active_pairing_pin: None,
            discovered_pairing_addr: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum TrayMenuAction {
    SwitchToPeer,
    SwitchToLocal,
    ToggleLock,
    SetPeerEdge(Edge),
    SetEdgeResistance(u32),
    ToggleIgnoreCorners,
    ToggleClipboardSync,
    ToggleEdgeDragDrop,
    ToggleAutoFullscreen,
    QuickLockBoth,
    QuickLockPeer,
    QuickSleepBoth,
    QuickWakeOnLan,
    OpenDropDir,
    StartPairHost,
    OpenPairJoinDialog,
    SubmitPairJoin {
        pin: String,
        target_addr: Option<String>,
    },
    ToggleAutostart,
    OpenConfig,
    OpenLog,
    Exit,
}

pub struct TrayController {
    hwnd: HWND,
    icon_idle: HICON,
    icon_connected: HICON,
    icon_active: HICON,
    icon_locked: HICON,
    snapshot: TrayStatusSnapshot,
    added: bool,
    popup: Option<FluentTrayPopup>,
    pair_dialog_hwnd: Option<HWND>,
}

impl TrayController {
    pub fn new(hwnd: HWND, initial: TrayStatusSnapshot) -> Self {
        let icon_idle = create_status_icon([0x47, 0x55, 0x69], [0x94, 0xA3, 0xB8]);
        let icon_connected = create_status_icon([0x05, 0x96, 0x69], [0x34, 0xD3, 0x99]);
        let icon_active = create_status_icon([0xD9, 0x77, 0x06], [0xFB, 0xBF, 0x24]);
        let icon_locked = create_status_icon([0xDC, 0x26, 0x26], [0xF8, 0x71, 0x71]);
        let popup = FluentTrayPopup::new(hwnd, initial.clone());

        let mut controller = Self {
            hwnd,
            icon_idle,
            icon_connected,
            icon_active,
            icon_locked,
            snapshot: initial,
            added: false,
            popup,
            pair_dialog_hwnd: None,
        };
        controller.add_icon();
        controller
    }

    pub fn add_icon(&mut self) {
        let mut nid = self.base_nid();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = self.icon_for(self.snapshot.visual);
        copy_wide_truncated(&self.snapshot.tooltip, &mut nid.szTip);
        unsafe {
            let ok = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
            self.added = ok;
        }
    }

    pub fn update(&mut self, snapshot: TrayStatusSnapshot) {
        let icon_changed = self.snapshot.visual != snapshot.visual;
        let tip_changed = self.snapshot.tooltip != snapshot.tooltip;
        self.snapshot = snapshot.clone();
        if let Some(popup) = self.popup.as_mut() {
            popup.update_snapshot(snapshot);
        }
        if !self.added {
            self.add_icon();
            return;
        }
        // Skip synchronous Shell_NotifyIconW IPC to explorer.exe unless the icon or tooltip actually
        // changed, keeping the Win32 hook/WM_INPUT thread completely stutter-free!
        if !icon_changed && !tip_changed {
            return;
        }
        let mut nid = self.base_nid();
        nid.uFlags = NIF_ICON | NIF_TIP;
        nid.hIcon = self.icon_for(self.snapshot.visual);
        copy_wide_truncated(&self.snapshot.tooltip, &mut nid.szTip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn show_balloon(&mut self, title: &str, body: &str) {
        if !self.added {
            self.add_icon();
        }
        let mut nid = self.base_nid();
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        copy_wide_truncated(title, &mut nid.szInfoTitle);
        copy_wide_truncated(body, &mut nid.szInfo);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn show_fluent_popup(&mut self) {
        let snap = self.snapshot.clone();
        if let Some(popup) = self.popup.as_mut() {
            popup.show_at_cursor(snap);
        }
    }

    pub fn open_pair_join_dialog(&mut self) {
        if let Some(popup) = self.popup.as_mut() {
            popup.hide();
        }
        if let Some(existing) = self.pair_dialog_hwnd {
            unsafe {
                let _ = SetForegroundWindow(existing);
            }
            return;
        }
        let default_addr = self
            .snapshot
            .discovered_pairing_addr
            .clone()
            .unwrap_or_default();
        if let Some(dlg) = create_pair_join_dialog(self.hwnd, &default_addr) {
            self.pair_dialog_hwnd = Some(dlg);
        }
    }

    pub fn clear_pair_dialog_handle(&mut self) {
        self.pair_dialog_hwnd = None;
    }

    fn icon_for(&self, visual: TrayVisualState) -> HICON {
        match visual {
            TrayVisualState::Idle => self.icon_idle,
            TrayVisualState::Connected => self.icon_connected,
            TrayVisualState::ActiveRemote => self.icon_active,
            TrayVisualState::Locked => self.icon_locked,
        }
    }

    fn base_nid(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_UID,
            ..Default::default()
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.popup = None;
        unsafe {
            if let Some(dlg) = self.pair_dialog_hwnd.take() {
                let _ = DestroyWindow(dlg);
            }
            if self.added {
                let nid = self.base_nid();
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            let _ = DestroyIcon(self.icon_idle);
            let _ = DestroyIcon(self.icon_connected);
            let _ = DestroyIcon(self.icon_active);
            let _ = DestroyIcon(self.icon_locked);
        }
    }
}

pub fn open_path_in_shell(path: &Path) {
    let op = to_wide_null("open");
    let file = to_wide_null(&path.display().to_string());
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOW,
        );
    }
}

pub const WM_APP_PAIR_DIALOG_SUBMIT: u32 =
    windows::Win32::UI::WindowsAndMessaging::WM_APP + 20;
pub const WM_APP_PAIR_DIALOG_CLOSED: u32 =
    windows::Win32::UI::WindowsAndMessaging::WM_APP + 21;

pub struct PairDialogSubmission {
    pub pin: String,
    pub target_addr: Option<String>,
}

struct PairDialogState {
    owner_hwnd: HWND,
    pin_edit: HWND,
    addr_edit: HWND,
}

fn create_pair_join_dialog(owner_hwnd: HWND, default_addr: &str) -> Option<HWND> {
    let class_name = to_wide_null("ZapMousePairDialogClass");
    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None).ok()?.0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(pair_dialog_wndproc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let title = to_wide_null("ZapMouse — Abbina con PIN");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            420,
            280,
            390,
            215,
            Some(owner_hwnd),
            None,
            Some(hinstance),
            None,
        )
        .ok()?;

        apply_fluent_dark_frame(hwnd);

        let font = GetStockObject(DEFAULT_GUI_FONT);
        let static_cls = to_wide_null("STATIC");
        let edit_cls = to_wide_null("EDIT");
        let button_cls = to_wide_null("BUTTON");

        let lbl_pin = to_wide_null("PIN a 6 cifre mostrato sull'altro PC:");
        let h_lbl1 = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(static_cls.as_ptr()),
            PCWSTR(lbl_pin.as_ptr()),
            WS_CHILD | WS_VISIBLE,
            16,
            14,
            340,
            20,
            Some(hwnd),
            None,
            Some(hinstance),
            None,
        )
        .ok()?;

        let pin_edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(edit_cls.as_ptr()),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            16,
            36,
            340,
            24,
            Some(hwnd),
            Some(HMENU(IDC_PIN_EDIT as *mut _)),
            Some(hinstance),
            None,
        )
        .ok()?;

        let lbl_addr = to_wide_null("IP:Porta peer (lascia vuoto per auto-discovery LAN):");
        let h_lbl2 = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(static_cls.as_ptr()),
            PCWSTR(lbl_addr.as_ptr()),
            WS_CHILD | WS_VISIBLE,
            16,
            70,
            340,
            20,
            Some(hwnd),
            None,
            Some(hinstance),
            None,
        )
        .ok()?;

        let addr_initial = to_wide_null(default_addr);
        let addr_edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(edit_cls.as_ptr()),
            PCWSTR(addr_initial.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            16,
            92,
            340,
            24,
            Some(hwnd),
            Some(HMENU(IDC_ADDR_EDIT as *mut _)),
            Some(hinstance),
            None,
        )
        .ok()?;

        let ok_text = to_wide_null("Abbina");
        let h_ok = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(button_cls.as_ptr()),
            PCWSTR(ok_text.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            186,
            132,
            80,
            28,
            Some(hwnd),
            Some(HMENU(IDC_BTN_OK as *mut _)),
            Some(hinstance),
            None,
        )
        .ok()?;

        let cancel_text = to_wide_null("Annulla");
        let h_cancel = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(button_cls.as_ptr()),
            PCWSTR(cancel_text.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            276,
            132,
            80,
            28,
            Some(hwnd),
            Some(HMENU(IDC_BTN_CANCEL as *mut _)),
            Some(hinstance),
            None,
        )
        .ok()?;

        for child in [h_lbl1, pin_edit, h_lbl2, addr_edit, h_ok, h_cancel] {
            let _ = SendMessageW(child, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        }

        let state = Box::new(PairDialogState {
            owner_hwnd,
            pin_edit,
            addr_edit,
        });
        SetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            Box::into_raw(state) as isize,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        Some(hwnd)
    }
}

unsafe extern "system" fn pair_dialog_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let control_id = wparam.0 & 0xFFFF;
                if control_id == IDC_BTN_OK {
                    let ptr = GetWindowLongPtrW(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                    ) as *mut PairDialogState;
                    if !ptr.is_null() {
                        let st = &*ptr;
                        let pin = read_window_text(st.pin_edit).trim().to_string();
                        let addr = read_window_text(st.addr_edit).trim().to_string();
                        let submission = Box::new(PairDialogSubmission {
                            pin,
                            target_addr: if addr.is_empty() { None } else { Some(addr) },
                        });
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                            Some(st.owner_hwnd),
                            WM_APP_PAIR_DIALOG_SUBMIT,
                            WPARAM(0),
                            LPARAM(Box::into_raw(submission) as isize),
                        );
                    }
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                } else if control_id == IDC_BTN_CANCEL {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            windows::Win32::UI::WindowsAndMessaging::WM_NCDESTROY => {
                let ptr = SetWindowLongPtrW(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                    0,
                ) as *mut PairDialogState;
                if !ptr.is_null() {
                    let st = Box::from_raw(ptr);
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(st.owner_hwnd),
                        WM_APP_PAIR_DIALOG_CLOSED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn read_window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn copy_wide_truncated(text: &str, dest: &mut [u16]) {
    dest.fill(0);
    if dest.is_empty() {
        return;
    }
    let max = dest.len() - 1;
    for (i, ch) in text.encode_utf16().take(max).enumerate() {
        dest[i] = ch;
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn create_status_icon(bg_rgb: [u8; 3], accent_rgb: [u8; 3]) -> HICON {
    const SIZE: i32 = 32;
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE,
                biHeight: -SIZE,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let Ok(hbm_color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return HICON::default();
        };

        if !bits.is_null() {
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (SIZE * SIZE) as usize);
            let cx = 15.5_f32;
            let cy = 15.5_f32;

            for y in 0..SIZE {
                for x in 0..SIZE {
                    let dx = x as f32 - cx;
                    let dy = y as f32 - cy;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let idx = (y * SIZE + x) as usize;

                    if dist > 14.5 {
                        pixels[idx] = 0x0000_0000;
                    } else if dist > 12.2 {
                        pixels[idx] = argb(255, accent_rgb[0], accent_rgb[1], accent_rgb[2]);
                    } else {
                        let is_z = (y >= 9 && y <= 11 && x >= 10 && x <= 21)
                            || (y >= 20 && y <= 22 && x >= 10 && x <= 21)
                            || (y >= 11 && y <= 20 && ((x + y) >= 30 && (x + y) <= 32));
                        if is_z {
                            pixels[idx] = argb(255, 255, 255, 255);
                        } else {
                            pixels[idx] = argb(255, bg_rgb[0], bg_rgb[1], bg_rgb[2]);
                        }
                    }
                }
            }
        }

        let mask_bytes = [0u8; (SIZE * SIZE / 8) as usize];
        let hbm_mask: HBITMAP = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bytes.as_ptr() as *const _));

        let info = ICONINFO {
            fIcon: windows::core::BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
        icon
    }
}

const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}
