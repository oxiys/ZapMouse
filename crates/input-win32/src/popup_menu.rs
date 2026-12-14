use crate::tray::{TrayMenuAction, TrayStatusSnapshot, TrayVisualState};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush,
    DEFAULT_CHARSET, DeleteDC, DeleteObject, DrawTextW, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, Ellipse, EndPaint, FF_SWISS, FillRect,
    GetMonitorInfoW, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_NULL, PS_SOLID, RoundRect,
    SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, HWND_TOPMOST, IDC_ARROW, IDC_HAND, LoadCursorW, PostMessageW,
    RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOZORDER, SetCursor, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_ERASEBKGND,
    WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_SETCURSOR,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::PCWSTR;
use zapmouse_protocol::Edge;

const WM_MOUSELEAVE: u32 = 0x02A3;

pub const WM_APP_POPUP_ACTION: u32 = WM_APP + 40;

pub struct PopupActionPayload {
    pub action: TrayMenuAction,
}

const BASE_WIDTH: i32 = 324;

// Modern Windows 11 Fluent Dark Palette (COLORREF = 0x00BBGGRR)
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32))
}

const COL_BG: COLORREF = rgb(24, 27, 34);
const COL_SURFACE: COLORREF = rgb(34, 39, 49);
const COL_SURFACE_HOVER: COLORREF = rgb(46, 53, 67);
const COL_BORDER: COLORREF = rgb(52, 60, 76);
const COL_DIVIDER: COLORREF = rgb(42, 48, 60);
const COL_TEXT_PRIMARY: COLORREF = rgb(241, 245, 249);
const COL_TEXT_SECONDARY: COLORREF = rgb(148, 163, 184);
const COL_TEXT_MUTED: COLORREF = rgb(100, 116, 139);
const COL_ACCENT: COLORREF = rgb(16, 185, 129); // Emerald-Teal
const COL_ACCENT_HOVER: COLORREF = rgb(20, 204, 143);
const COL_ACCENT_DARK: COLORREF = rgb(13, 45, 38);
const COL_AMBER: COLORREF = rgb(245, 158, 11);
const COL_AMBER_BG: COLORREF = rgb(52, 38, 15);
const COL_DANGER: COLORREF = rgb(220, 38, 38);
const COL_DANGER_HOVER: COLORREF = rgb(153, 27, 27);
const COL_DANGER_TEXT: COLORREF = rgb(252, 165, 165);
const COL_SWITCH_OFF: COLORREF = rgb(66, 75, 92);
const COL_WHITE: COLORREF = rgb(255, 255, 255);

#[derive(Debug, Clone)]
enum WidgetKind {
    PrimaryButton {
        label: String,
        accent: bool,
        danger: bool,
        enabled: bool,
    },
    Segment {
        label: String,
        active: bool,
    },
    ToggleRow {
        label: String,
        checked: bool,
    },
    MiniButton {
        label: String,
        enabled: bool,
        danger: bool,
    },
}

#[derive(Debug, Clone)]
struct HitWidget {
    rect: RECT,
    action: TrayMenuAction,
    dismiss_on_click: bool,
    enabled: bool,
    kind: WidgetKind,
}

#[derive(Debug, Clone)]
enum StaticItem {
    SectionLabel { rect: RECT, text: String },
    Divider { y: i32, left: i32, right: i32 },
    PinBanner { rect: RECT, pin: String },
}

struct PopupState {
    owner_hwnd: HWND,
    snapshot: TrayStatusSnapshot,
    widgets: Vec<HitWidget>,
    statics: Vec<StaticItem>,
    hovered_idx: Option<usize>,
    tracking_mouse: bool,
    dpi: u32,
    content_height: i32,
}

impl PopupState {
    fn sc(&self, px: i32) -> i32 {
        (px * self.dpi as i32 + 48) / 96
    }

