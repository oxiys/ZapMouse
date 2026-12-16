use crate::controls::{inject_media_vk, lock_workstation, send_cancel_escape, sleep_workstation};
use crate::dpi::{enable_per_monitor_dpi_v2, query_screen_topology};
use crate::dragdrop::{
    EdgeDropPayload, EdgeDropStrip, WM_APP_EDGE_DRAG_CROSS, WM_APP_EDGE_DROP_FILES,
};
use crate::hotkeys::{LocalHotkeyAction, LocalHotkeyTracker};
use crate::inject::{
    ZAPMOUSE_INJECT_TAG, get_cursor_pos, inject_key, inject_mouse_button, inject_mouse_delta,
    inject_mouse_wheel, release_inputs, set_cursor_pos,
};
use crate::popup_menu::{PopupActionPayload, WM_APP_POPUP_ACTION};
use crate::tray::{
    PairDialogSubmission, TrayController, TrayMenuAction, TrayStatusSnapshot,
    WM_APP_PAIR_DIALOG_CLOSED, WM_APP_PAIR_DIALOG_SUBMIT, WM_APP_TRAY, open_path_in_shell,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use thiserror::Error;
use tracing::{info, warn};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, GetClipboardSequenceNumber, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_PAUSE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HHOOK, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
    LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_DISPLAYCHANGE,
    WM_INPUT, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_POWERBROADCAST, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_OVERLAPPED, XBUTTON1,
};
use windows::core::PCWSTR;
use zapmouse_core::{HotkeySettings, InputMode, PressedKey};
use zapmouse_protocol::{Edge, KeyFlags, MouseButton, ScreenTopology, WheelAxis};

const WM_APP_CMD: u32 = WM_APP + 1;
const WM_APP_RELEASE_LOCAL_MODS: u32 = WM_APP + 2;
const WM_APP_SYNC_DROP_STRIP: u32 = WM_APP + 3;
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;

#[derive(Debug, Error)]
pub enum Win32Error {
    #[error("failed to start Win32 engine thread: {0}")]
    Startup(String),
}

/// Events emitted lock-free from the real-time Win32 hook/RawInput/Tray/Clipboard thread toward `core`.
#[derive(Debug, Clone)]
pub enum Win32Event {
    RawMouseDelta {
        /// `Some((x, y))` when captured in `Local` mode; `None` when captured in `Sending` mode
        /// (prevents stale in-flight Sending deltas from spoofing `(0, 0)` on return to `Local`).
        cursor: Option<(i32, i32)>,
        dx: i32,
        dy: i32,
    },
    LocalMouseButton {
        button: MouseButton,
        pressed: bool,
    },
    LocalMouseWheel {
        axis: WheelAxis,
        delta: i16,
    },
    LocalKey {
        scancode: u16,
        vk_code: u16,
        flags: KeyFlags,
        pressed: bool,
    },
    EmergencyFailsafe,
    HotkeySwitchLocal,
    HotkeySwitchPeer(usize),
    HotkeyToggleLock,
    DisplayChanged(ScreenTopology),
    PowerSuspend,
    PowerResume,
    ClipboardChanged {
        seq: u32,
    },
    EdgeFilesTransferred {
        edge: Edge,
        normalized_pos: f32,
        paths: Vec<PathBuf>,
        switch_to_peer: bool,
    },
    LocalDragStateChanged(bool),
    TrayAction(TrayMenuAction),
}

/// Commands pushed from `core`/Tokio and executed immediately on the Win32 message-loop thread.
#[derive(Debug, Clone)]
pub enum Win32Command {
    SetAtomicMode(InputMode),
    ParkCursor { x: i32, y: i32 },
    UnparkCursor { x: i32, y: i32 },
    InjectMouseDelta { dx: i32, dy: i32 },
    InjectMouseButton { button: MouseButton, pressed: bool },
    InjectMouseWheel { axis: WheelAxis, delta: i16 },
    InjectKey {
        scancode: u16,
        vk_code: u16,
        flags: KeyFlags,
        pressed: bool,
    },
    InjectMediaKey(u16),
    ReleaseInputs {
        keys: Vec<PressedKey>,
        buttons: Vec<MouseButton>,
    },
    SetEdgeDropZone {
        enabled: bool,
        topology: ScreenTopology,
        edge: Edge,
    },
    SetDropStripVisible(bool),
    MarkClipboardSeq(u32),
    LockWorkstation,
    SleepWorkstation,
    UpdateTray(TrayStatusSnapshot),
    ShowBalloon { title: String, body: String },
    OpenPath(PathBuf),
    Shutdown,
}

/// Lock-free guard shared between the coordinator and `WH_MOUSE_LL`.
/// Prevents Windows' kernel Raw Input Thread (RIT) from committing a stale in-flight
/// `WM_MOUSEMOVE` pre-computed from the bottom-right park corner right as control returns to `Local`.
pub(crate) struct UnparkGuard {
    epoch: Instant,
    park_x: AtomicI32,
    park_y: AtomicI32,
    target_x: AtomicI32,
    target_y: AtomicI32,
    until_ms: AtomicU64,
}