    fn rebuild_layout(&mut self) {
        self.widgets.clear();
        self.statics.clear();

        let pad = self.sc(14);
        let w = self.sc(BASE_WIDTH);
        let inner_w = w - pad * 2;
        let gap = self.sc(6);

        // Header occupies [0 .. sc(60)]
        let mut y = self.sc(62);

        // Optional glowing PIN banner when Host pairing is active
        if let Some(pin) = &self.snapshot.active_pairing_pin {
            let bh = self.sc(34);
            self.statics.push(StaticItem::PinBanner {
                rect: RECT {
                    left: pad,
                    top: y,
                    right: w - pad,
                    bottom: y + bh,
                },
                pin: pin.clone(),
            });
            y += bh + self.sc(10);
        }

        // Primary 2-button bar: [ Passa a Peer / Torna qui ]  [ Blocca / Sblocca ]
        let btn_h = self.sc(32);
        let half_w = (inner_w - gap) / 2;
        let switch_label = if self.snapshot.peer_connected {
            let name = self.snapshot.peer_name.as_deref().unwrap_or("Peer");
            format!("Passa a {name}")
        } else {
            "In attesa peer".to_string()
        };
        self.widgets.push(HitWidget {
            rect: RECT {
                left: pad,
                top: y,
                right: pad + half_w,
                bottom: y + btn_h,
            },
            action: TrayMenuAction::SwitchToPeer,
            dismiss_on_click: true,
            enabled: self.snapshot.peer_connected,
            kind: WidgetKind::PrimaryButton {
                label: switch_label,
                accent: self.snapshot.peer_connected,
                danger: false,
                enabled: self.snapshot.peer_connected,
            },
        });

        let lock_active = self.snapshot.locked_local;
        let lock_label = if lock_active {
            "Sblocca cursore"
        } else if self.snapshot.fullscreen_locked {
            "Fullscreen Lock"
        } else {
            "Blocca su PC"
        };
        self.widgets.push(HitWidget {
            rect: RECT {
                left: pad + half_w + gap,
                top: y,
                right: w - pad,
                bottom: y + btn_h,
            },
            action: TrayMenuAction::ToggleLock,
            dismiss_on_click: false,
            enabled: true,
            kind: WidgetKind::PrimaryButton {
                label: lock_label.to_string(),
                accent: false,
                danger: lock_active || self.snapshot.fullscreen_locked,
                enabled: true,
            },
        });
        y += btn_h + self.sc(12);

        // Divider
        self.statics.push(StaticItem::Divider {
            y,
            left: pad,
            right: w - pad,
        });
        y += self.sc(10);

        // POSIZIONE PEER (4-way segmented selector)
        let lbl_h = self.sc(16);
        self.statics.push(StaticItem::SectionLabel {
            rect: RECT {
                left: pad,
                top: y,
                right: w - pad,
                bottom: y + lbl_h,
            },
            text: "POSIZIONE PEER".to_string(),
        });
        y += lbl_h + self.sc(6);

        let seg_h = self.sc(28);
        let seg_gap = self.sc(4);
        let seg_w = (inner_w - seg_gap * 3) / 4;
        for (idx, (edge, label)) in [
            (Edge::Left, "Sinistra"),
            (Edge::Right, "Destra"),
            (Edge::Top, "Sopra"),
            (Edge::Bottom, "Sotto"),
        ]
        .into_iter()
        .enumerate()
        {
            let x0 = pad + (idx as i32) * (seg_w + seg_gap);
            let x1 = if idx == 3 { w - pad } else { x0 + seg_w };
            self.widgets.push(HitWidget {
                rect: RECT {
                    left: x0,
                    top: y,
                    right: x1,
                    bottom: y + seg_h,
                },
                action: TrayMenuAction::SetPeerEdge(edge),
                dismiss_on_click: false,
                enabled: true,
                kind: WidgetKind::Segment {
                    label: label.to_string(),
                    active: self.snapshot.peer_edge == edge,
                },
            });
        }
        y += seg_h + self.sc(12);

        // PRODUTTIVITÀ toggles
        self.statics.push(StaticItem::SectionLabel {
            rect: RECT {
                left: pad,
                top: y,
                right: w - pad,
                bottom: y + lbl_h,
            },
            text: "PRODUTTIVITÀ & COMFORT".to_string(),
        });
        y += lbl_h + self.sc(4);

        let row_h = self.sc(30);
        for (label, checked, action) in [
            (
                "Appunti condivisi (Testo / Img / File)",
                self.snapshot.clipboard_sync,
                TrayMenuAction::ToggleClipboardSync,
            ),
            (
                "Drag & Drop file oltre il bordo",
                self.snapshot.edge_drag_drop,
                TrayMenuAction::ToggleEdgeDragDrop,
            ),
            (
                "Auto-blocco giochi / Fullscreen",
                self.snapshot.auto_lock_fullscreen,
                TrayMenuAction::ToggleAutoFullscreen,
            ),
            (
                "Ignora angoli estremi (X / Start)",
                self.snapshot.ignore_corners,
                TrayMenuAction::ToggleIgnoreCorners,
            ),
        ] {
            self.widgets.push(HitWidget {
                rect: RECT {
                    left: pad - self.sc(4),
                    top: y,
                    right: w - pad + self.sc(4),
                    bottom: y + row_h,
                },
                action,
                dismiss_on_click: false,
                enabled: true,
                kind: WidgetKind::ToggleRow {
                    label: label.to_string(),
                    checked,
                },
            });
            y += row_h + self.sc(2);
        }
        y += self.sc(6);

        // RESISTENZA BORDO (4-way segmented selector)
        self.statics.push(StaticItem::SectionLabel {
            rect: RECT {
                left: pad,
                top: y,
                right: w - pad,
                bottom: y + lbl_h,
            },
            text: "RESISTENZA BORDO".to_string(),
        });
        y += lbl_h + self.sc(6);

        for (idx, (px, label)) in [
            (0u32, "0 px"),
            (16u32, "16 px"),
            (32u32, "32 px"),
            (64u32, "64 px"),
        ]
        .into_iter()
        .enumerate()
        {
            let x0 = pad + (idx as i32) * (seg_w + seg_gap);
            let x1 = if idx == 3 { w - pad } else { x0 + seg_w };
            self.widgets.push(HitWidget {
                rect: RECT {
                    left: x0,
                    top: y,
                    right: x1,
                    bottom: y + seg_h,
                },
                action: TrayMenuAction::SetEdgeResistance(px),
                dismiss_on_click: false,
                enabled: true,
                kind: WidgetKind::Segment {
                    label: label.to_string(),
                    active: self.snapshot.edge_resistance_px == px,
                },
            });
        }
        y += seg_h + self.sc(12);

        self.statics.push(StaticItem::Divider {
            y,
            left: pad,
            right: w - pad,
        });
        y += self.sc(10);

        // CONTROLLI RAPIDI & ABBINAMENTO (compact 2-col pill grid)
        self.statics.push(StaticItem::SectionLabel {
            rect: RECT {
                left: pad,
                top: y,
                right: w - pad,
                bottom: y + lbl_h,
            },
            text: "CONTROLLI RAPIDI & ABBINAMENTO".to_string(),
        });
        y += lbl_h + self.sc(6);

        let mini_h = self.sc(28);
        let grid_rows: [(&str, TrayMenuAction, bool, bool, &str, TrayMenuAction, bool, bool); 3] = [
            (
                "Blocca entrambi",
                TrayMenuAction::QuickLockBoth,
                true,
                true,
                "Sospendi tutti",
                TrayMenuAction::QuickSleepBoth,
                true,
                true,
            ),
            (
                "Sveglia (WoL)",
                TrayMenuAction::QuickWakeOnLan,
                self.snapshot.has_peer_mac,
                true,
                "Cartella file",
                TrayMenuAction::OpenDropDir,
                true,
                true,
            ),
            (
                "Genera PIN (Host)",
                TrayMenuAction::StartPairHost,
                true,
                false,
                "Inserisci PIN...",
                TrayMenuAction::OpenPairJoinDialog,
                true,
                true,
            ),
        ];

        for (l1, a1, e1, d1, l2, a2, e2, d2) in grid_rows {
            self.widgets.push(HitWidget {
                rect: RECT {
                    left: pad,
                    top: y,
                    right: pad + half_w,
                    bottom: y + mini_h,
                },
                action: a1,
                dismiss_on_click: d1,
                enabled: e1,
                kind: WidgetKind::MiniButton {
                    label: l1.to_string(),
                    enabled: e1,
                    danger: false,
                },
            });
            self.widgets.push(HitWidget {
                rect: RECT {
                    left: pad + half_w + gap,
                    top: y,
                    right: w - pad,
                    bottom: y + mini_h,
                },
                action: a2,
                dismiss_on_click: d2,
                enabled: e2,
                kind: WidgetKind::MiniButton {
                    label: l2.to_string(),
                    enabled: e2,
                    danger: false,
                },
            });
            y += mini_h + gap;
        }

        y += self.sc(4);
        self.statics.push(StaticItem::Divider {
            y,
            left: pad,
            right: w - pad,
        });
        y += self.sc(8);

        // Autostart toggle row
        self.widgets.push(HitWidget {
            rect: RECT {
                left: pad - self.sc(4),
                top: y,
                right: w - pad + self.sc(4),
                bottom: y + row_h,
            },
            action: TrayMenuAction::ToggleAutostart,
            dismiss_on_click: false,
            enabled: true,
            kind: WidgetKind::ToggleRow {
                label: "Avvia con Windows".to_string(),
                checked: self.snapshot.autostart_enabled,
            },
        });
        y += row_h + self.sc(8);

        // Footer bar: [ Config ] [ Log ] [ Esci ]
        let third_w = (inner_w - gap * 2) / 3;
        for (idx, (label, action, danger)) in [
            ("Config", TrayMenuAction::OpenConfig, false),
            ("Log", TrayMenuAction::OpenLog, false),
            ("Esci", TrayMenuAction::Exit, true),
        ]
        .into_iter()
        .enumerate()
        {
            let x0 = pad + (idx as i32) * (third_w + gap);
            let x1 = if idx == 2 { w - pad } else { x0 + third_w };
            self.widgets.push(HitWidget {
                rect: RECT {
                    left: x0,
                    top: y,
                    right: x1,
                    bottom: y + mini_h,
                },
                action,
                dismiss_on_click: true,
                enabled: true,
                kind: WidgetKind::MiniButton {
                    label: label.to_string(),
                    enabled: true,
                    danger,
                },
            });
        }
        y += mini_h + pad;

        self.content_height = y;
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<usize> {
        for (i, w) in self.widgets.iter().enumerate() {
            if w.enabled
                && x >= w.rect.left
                && x < w.rect.right
                && y >= w.rect.top
                && y < w.rect.bottom
            {
                return Some(i);
            }
        }
        None
    }
}

pub struct FluentTrayPopup {
    hwnd: HWND,
    visible: bool,
}

impl FluentTrayPopup {
    pub fn new(owner_hwnd: HWND, initial: TrayStatusSnapshot) -> Option<Self> {
        let class_name = to_wide_null("ZapMouseFluentTrayPopup");
        let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None).ok()?.0) };

        let wc = WNDCLASSW {
            lpfnWndProc: Some(popup_wndproc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                BASE_WIDTH,
                400,
                Some(owner_hwnd),
                None,
                Some(hinstance),
                None,
            )
            .ok()?
        };

        apply_fluent_dark_frame(hwnd);

        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let mut state = Box::new(PopupState {
            owner_hwnd,
            snapshot: initial,
            widgets: Vec::new(),
            statics: Vec::new(),
            hovered_idx: None,
            tracking_mouse: false,
            dpi,
            content_height: 440,
        });
        state.rebuild_layout();

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        }

        Some(Self {
            hwnd,
            visible: false,
        })
    }

    pub fn update_snapshot(&mut self, snapshot: TrayStatusSnapshot) {
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut PopupState;
            if ptr.is_null() {
                return;
            }
            let st = &mut *ptr;
            let prev_h = st.content_height;
            st.snapshot = snapshot;
            st.dpi = GetDpiForWindow(self.hwnd).max(96);
            st.rebuild_layout();
            if self.visible {
                if st.content_height != prev_h {
                    let w = st.sc(BASE_WIDTH);
                    let h = st.content_height;
                    let mut rc = RECT::default();
                    let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.hwnd, &mut rc);
                    let new_y = rc.bottom - h;
                    let _ = SetWindowPos(self.hwnd, None, rc.left, new_y, w, h, SWP_NOZORDER);
                }
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }
    }

    pub fn show_at_cursor(&mut self, snapshot: TrayStatusSnapshot) {
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut PopupState;
            if ptr.is_null() {
                return;
            }
            let st = &mut *ptr;
            st.snapshot = snapshot;
            st.dpi = GetDpiForWindow(self.hwnd).max(96);
            st.hovered_idx = None;
            st.rebuild_layout();

            let w = st.sc(BASE_WIDTH);
            let h = st.content_height;
            let margin = st.sc(10);

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);

            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let work = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                mi.rcWork
            } else {
                RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1040,
                }
            };

            let mut x = pt.x - w / 2;
            let mut y = pt.y - h - margin;
            if y < work.top + margin {
                y = work.top + margin;
            }
            if y + h > work.bottom - margin {
                y = (work.bottom - margin - h).max(work.top);
            }
            if x + w > work.right - margin {
                x = work.right - margin - w;
            }
            if x < work.left + margin {
                x = work.left + margin;
            }

            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(0),
            );
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            self.visible = true;
        }
    }

    pub fn hide(&mut self) {
        self.visible = false;
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
}