impl UnparkGuard {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            park_x: AtomicI32::new(0),
            park_y: AtomicI32::new(0),
            target_x: AtomicI32::new(0),
            target_y: AtomicI32::new(0),
            until_ms: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        (self.epoch.elapsed().as_millis() as u64).saturating_add(1)
    }

    fn arm(&self, park: (i32, i32), target: (i32, i32), window_ms: u64) {
        let dist = (target.0 - park.0).abs().max((target.1 - park.1).abs());
        if dist <= 256 {
            self.disarm();
            return;
        }
        self.park_x.store(park.0, Ordering::Relaxed);
        self.park_y.store(park.1, Ordering::Relaxed);
        self.target_x.store(target.0, Ordering::Relaxed);
        self.target_y.store(target.1, Ordering::Relaxed);
        let until = self.now_ms().saturating_add(window_ms);
        self.until_ms.store(until, Ordering::Release);
    }

    fn disarm(&self) {
        self.until_ms.store(0, Ordering::Release);
    }

    /// Returns `Some((target_x, target_y))` when `pt` is a stale RIT event still near the park
    /// corner within the grace window, so `WH_MOUSE_LL` swallows it and re-asserts `(target_x, target_y)`.
    fn check_stale_park_move(&self, pt_x: i32, pt_y: i32) -> Option<(i32, i32)> {
        let until = self.until_ms.load(Ordering::Acquire);
        if until == 0 {
            return None;
        }
        if self.now_ms() > until {
            self.disarm();
            return None;
        }
        let px = self.park_x.load(Ordering::Relaxed);
        let py = self.park_y.load(Ordering::Relaxed);
        let tx = self.target_x.load(Ordering::Relaxed);
        let ty = self.target_y.load(Ordering::Relaxed);

        let dist_park = (pt_x - px).abs().max((pt_y - py).abs());
        let dist_target = (pt_x - tx).abs().max((pt_y - ty).abs());
        if dist_park <= 220 && dist_park < dist_target {
            Some((tx, ty))
        } else {
            self.disarm();
            None
        }
    }
}

#[derive(Clone)]
pub struct Win32CommandSender {
    tx: Sender<Win32Command>,
    hwnd_raw: isize,
    mode_atomic: Arc<AtomicU8>,
    last_applied_clip_seq: Arc<AtomicU32>,
    unpark_guard: Arc<UnparkGuard>,
}

impl Win32CommandSender {
    pub fn set_mode_immediate(&self, mode: InputMode) {
        if mode != InputMode::Local {
            self.unpark_guard.disarm();
        }
        self.mode_atomic.store(mode as u8, Ordering::Release);
    }

    pub fn arm_unpark_guard(&self, park: (i32, i32), target: (i32, i32)) {
        self.unpark_guard.arm(park, target, 120);
    }

    pub fn disarm_unpark_guard(&self) {
        self.unpark_guard.disarm();
    }

    pub fn mark_applied_clipboard_seq(&self, seq: u32) {
        self.last_applied_clip_seq.store(seq, Ordering::Release);
    }

    pub fn send(&self, cmd: Win32Command) {
        match cmd {
            Win32Command::SetAtomicMode(mode) => {
                self.mode_atomic.store(mode as u8, Ordering::Release);
                return;
            }
            Win32Command::MarkClipboardSeq(seq) => {
                self.last_applied_clip_seq.store(seq, Ordering::Release);
                return;
            }
            _ => {}
        }
        if self.tx.try_send(cmd).is_ok() {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_APP_CMD,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn query_cursor_pos(&self) -> (i32, i32) {
        get_cursor_pos()
    }
}

pub type EventCallback = Arc<dyn Fn(Win32Event) + Send + Sync>;

pub struct Win32Engine {
    pub commands: Win32CommandSender,
    pub initial_topology: ScreenTopology,
    join_handle: Option<JoinHandle<()>>,
}

impl Win32Engine {
    pub fn start(
        hotkeys: HotkeySettings,
        initial_tray: TrayStatusSnapshot,
        on_event: impl Fn(Win32Event) + Send + Sync + 'static,
    ) -> Result<Self, Win32Error> {
        let mode_atomic = Arc::new(AtomicU8::new(InputMode::Local as u8));
        let last_applied_clip_seq = Arc::new(AtomicU32::new(0));
        let unpark_guard = Arc::new(UnparkGuard::new());
        let (cmd_tx, cmd_rx) = bounded::<Win32Command>(4096);
        let (ready_tx, ready_rx) = bounded::<Result<(isize, ScreenTopology), String>>(1);
        let callback: EventCallback = Arc::new(on_event);

        let thread_mode = Arc::clone(&mode_atomic);
        let thread_clip_seq = Arc::clone(&last_applied_clip_seq);
        let thread_unpark_guard = Arc::clone(&unpark_guard);
        let join_handle = thread::Builder::new()
            .name("zapmouse-win32-input".to_string())
            .spawn(move || {
                run_win32_thread(
                    hotkeys,
                    initial_tray,
                    thread_mode,
                    thread_clip_seq,
                    thread_unpark_guard,
                    callback,
                    cmd_rx,
                    ready_tx,
                );
            })
            .map_err(|e| Win32Error::Startup(e.to_string()))?;

        let (hwnd_raw, initial_topology) = ready_rx
            .recv()
            .map_err(|e| Win32Error::Startup(format!("engine init channel closed: {e}")))?
            .map_err(Win32Error::Startup)?;

        Ok(Self {
            commands: Win32CommandSender {
                tx: cmd_tx,
                hwnd_raw,
                mode_atomic,
                last_applied_clip_seq,
                unpark_guard,
            },
            initial_topology,
            join_handle: Some(join_handle),
        })
    }

    pub fn shutdown(mut self) {
        self.commands.set_mode_immediate(InputMode::Local);
        self.commands.send(Win32Command::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

struct HighResTimerGuard;

impl HighResTimerGuard {
    fn enable_1ms() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

/// Immutable handles for the Win32 thread — NEVER mutably borrowed during the message loop,
/// making `BorrowMutError` reentrancy panics across Win32 hooks / modal menus impossible.
struct Win32SharedHandles {
    hwnd: HWND,
    mode_atomic: Arc<AtomicU8>,
    last_applied_clip_seq: Arc<AtomicU32>,
    unpark_guard: Arc<UnparkGuard>,
    lmb_drag_active: AtomicBool,
    on_event: EventCallback,
    cmd_rx: Receiver<Win32Command>,
    taskbar_created_msg: u32,
}

thread_local! {
    static TLS_SHARED: RefCell<Option<Win32SharedHandles>> = const { RefCell::new(None) };
    static TLS_HOTKEYS: RefCell<Option<LocalHotkeyTracker>> = const { RefCell::new(None) };
    static TLS_PENDING_MODS: RefCell<Vec<PressedKey>> = const { RefCell::new(Vec::new()) };
    static TLS_LAST_ABS_MOUSE: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static TLS_LMB_DOWN_POS: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static TLS_TRAY: RefCell<Option<TrayController>> = const { RefCell::new(None) };
    static TLS_PENDING_TRAY_SNAPSHOT: RefCell<Option<TrayStatusSnapshot>> = const { RefCell::new(None) };
    static TLS_PENDING_BALLOONS: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    static TLS_DROP_STRIP: RefCell<Option<EdgeDropStrip>> = const { RefCell::new(None) };
}

fn with_tray<R>(f: impl FnOnce(&mut TrayController) -> R) -> Option<R> {
    let mut tray = TLS_TRAY.with(|cell| cell.borrow_mut().take())?;
    let result = f(&mut tray);

    let pending_snapshot = TLS_PENDING_TRAY_SNAPSHOT.with(|cell| cell.borrow_mut().take());
    if let Some(snap) = pending_snapshot {
        tray.update(snap);
    }
    let pending_balloons = TLS_PENDING_BALLOONS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    for (title, body) in pending_balloons {
        tray.show_balloon(&title, &body);
    }

    TLS_TRAY.with(|cell| {
        *cell.borrow_mut() = Some(tray);
    });
    Some(result)
}

fn with_drop_strip<R>(f: impl FnOnce(&mut EdgeDropStrip) -> R) -> Option<R> {
    let mut strip = TLS_DROP_STRIP.with(|cell| cell.borrow_mut().take())?;
    let result = f(&mut strip);
    TLS_DROP_STRIP.with(|cell| {
        *cell.borrow_mut() = Some(strip);
    });
    Some(result)
}

fn emit_event(ev: Win32Event) {
    TLS_SHARED.with(|cell| {
        if let Some(shared) = cell.borrow().as_ref() {
            (shared.on_event)(ev);
        }
    });
}

fn run_win32_thread(
    hotkey_settings: HotkeySettings,
    initial_tray: TrayStatusSnapshot,
    mode_atomic: Arc<AtomicU8>,
    last_applied_clip_seq: Arc<AtomicU32>,
    unpark_guard: Arc<UnparkGuard>,
    on_event: EventCallback,
    cmd_rx: Receiver<Win32Command>,
    ready_tx: Sender<Result<(isize, ScreenTopology), String>>,
) {
    enable_per_monitor_dpi_v2();

    // Request 1 ms Windows system timer resolution (reduces OS scheduling & QUIC timer jitter from 15.6 ms -> <1 ms).
    let _timer_guard = HighResTimerGuard::enable_1ms();

    // Initialize OLE STA on the dedicated Win32 thread (required for RegisterDragDrop).
    let ole_ok = unsafe { OleInitialize(None).is_ok() };

    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }

    let topology = query_screen_topology();

    let init_res = unsafe { create_hidden_window() };
    let hwnd = match init_res {
        Ok(h) => h,
        Err(e) => {
            if ole_ok {
                unsafe { OleUninitialize() };
            }
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    if let Err(e) = unsafe { register_raw_mouse_input(hwnd) } {
        unsafe {
            let _ = DestroyWindow(hwnd);
            if ole_ok {
                OleUninitialize();
            }
        }
        let _ = ready_tx.send(Err(e));
        return;
    }

    // Register native Win32 clipboard format listener on this hidden top-level window.
    let clipboard_listener_ok = unsafe { AddClipboardFormatListener(hwnd).is_ok() };
    if !clipboard_listener_ok {
        warn!("AddClipboardFormatListener failed; clipboard sync notifications may be unavailable");
    }

    let taskbar_created_msg = unsafe {
        let name = to_wide_null("TaskbarCreated");
        RegisterWindowMessageW(PCWSTR(name.as_ptr()))
    };

    let tray = TrayController::new(hwnd, initial_tray.clone());
    let drop_strip = if ole_ok {
        EdgeDropStrip::new(hwnd, &topology, initial_tray.peer_edge)
    } else {
        warn!("OleInitialize failed; edge file drag-and-drop strip disabled");
        None
    };

    TLS_SHARED.with(|slot| {
        *slot.borrow_mut() = Some(Win32SharedHandles {
            hwnd,
            mode_atomic: Arc::clone(&mode_atomic),
            last_applied_clip_seq,
            unpark_guard,
            lmb_drag_active: AtomicBool::new(false),
            on_event,
            cmd_rx,
            taskbar_created_msg,
        });
    });
    TLS_HOTKEYS.with(|slot| {
        *slot.borrow_mut() = Some(LocalHotkeyTracker::from_settings(&hotkey_settings));
    });
    TLS_TRAY.with(|slot| {
        *slot.borrow_mut() = Some(tray);
    });
    TLS_DROP_STRIP.with(|slot| {
        *slot.borrow_mut() = drop_strip;
    });

    let hooks = unsafe { install_hooks() };
    let (mouse_hook, kb_hook) = match hooks {
        Ok(pair) => pair,
        Err(e) => {
            clear_tls();
            unsafe {
                if clipboard_listener_ok {
                    let _ = RemoveClipboardFormatListener(hwnd);
                }
                let _ = DestroyWindow(hwnd);
                if ole_ok {
                    OleUninitialize();
                }
            }
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    info!(
        "Win32 input thread ready: {} monitor(s), virtual desktop ({}, {})..({}, {}), clipboard={}, ole_dragdrop={}",
        topology.monitors.len(),
        topology.virtual_left,
        topology.virtual_top,
        topology.virtual_right,
        topology.virtual_bottom,
        clipboard_listener_ok,
        ole_ok
    );

    let _ = ready_tx.send(Ok((hwnd.0 as isize, topology)));

    // Blocking Win32 message loop: 0% idle CPU, instant wake on WM_INPUT, hooks, clipboard, OLE, and WM_APP_CMD.
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        mode_atomic.store(InputMode::Local as u8, Ordering::Release);
        let _ = UnhookWindowsHookEx(mouse_hook);
        let _ = UnhookWindowsHookEx(kb_hook);
        if clipboard_listener_ok {
            let _ = RemoveClipboardFormatListener(hwnd);
        }
        clear_tls();
        let _ = DestroyWindow(hwnd);
        if ole_ok {
            OleUninitialize();
        }
    }
    info!("Win32 input thread stopped cleanly");
}

fn clear_tls() {
    TLS_DROP_STRIP.with(|slot| {
        *slot.borrow_mut() = None;
    });
    TLS_TRAY.with(|slot| {
        *slot.borrow_mut() = None;
    });
    TLS_HOTKEYS.with(|slot| {
        *slot.borrow_mut() = None;
    });
    TLS_PENDING_MODS.with(|slot| {
        slot.borrow_mut().clear();
    });
    TLS_PENDING_TRAY_SNAPSHOT.with(|slot| {
        *slot.borrow_mut() = None;
    });
    TLS_PENDING_BALLOONS.with(|slot| {
        slot.borrow_mut().clear();
    });
    TLS_SHARED.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

unsafe fn create_hidden_window() -> Result<HWND, String> {
    let class_name = to_wide_null("ZapMouseHiddenEngineWindow");
    let hinstance = unsafe {
        HINSTANCE(
            GetModuleHandleW(None)
                .map_err(|e| format!("GetModuleHandleW failed: {e}"))?
                .0,
        )
    };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(engine_wndproc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .map_err(|e| format!("CreateWindowExW failed: {e}"))
    }
}

unsafe fn register_raw_mouse_input(hwnd: HWND) -> Result<(), String> {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    }];
    unsafe {
        RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32)
            .map_err(|e| format!("RegisterRawInputDevices failed: {e}"))
    }
}

unsafe fn install_hooks() -> Result<(HHOOK, HHOOK), String> {
    let hmod = unsafe {
        HINSTANCE(
            GetModuleHandleW(None)
                .map_err(|e| format!("GetModuleHandleW failed: {e}"))?
                .0,
        )
    };
    let mouse = unsafe {
        SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), Some(hmod), 0)
            .map_err(|e| format!("SetWindowsHookExW(WH_MOUSE_LL) failed: {e}"))?
    };
    let kb = match unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), Some(hmod), 0)
    } {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                let _ = UnhookWindowsHookEx(mouse);
            }
            return Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"));
        }
    };
    Ok((mouse, kb))
}