impl Drop for FluentTrayPopup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

pub fn apply_fluent_dark_frame(hwnd: HWND) {
    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let border_color: u32 = COL_BORDER.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border_color as *const u32).cast(),
            size_of::<u32>() as u32,
        );
    }
}

unsafe extern "system" fn popup_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PopupState;
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !ptr.is_null() {
                    paint_popup(hwnd, hdc, &*ptr);
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PopupState;
                if !ptr.is_null() {
                    let st = &mut *ptr;
                    if !st.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                        st.tracking_mouse = true;
                    }
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let new_hover = st.hit_test(x, y);
                    if new_hover != st.hovered_idx {
                        st.hovered_idx = new_hover;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PopupState;
                if !ptr.is_null() {
                    let st = &mut *ptr;
                    st.tracking_mouse = false;
                    if st.hovered_idx.take().is_some() {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PopupState;
                let hovering = !ptr.is_null() && (*ptr).hovered_idx.is_some();
                let cursor_id = if hovering { IDC_HAND } else { IDC_ARROW };
                if let Ok(hcur) = LoadCursorW(None, cursor_id) {
                    SetCursor(Some(hcur));
                }
                LRESULT(1)
            }
            WM_LBUTTONUP => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PopupState;
                if !ptr.is_null() {
                    let st = &mut *ptr;
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    if let Some(idx) = st.hit_test(x, y) {
                        let widget = st.widgets[idx].clone();
                        let owner = st.owner_hwnd;
                        if widget.dismiss_on_click {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                        let payload = Box::new(PopupActionPayload {
                            action: widget.action,
                        });
                        let _ = PostMessageW(
                            Some(owner),
                            WM_APP_POPUP_ACTION,
                            WPARAM(0),
                            LPARAM(Box::into_raw(payload) as isize),
                        );
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                if wparam.0 as u16 == VK_ESCAPE.0 {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                LRESULT(0)
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut PopupState;
                if !ptr.is_null() {
                    let _ = Box::from_raw(ptr);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn paint_popup(hwnd: HWND, screen_dc: HDC, st: &PopupState) {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    unsafe {
        // Double-buffered paint for zero flicker on hover / live updates.
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let mem_bmp = CreateCompatibleBitmap(screen_dc, w, h);
        let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));

        let bg_brush = CreateSolidBrush(COL_BG);
        FillRect(mem_dc, &rc, bg_brush);
        let _ = DeleteObject(HGDIOBJ(bg_brush.0));

        let _ = SetBkMode(mem_dc, TRANSPARENT);

        let font_title = create_segoe_font(-st.sc(16), 600);
        let font_sub = create_segoe_font(-st.sc(12), 400);
        let font_section = create_segoe_font(-st.sc(10), 600);
        let font_body = create_segoe_font(-st.sc(12), 500);
        let font_small = create_segoe_font(-st.sc(11), 600);

        // --- Header ---
        let pad = st.sc(14);
        let badge_sz = st.sc(28);
        let badge_rc = RECT {
            left: pad,
            top: st.sc(14),
            right: pad + badge_sz,
            bottom: st.sc(14) + badge_sz,
        };
        let status_color = match st.snapshot.visual {
            TrayVisualState::Connected => COL_ACCENT,
            TrayVisualState::ActiveRemote => COL_AMBER,
            TrayVisualState::Locked => COL_DANGER,
            TrayVisualState::Idle => COL_TEXT_MUTED,
        };
        draw_rounded_rect(mem_dc, badge_rc, st.sc(8), status_color, None);
        draw_text(
            mem_dc,
            "Z",
            badge_rc,
            font_title,
            COL_WHITE,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        let title_rc = RECT {
            left: badge_rc.right + st.sc(10),
            top: st.sc(11),
            right: w - st.sc(96),
            bottom: st.sc(31),
        };
        draw_text(
            mem_dc,
            "ZapMouse",
            title_rc,
            font_title,
            COL_TEXT_PRIMARY,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        let subtitle = if st.snapshot.locked_local {
            "Bloccato su questo PC".to_string()
        } else if st.snapshot.fullscreen_locked {
            "Auto-blocco Fullscreen attivo".to_string()
        } else if st.snapshot.peer_connected {
            let name = st.snapshot.peer_name.as_deref().unwrap_or("Peer");
            format!("Connesso a {name}")
        } else {
            "In attesa di peer LAN...".to_string()
        };
        let sub_rc = RECT {
            left: badge_rc.right + st.sc(10),
            top: st.sc(30),
            right: w - st.sc(92),
            bottom: st.sc(48),
        };
        draw_text(
            mem_dc,
            &subtitle,
            sub_rc,
            font_sub,
            COL_TEXT_SECONDARY,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        // Live Ping Pill (top-right)
        let pill_w = st.sc(76);
        let pill_h = st.sc(24);
        let pill_rc = RECT {
            left: w - pad - pill_w,
            top: st.sc(16),
            right: w - pad,
            bottom: st.sc(16) + pill_h,
        };
        let pill_bg = if st.snapshot.peer_connected {
            COL_ACCENT_DARK
        } else {
            COL_SURFACE
        };
        draw_rounded_rect(mem_dc, pill_rc, st.sc(12), pill_bg, Some(status_color));

        // Status dot inside ping pill
        let dot_r = st.sc(3);
        let dot_cx = pill_rc.left + st.sc(11);
        let dot_cy = (pill_rc.top + pill_rc.bottom) / 2;
        draw_circle(mem_dc, dot_cx, dot_cy, dot_r, status_color);

        let ping_rc = RECT {
            left: pill_rc.left + st.sc(18),
            top: pill_rc.top,
            right: pill_rc.right - st.sc(6),
            bottom: pill_rc.bottom,
        };
        let ping_label = if st.snapshot.peer_connected {
            st.snapshot.ping_label.as_str()
        } else {
            "Offline"
        };
        draw_text(
            mem_dc,
            ping_label,
            ping_rc,
            font_small,
            if st.snapshot.peer_connected {
                COL_ACCENT
            } else {
                COL_TEXT_SECONDARY
            },
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );

        // --- Static elements (dividers, section headers, PIN banner) ---
        for item in &st.statics {
            match item {
                StaticItem::SectionLabel { rect, text } => {
                    draw_text(
                        mem_dc,
                        text,
                        *rect,
                        font_section,
                        COL_TEXT_MUTED,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                StaticItem::Divider { y, left, right } => {
                    let div_rc = RECT {
                        left: *left,
                        top: *y,
                        right: *right,
                        bottom: *y + 1,
                    };
                    let br = CreateSolidBrush(COL_DIVIDER);
                    FillRect(mem_dc, &div_rc, br);
                    let _ = DeleteObject(HGDIOBJ(br.0));
                }
                StaticItem::PinBanner { rect, pin } => {
                    draw_rounded_rect(mem_dc, *rect, st.sc(8), COL_AMBER_BG, Some(COL_AMBER));
                    let spaced: String = pin
                        .chars()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let msg = format!("PIN ABBINAMENTO (120s):   {spaced}");
                    draw_text(
                        mem_dc,
                        &msg,
                        *rect,
                        font_small,
                        COL_AMBER,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
            }
        }

        // --- Interactive widgets ---
        for (idx, widget) in st.widgets.iter().enumerate() {
            let hovered = st.hovered_idx == Some(idx);
            match &widget.kind {
                WidgetKind::PrimaryButton {
                    label,
                    accent,
                    danger,
                    enabled,
                } => {
                    let (fill, text_col, border) = if !enabled {
                        (COL_SURFACE, COL_TEXT_MUTED, Some(COL_DIVIDER))
                    } else if *danger {
                        (
                            if hovered { COL_DANGER_HOVER } else { COL_DANGER },
                            COL_WHITE,
                            None,
                        )
                    } else if *accent {
                        (
                            if hovered { COL_ACCENT_HOVER } else { COL_ACCENT },
                            rgb(10, 22, 18),
                            None,
                        )
                    } else {
                        (
                            if hovered { COL_SURFACE_HOVER } else { COL_SURFACE },
                            COL_TEXT_PRIMARY,
                            Some(COL_BORDER),
                        )
                    };
                    draw_rounded_rect(mem_dc, widget.rect, st.sc(8), fill, border);
                    draw_text(
                        mem_dc,
                        label,
                        widget.rect,
                        font_small,
                        text_col,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                }
                WidgetKind::Segment { label, active } => {
                    let (fill, text_col, border) = if *active {
                        (
                            if hovered { COL_ACCENT_HOVER } else { COL_ACCENT },
                            rgb(10, 22, 18),
                            None,
                        )
                    } else {
                        (
                            if hovered { COL_SURFACE_HOVER } else { COL_SURFACE },
                            COL_TEXT_SECONDARY,
                            Some(COL_DIVIDER),
                        )
                    };
                    draw_rounded_rect(mem_dc, widget.rect, st.sc(7), fill, border);
                    draw_text(
                        mem_dc,
                        label,
                        widget.rect,
                        font_small,
                        text_col,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                WidgetKind::ToggleRow { label, checked } => {
                    if hovered {
                        draw_rounded_rect(mem_dc, widget.rect, st.sc(7), COL_SURFACE, None);
                    }
                    let text_rc = RECT {
                        left: widget.rect.left + st.sc(6),
                        top: widget.rect.top,
                        right: widget.rect.right - st.sc(46),
                        bottom: widget.rect.bottom,
                    };
                    draw_text(
                        mem_dc,
                        label,
                        text_rc,
                        font_body,
                        COL_TEXT_PRIMARY,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );

                    // Modern pill toggle switch
                    let sw_w = st.sc(34);
                    let sw_h = st.sc(18);
                    let sw_top = (widget.rect.top + widget.rect.bottom - sw_h) / 2;
                    let sw_right = widget.rect.right - st.sc(6);
                    let sw_rc = RECT {
                        left: sw_right - sw_w,
                        top: sw_top,
                        right: sw_right,
                        bottom: sw_top + sw_h,
                    };
                    let track_col = if *checked { COL_ACCENT } else { COL_SWITCH_OFF };
                    draw_rounded_rect(mem_dc, sw_rc, sw_h, track_col, None);

                    let thumb_r = st.sc(6);
                    let thumb_cy = (sw_rc.top + sw_rc.bottom) / 2;
                    let thumb_cx = if *checked {
                        sw_rc.right - st.sc(9)
                    } else {
                        sw_rc.left + st.sc(9)
                    };
                    draw_circle(mem_dc, thumb_cx, thumb_cy, thumb_r, COL_WHITE);
                }
                WidgetKind::MiniButton {
                    label,
                    enabled,
                    danger,
                } => {
                    let (fill, text_col, border) = if !enabled {
                        (COL_BG, COL_TEXT_MUTED, Some(COL_DIVIDER))
                    } else if *danger && hovered {
                        (COL_DANGER_HOVER, COL_DANGER_TEXT, Some(COL_DANGER))
                    } else if *danger {
                        (COL_SURFACE, COL_DANGER_TEXT, Some(COL_DIVIDER))
                    } else if hovered {
                        (COL_SURFACE_HOVER, COL_TEXT_PRIMARY, Some(COL_BORDER))
                    } else {
                        (COL_SURFACE, COL_TEXT_PRIMARY, Some(COL_DIVIDER))
                    };
                    draw_rounded_rect(mem_dc, widget.rect, st.sc(7), fill, border);
                    draw_text(
                        mem_dc,
                        label,
                        widget.rect,
                        font_small,
                        text_col,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                }
            }
        }

        let _ = BitBlt(screen_dc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);

        let _ = DeleteObject(HGDIOBJ(font_title.0));
        let _ = DeleteObject(HGDIOBJ(font_sub.0));
        let _ = DeleteObject(HGDIOBJ(font_section.0));
        let _ = DeleteObject(HGDIOBJ(font_body.0));
        let _ = DeleteObject(HGDIOBJ(font_small.0));
        let _ = SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
        let _ = DeleteDC(mem_dc);
    }
}

unsafe fn create_segoe_font(height: i32, weight: i32) -> HFONT {
    let face = to_wide_null("Segoe UI");
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            FF_SWISS.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    }
}

unsafe fn draw_rounded_rect(
    hdc: HDC,
    rc: RECT,
    radius: i32,
    fill: COLORREF,
    border: Option<COLORREF>,
) {
    unsafe {
        let brush: HBRUSH = CreateSolidBrush(fill);
        let pen = match border {
            Some(c) => CreatePen(PS_SOLID, 1, c),
            None => CreatePen(PS_NULL, 0, COLORREF(0)),
        };
        let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        let _ = SelectObject(hdc, old_b);
        let _ = SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

unsafe fn draw_circle(hdc: HDC, cx: i32, cy: i32, r: i32, fill: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_NULL, 0, COLORREF(0));
        let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = Ellipse(hdc, cx - r, cy - r, cx + r + 1, cy + r + 1);
        let _ = SelectObject(hdc, old_b);
        let _ = SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

unsafe fn draw_text(
    hdc: HDC,
    text: &str,
    mut rc: RECT,
    font: HFONT,
    color: COLORREF,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    unsafe {
        let old_f = SelectObject(hdc, HGDIOBJ(font.0));
        SetTextColor(hdc, color);
        let _ = DrawTextW(hdc, &mut wide, &mut rc, flags | DT_NOPREFIX);
        let _ = SelectObject(hdc, old_f);
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

// Keep ANTIALIASED_QUALITY referenced cleanly if needed in future custom glyph paths.
const _AA_FALLBACK: u32 = ANTIALIASED_QUALITY.0 as u32;