unsafe extern "system" fn low_level_mouse_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode < 0 {
        return unsafe { CallNextHookEx(None, ncode, wparam, lparam) };
    }

    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };

    // Strictly filter ALL injected events so injected moves/clicks never loop or self-trigger.
    if (info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0
        || info.dwExtraInfo == ZAPMOUSE_INJECT_TAG
    {
        return unsafe { CallNextHookEx(None, ncode, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    let should_swallow = TLS_SHARED.with(|cell| {
        let borrow = cell.borrow();
        let Some(shared) = borrow.as_ref() else {
            return false;
        };

        let mode = InputMode::from_u8(shared.mode_atomic.load(Ordering::Acquire));
        if mode != InputMode::Sending {
            // Track genuine local LMB drags (>10px travel) so the invisible OLE EdgeDropStrip
            // activates ONLY mid-drag and stays hidden during normal clicks/scrolling!
            if mode == InputMode::Local {
                match msg {
                    WM_LBUTTONDOWN => {
                        TLS_LMB_DOWN_POS.set(Some((info.pt.x, info.pt.y)));
                    }
                    WM_MOUSEMOVE => {
                        if let Some((tx, ty)) =
                            shared.unpark_guard.check_stale_park_move(info.pt.x, info.pt.y)
                        {
                            set_cursor_pos(tx, ty);
                            return true;
                        }
                        if !shared.lmb_drag_active.load(Ordering::Relaxed) {
                            if let Some((dx0, dy0)) = TLS_LMB_DOWN_POS.get() {
                                if (info.pt.x - dx0).abs() + (info.pt.y - dy0).abs() >= 10 {
                                    shared.lmb_drag_active.store(true, Ordering::Release);
                                    (shared.on_event)(Win32Event::LocalDragStateChanged(true));
                                    unsafe {
                                        let _ = PostMessageW(
                                            Some(shared.hwnd),
                                            WM_APP_SYNC_DROP_STRIP,
                                            WPARAM(1),
                                            LPARAM(0),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    WM_LBUTTONUP => {
                        TLS_LMB_DOWN_POS.set(None);
                        if shared.lmb_drag_active.swap(false, Ordering::AcqRel) {
                            (shared.on_event)(Win32Event::LocalDragStateChanged(false));
                            unsafe {
                                let _ = PostMessageW(
                                    Some(shared.hwnd),
                                    WM_APP_SYNC_DROP_STRIP,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            return false;
        }

        // In Sending mode: clear any residual local drag state, capture buttons & wheel here,
        // let WM_INPUT supply pure hardware deltas, and block 100% of mouse events from local Windows!
        if shared.lmb_drag_active.swap(false, Ordering::AcqRel) {
            TLS_LMB_DOWN_POS.set(None);
            unsafe {
                let _ = PostMessageW(
                    Some(shared.hwnd),
                    WM_APP_SYNC_DROP_STRIP,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        match msg {
            WM_LBUTTONDOWN => {
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button: MouseButton::Left,
                    pressed: true,
                });
            }
            WM_LBUTTONUP => {
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button: MouseButton::Left,
                    pressed: false,
                });
            }
            WM_RBUTTONDOWN => {
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button: MouseButton::Right,
                    pressed: true,
                });
            }
            WM_RBUTTONUP => {
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button: MouseButton::Right,
                    pressed: false,
                });
            }
            WM_MBUTTONDOWN => {
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button: MouseButton::Middle,
                    pressed: true,
                });
            }
            WM_MBUTTONUP => {
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button: MouseButton::Middle,
                    pressed: false,
                });
            }
            WM_XBUTTONDOWN => {
                let xbtn = ((info.mouseData >> 16) & 0xFFFF) as u16;
                let button = if xbtn == XBUTTON1 {
                    MouseButton::X1
                } else {
                    MouseButton::X2
                };
                (shared.on_event)(Win32Event::LocalMouseButton { button, pressed: true });
            }
            WM_XBUTTONUP => {
                let xbtn = ((info.mouseData >> 16) & 0xFFFF) as u16;
                let button = if xbtn == XBUTTON1 {
                    MouseButton::X1
                } else {
                    MouseButton::X2
                };
                (shared.on_event)(Win32Event::LocalMouseButton {
                    button,
                    pressed: false,
                });
            }
            WM_MOUSEWHEEL => {
                let delta = ((info.mouseData >> 16) & 0xFFFF) as u16 as i16;
                (shared.on_event)(Win32Event::LocalMouseWheel {
                    axis: WheelAxis::Vertical,
                    delta,
                });
            }
            WM_MOUSEHWHEEL => {
                let delta = ((info.mouseData >> 16) & 0xFFFF) as u16 as i16;
                (shared.on_event)(Win32Event::LocalMouseWheel {
                    axis: WheelAxis::Horizontal,
                    delta,
                });
            }
            _ => {}
        }

        true
    });

    if should_swallow {
        LRESULT(1)
    } else {
        unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode < 0 {
        return unsafe { CallNextHookEx(None, ncode, wparam, lparam) };
    }

    let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

    // Strictly filter ALL injected keyboard events (LLKHF_INJECTED / LLKHF_LOWER_IL_INJECTED / magic tag).
    if (kb.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0)) != 0
        || kb.dwExtraInfo == ZAPMOUSE_INJECT_TAG
    {
        return unsafe { CallNextHookEx(None, ncode, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let vk_code = kb.vkCode as u16;
    let extended_e0 = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
    let is_pause = vk_code == VK_PAUSE.0;
    let scancode = if is_pause {
        0x45
    } else {
        (kb.scanCode & 0xFF) as u16
    };

    let mut flags = KeyFlags::NONE;
    if extended_e0 && !is_pause {
        flags = flags.with(KeyFlags::EXTENDED_E0);
    }
    if is_pause {
        flags = flags.with(KeyFlags::EXTENDED_E1_PAUSE);
    }
    if (kb.flags.0 & LLKHF_ALTDOWN.0) != 0 {
        flags = flags.with(KeyFlags::ALT_DOWN);
    }

    let hotkey_result: Option<(Option<LocalHotkeyAction>, Vec<PressedKey>)> =
        TLS_HOTKEYS.with(|cell| {
            let Ok(mut borrow) = cell.try_borrow_mut() else {
                return None;
            };
            let tracker = borrow.as_mut()?;
            tracker.mods.update(vk_code, scancode, extended_e0, pressed);

            if !pressed && tracker.consume_suppressed_up(scancode, extended_e0) {
                return Some((None, Vec::new()));
            }

            if pressed {
                if let Some(action) = tracker.check_keydown(vk_code) {
                    tracker.mark_suppressed(scancode, extended_e0);
                    let held_mods = if matches!(action, LocalHotkeyAction::SwitchPeer(_)) {
                        let mods = tracker.mods.held_modifier_keys();
                        for m in &mods {
                            tracker.mark_suppressed(m.scancode, m.flags.is_extended_e0());
                        }
                        mods
                    } else {
                        Vec::new()
                    };
                    return Some((Some(action), held_mods));
                }
            }
            None
        });

    if let Some((action, held_mods)) = hotkey_result {
        if let Some(act) = action {
            TLS_SHARED.with(|cell| {
                if let Some(shared) = cell.borrow().as_ref() {
                    match act {
                        LocalHotkeyAction::EmergencyFailsafe => {
                            shared
                                .mode_atomic
                                .store(InputMode::Local as u8, Ordering::Release);
                            (shared.on_event)(Win32Event::EmergencyFailsafe);
                        }
                        LocalHotkeyAction::SwitchLocal => {
                            (shared.on_event)(Win32Event::HotkeySwitchLocal);
                        }
                        LocalHotkeyAction::SwitchPeer(idx) => {
                            if !held_mods.is_empty() {
                                TLS_PENDING_MODS.with(|m| m.borrow_mut().extend(held_mods));
                                unsafe {
                                    let _ = PostMessageW(
                                        Some(shared.hwnd),
                                        WM_APP_RELEASE_LOCAL_MODS,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                            (shared.on_event)(Win32Event::HotkeySwitchPeer(idx));
                        }
                        LocalHotkeyAction::ToggleLock => {
                            (shared.on_event)(Win32Event::HotkeyToggleLock);
                        }
                    }
                }
            });
        }
        return LRESULT(1);
    }

    let should_swallow = TLS_SHARED.with(|cell| {
        let borrow = cell.borrow();
        let Some(shared) = borrow.as_ref() else {
            return false;
        };
        let mode = InputMode::from_u8(shared.mode_atomic.load(Ordering::Acquire));
        if mode == InputMode::Sending {
            (shared.on_event)(Win32Event::LocalKey {
                scancode,
                vk_code,
                flags,
                pressed,
            });
            true
        } else {
            false
        }
    });

    if should_swallow {
        LRESULT(1)
    } else {
        unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
    }
}

unsafe extern "system" fn engine_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_INPUT => {
            handle_raw_input(lparam);
            LRESULT(0)
        }
        WM_APP_CMD => {
            drain_commands();
            LRESULT(0)
        }
        WM_APP_RELEASE_LOCAL_MODS => {
            let keys = TLS_PENDING_MODS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
            if !keys.is_empty() {
                release_inputs(&keys, &[]);
            }
            LRESULT(0)
        }
        WM_APP_SYNC_DROP_STRIP => {
            let want_show = wparam.0 != 0;
            let _ = with_drop_strip(|strip| strip.set_visible(want_show));
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            // Ultra-fast non-blocking sequence check on the Win32 hook thread; actual clipboard
            // reading + PNG encoding + file hashing run off-thread in Tokio!
            let seq = unsafe { GetClipboardSequenceNumber() };
            let is_own = TLS_SHARED.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .is_some_and(|s| s.last_applied_clip_seq.load(Ordering::Acquire) == seq)
            });
            if !is_own {
                emit_event(Win32Event::ClipboardChanged { seq });
            }
            LRESULT(0)
        }
        WM_APP_EDGE_DROP_FILES | WM_APP_EDGE_DRAG_CROSS => {
            let ptr = lparam.0 as *mut EdgeDropPayload;
            if !ptr.is_null() {
                let payload = unsafe { Box::from_raw(ptr) };
                TLS_LMB_DOWN_POS.set(None);
                TLS_SHARED.with(|cell| {
                    if let Some(shared) = cell.borrow().as_ref() {
                        shared.lmb_drag_active.store(false, Ordering::Release);
                    }
                });
                let _ = with_drop_strip(|strip| strip.set_visible(false));

                if msg == WM_APP_EDGE_DRAG_CROSS {
                    // Cancel local Explorer OLE drag cleanly without altering source files.
                    send_cancel_escape();
                }

                emit_event(Win32Event::EdgeFilesTransferred {
                    edge: payload.edge,
                    normalized_pos: payload.normalized_pos,
                    paths: payload.paths,
                    switch_to_peer: true,
                });
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            let topo = query_screen_topology();
            emit_event(Win32Event::DisplayChanged(topo));
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let event_type = wparam.0 as u32;
            match event_type {
                PBT_APMSUSPEND => {
                    TLS_SHARED.with(|cell| {
                        if let Some(shared) = cell.borrow().as_ref() {
                            shared
                                .mode_atomic
                                .store(InputMode::Local as u8, Ordering::Release);
                        }
                    });
                    TLS_HOTKEYS.with(|cell| {
                        if let Some(hk) = cell.borrow_mut().as_mut() {
                            hk.reset_modifiers();
                        }
                    });
                    emit_event(Win32Event::PowerSuspend);
                }
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    TLS_HOTKEYS.with(|cell| {
                        if let Some(hk) = cell.borrow_mut().as_mut() {
                            hk.reset_modifiers();
                        }
                    });
                    emit_event(Win32Event::PowerResume);
                }
                _ => {}
            }
            LRESULT(1)
        }
        WM_APP_TRAY => {
            let mouse_msg = (lparam.0 & 0xFFFF) as u32;
            if mouse_msg == WM_RBUTTONUP || mouse_msg == WM_LBUTTONUP || mouse_msg == WM_LBUTTONDBLCLK {
                let _ = with_tray(|tray| tray.show_fluent_popup());
            }
            LRESULT(0)
        }
        WM_APP_POPUP_ACTION => {
            let ptr = lparam.0 as *mut PopupActionPayload;
            if !ptr.is_null() {
                let payload = unsafe { Box::from_raw(ptr) };
                match payload.action {
                    TrayMenuAction::OpenPairJoinDialog => {
                        let _ = with_tray(|tray| tray.open_pair_join_dialog());
                    }
                    other => emit_event(Win32Event::TrayAction(other)),
                }
            }
            LRESULT(0)
        }
        WM_APP_PAIR_DIALOG_SUBMIT => {
            let ptr = lparam.0 as *mut PairDialogSubmission;
            if !ptr.is_null() {
                let sub = unsafe { Box::from_raw(ptr) };
                emit_event(Win32Event::TrayAction(TrayMenuAction::SubmitPairJoin {
                    pin: sub.pin,
                    target_addr: sub.target_addr,
                }));
            }
            LRESULT(0)
        }
        WM_APP_PAIR_DIALOG_CLOSED => {
            let _ = with_tray(|tray| tray.clear_pair_dialog_handle());
            LRESULT(0)
        }
        other => {
            let is_taskbar_created = TLS_SHARED.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .is_some_and(|s| s.taskbar_created_msg != 0 && other == s.taskbar_created_msg)
            });
            if is_taskbar_created {
                warn!("Explorer restarted; recreating ZapMouse tray icon");
                let _ = with_tray(|tray| tray.add_icon());
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }
}

fn handle_raw_input(lparam: LPARAM) {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let written = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            Some((&mut raw as *mut RAWINPUT).cast()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if written == u32::MAX || written == 0 {
        return;
    }
    if raw.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }
    if raw.header.hDevice.is_invalid() {
        return;
    }

    let mouse = unsafe { raw.data.mouse };
    let is_absolute = (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) != 0;

    let (dx, dy) = if !is_absolute {
        (mouse.lLastX, mouse.lLastY)
    } else {
        let cur = (mouse.lLastX, mouse.lLastY);
        let prev = TLS_LAST_ABS_MOUSE.replace(Some(cur));
        match prev {
            Some((px, py)) => ((cur.0 - px) / 32, (cur.1 - py) / 32),
            None => (0, 0),
        }
    };

    if dx == 0 && dy == 0 {
        return;
    }

    let mode = TLS_SHARED.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|s| InputMode::from_u8(s.mode_atomic.load(Ordering::Acquire)))
    });
    match mode {
        Some(InputMode::Sending) => {
            emit_event(Win32Event::RawMouseDelta {
                cursor: None,
                dx,
                dy,
            });
        }
        Some(InputMode::Local) => {
            let (cursor_x, cursor_y) = get_cursor_pos();
            emit_event(Win32Event::RawMouseDelta {
                cursor: Some((cursor_x, cursor_y)),
                dx,
                dy,
            });
        }
        _ => {}
    }
}

fn drain_commands() {
    let mut batch: Vec<Win32Command> = Vec::new();
    TLS_SHARED.with(|cell| {
        if let Some(shared) = cell.borrow().as_ref() {
            while let Ok(cmd) = shared.cmd_rx.try_recv() {
                batch.push(cmd);
            }
        }
    });

    for cmd in batch {
        match cmd {
            Win32Command::SetAtomicMode(mode) => {
                TLS_SHARED.with(|cell| {
                    if let Some(shared) = cell.borrow().as_ref() {
                        shared.mode_atomic.store(mode as u8, Ordering::Release);
                        if mode == InputMode::Sending {
                            shared.lmb_drag_active.store(false, Ordering::Release);
                        }
                    }
                });
                if mode == InputMode::Sending {
                    let _ = with_drop_strip(|strip| strip.set_visible(false));
                }
            }
            Win32Command::ParkCursor { x, y } | Win32Command::UnparkCursor { x, y } => {
                set_cursor_pos(x, y);
            }
            Win32Command::InjectMouseDelta { dx, dy } => {
                inject_mouse_delta(dx, dy);
            }
            Win32Command::InjectMouseButton { button, pressed } => {
                inject_mouse_button(button, pressed);
            }
            Win32Command::InjectMouseWheel { axis, delta } => {
                inject_mouse_wheel(axis, delta);
            }
            Win32Command::InjectKey {
                scancode,
                vk_code,
                flags,
                pressed,
            } => {
                inject_key(scancode, vk_code, flags, pressed);
            }
            Win32Command::InjectMediaKey(vk_code) => {
                inject_media_vk(vk_code);
            }
            Win32Command::ReleaseInputs { keys, buttons } => {
                release_inputs(&keys, &buttons);
            }
            Win32Command::SetEdgeDropZone {
                enabled,
                topology,
                edge,
            } => {
                let _ = with_drop_strip(|strip| strip.configure(enabled, &topology, edge));
            }
            Win32Command::SetDropStripVisible(show) => {
                let _ = with_drop_strip(|strip| strip.set_visible(show));
            }
            Win32Command::MarkClipboardSeq(seq) => {
                TLS_SHARED.with(|cell| {
                    if let Some(shared) = cell.borrow().as_ref() {
                        shared.last_applied_clip_seq.store(seq, Ordering::Release);
                    }
                });
            }
            Win32Command::LockWorkstation => {
                lock_workstation();
            }
            Win32Command::SleepWorkstation => {
                sleep_workstation();
            }
            Win32Command::UpdateTray(snapshot) => {
                if with_tray(|tray| tray.update(snapshot.clone())).is_none() {
                    TLS_PENDING_TRAY_SNAPSHOT.with(|cell| {
                        *cell.borrow_mut() = Some(snapshot);
                    });
                }
            }
            Win32Command::ShowBalloon { title, body } => {
                if with_tray(|tray| tray.show_balloon(&title, &body)).is_none() {
                    TLS_PENDING_BALLOONS.with(|cell| {
                        cell.borrow_mut().push((title, body));
                    });
                }
            }
            Win32Command::OpenPath(path) => {
                open_path_in_shell(&path);
            }
            Win32Command::Shutdown => {
                TLS_SHARED.with(|cell| {
                    if let Some(shared) = cell.borrow().as_ref() {
                        shared
                            .mode_atomic
                            .store(InputMode::Local as u8, Ordering::Release);
                    }
                });
                unsafe {
                    PostQuitMessage(0);
                }
                return;
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::UnparkGuard;

    #[test]
    fn unpark_guard_swallows_stale_bottom_right_rit_packet_and_disarms_once_synced() {
        let guard = UnparkGuard::new();
        guard.arm((1919, 1079), (8, 540), 120);

        // Stale in-flight RIT move computed from the bottom-right park corner is caught.
        assert_eq!(guard.check_stale_park_move(1919, 1079), Some((8, 540)));
        assert_eq!(guard.check_stale_park_move(1905, 1070), Some((8, 540)));

        // Once RIT syncs to the left-edge target, guard passes through and disarms itself.
        assert_eq!(guard.check_stale_park_move(18, 542), None);
        assert_eq!(guard.check_stale_park_move(1919, 1079), None);
    }

    #[test]
    fn unpark_guard_does_not_arm_when_target_is_already_near_park_corner() {
        let guard = UnparkGuard::new();
        guard.arm((1919, 1079), (1911, 1000), 120);
        assert_eq!(guard.check_stale_park_move(1919, 1079), None);
    }
}
