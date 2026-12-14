use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tracing::{debug, warn};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINTL, WPARAM};
use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::HDROP;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, LWA_ALPHA, PostMessageW,
    RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SetLayeredWindowAttributes,
    SetWindowPos, ShowWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use windows_core::{ComObject, ComObjectInner, PCWSTR, Ref, implement};
use zapmouse_clipboard::extract_hdrop_paths;
use zapmouse_protocol::{Edge, ScreenTopology};

pub const WM_APP_EDGE_DROP_FILES: u32 =
    windows::Win32::UI::WindowsAndMessaging::WM_APP + 30;
pub const WM_APP_EDGE_DRAG_CROSS: u32 =
    windows::Win32::UI::WindowsAndMessaging::WM_APP + 31;

pub struct EdgeDropPayload {
    pub edge: Edge,
    pub normalized_pos: f32,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub struct StripBounds {
    pub edge: Edge,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub outer_pixel: i32,
    pub span_start: i32,
    pub span_end: i32,
}

impl StripBounds {
    /// Computes a 14-pixel-wide invisible border strip along `edge` of the virtual desktop
    /// so OLE `IDropTarget::DragEnter` intercepts dragged files reliably before the outer pixel.
    pub fn from_topology(topo: &ScreenTopology, edge: Edge) -> Self {
        const STRIP_THICKNESS: i32 = 14;
        let vw = (topo.virtual_right - topo.virtual_left).max(16);
        let vh = (topo.virtual_bottom - topo.virtual_top).max(16);

        match edge {
            Edge::Left => Self {
                edge,
                x: topo.virtual_left,
                y: topo.virtual_top,
                width: STRIP_THICKNESS,
                height: vh,
                outer_pixel: topo.virtual_left,
                span_start: topo.virtual_top,
                span_end: topo.virtual_bottom,
            },
            Edge::Right => Self {
                edge,
                x: topo.virtual_right.saturating_sub(STRIP_THICKNESS),
                y: topo.virtual_top,
                width: STRIP_THICKNESS,
                height: vh,
                outer_pixel: topo.virtual_right.saturating_sub(1),
                span_start: topo.virtual_top,
                span_end: topo.virtual_bottom,
            },
            Edge::Top => Self {
                edge,
                x: topo.virtual_left,
                y: topo.virtual_top,
                width: vw,
                height: STRIP_THICKNESS,
                outer_pixel: topo.virtual_top,
                span_start: topo.virtual_left,
                span_end: topo.virtual_right,
            },
            Edge::Bottom => Self {
                edge,
                x: topo.virtual_left,
                y: topo.virtual_bottom.saturating_sub(STRIP_THICKNESS),
                width: vw,
                height: STRIP_THICKNESS,
                outer_pixel: topo.virtual_bottom.saturating_sub(1),
                span_start: topo.virtual_left,
                span_end: topo.virtual_right,
            },
        }
    }

    fn is_at_outer_border(&self, pt: &POINTL) -> bool {
        match self.edge {
            Edge::Left => pt.x <= self.outer_pixel + 2,
            Edge::Right => pt.x >= self.outer_pixel - 2,
            Edge::Top => pt.y <= self.outer_pixel + 2,
            Edge::Bottom => pt.y >= self.outer_pixel - 2,
        }
    }

    fn normalized_pos(&self, pt: &POINTL) -> f32 {
        let span = (self.span_end - self.span_start).max(1) as f32;
        let coord = if self.edge.is_vertical_border() {
            pt.y
        } else {
            pt.x
        };
        ((coord - self.span_start) as f32 / span).clamp(0.0, 1.0)
    }
}

#[implement(IDropTarget)]
struct EdgeDropTarget {
    owner_hwnd_raw: isize,
    bounds: Mutex<StripBounds>,
    captured_paths: Mutex<Vec<PathBuf>>,
    outer_push_frames: AtomicU32,
    already_triggered: AtomicBool,
}

impl EdgeDropTarget {
    fn owner_hwnd(&self) -> HWND {
        HWND(self.owner_hwnd_raw as *mut _)
    }

    fn extract_files(data_obj: &Ref<IDataObject>) -> Vec<PathBuf> {
        let Ok(obj) = data_obj.ok() else {
            return Vec::new();
        };
        let fmt = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        unsafe {
            let Ok(mut medium) = obj.GetData(&fmt) else {
                return Vec::new();
            };
            let hglobal = medium.u.hGlobal;
            let paths = if !hglobal.0.is_null() {
                extract_hdrop_paths(HDROP(hglobal.0))
            } else {
                Vec::new()
            };
            ReleaseStgMedium(&mut medium);
            paths
        }
    }
}

impl IDropTarget_Impl for EdgeDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let paths = EdgeDropTarget::extract_files(&pdataobj);
        let has_files = !paths.is_empty();
        if let Ok(mut guard) = self.captured_paths.lock() {
            *guard = paths;
        }
        self.outer_push_frames.store(0, Ordering::Relaxed);
        self.already_triggered.store(false, Ordering::Relaxed);
        if !pdweffect.is_null() {
            unsafe {
                *pdweffect = if has_files {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let has_files = self
            .captured_paths
            .lock()
            .map(|g| !g.is_empty())
            .unwrap_or(false);
        if !pdweffect.is_null() {
            unsafe {
                *pdweffect = if has_files {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }

        // If user pushes files all the way to the outermost border pixel, transfer & cross immediately!
        if has_files && !self.already_triggered.load(Ordering::Acquire) {
            let b = self
                .bounds
                .lock()
                .map(|g| *g)
                .unwrap_or(StripBounds {
                    edge: Edge::Right,
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8,
                    outer_pixel: 0,
                    span_start: 0,
                    span_end: 1,
                });
            if b.is_at_outer_border(pt) {
                let count = self.outer_push_frames.fetch_add(1, Ordering::Relaxed) + 1;
                if count >= 1 && !self.already_triggered.swap(true, Ordering::AcqRel) {
                    let paths = self
                        .captured_paths
                        .lock()
                        .map(|mut g| std::mem::take(&mut *g))
                        .unwrap_or_default();
                    if !paths.is_empty() {
                        let payload = Box::new(EdgeDropPayload {
                            edge: b.edge,
                            normalized_pos: b.normalized_pos(pt),
                            paths,
                        });
                        unsafe {
                            let _ = PostMessageW(
                                Some(self.owner_hwnd()),
                                WM_APP_EDGE_DRAG_CROSS,
                                WPARAM(0),
                                LPARAM(Box::into_raw(payload) as isize),
                            );
                        }
                    }
                }
            } else {
                self.outer_push_frames.store(0, Ordering::Relaxed);
            }
        }

        Ok(())
    }

    fn DragLeave(&self) -> windows_core::Result<()> {
        if let Ok(mut g) = self.captured_paths.lock() {
            g.clear();
        }
        self.outer_push_frames.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let mut paths = EdgeDropTarget::extract_files(&pdataobj);
        if paths.is_empty() {
            paths = self
                .captured_paths
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
        } else if let Ok(mut g) = self.captured_paths.lock() {
            g.clear();
        }
        let has_files = !paths.is_empty();
        if !pdweffect.is_null() {
            unsafe {
                *pdweffect = if has_files {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        if has_files && !self.already_triggered.swap(true, Ordering::AcqRel) {
            let b = self
                .bounds
                .lock()
                .map(|g| *g)
                .unwrap_or(StripBounds {
                    edge: Edge::Right,
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8,
                    outer_pixel: 0,
                    span_start: 0,
                    span_end: 1,
                });
            let payload = Box::new(EdgeDropPayload {
                edge: b.edge,
                normalized_pos: b.normalized_pos(pt),
                paths,
            });
            unsafe {
                let _ = PostMessageW(
                    Some(self.owner_hwnd()),
                    WM_APP_EDGE_DROP_FILES,
                    WPARAM(0),
                    LPARAM(Box::into_raw(payload) as isize),
                );
            }
        }
        Ok(())
    }
}

/// Manages an invisible 8px OLE `IDropTarget` edge strip window that activates ONLY while
/// dragging with the Left Mouse Button held down, intercepting real Explorer file drags cleanly.
pub struct EdgeDropStrip {
    hwnd: HWND,
    target_impl: ComObject<EdgeDropTarget>,
    enabled: bool,
    visible: bool,
    bounds: StripBounds,
}

impl EdgeDropStrip {
    pub fn new(owner_hwnd: HWND, topo: &ScreenTopology, edge: Edge) -> Option<Self> {
        let class_name = to_wide_null("ZapMouseEdgeDropStrip");
        let hinstance = unsafe { HINSTANCE(GetModuleHandleW(None).ok()?.0) };

        let wc = WNDCLASSW {
            lpfnWndProc: Some(strip_wndproc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        let bounds = StripBounds::from_topology(topo, edge);
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                None,
                None,
                Some(hinstance),
                None,
            )
            .ok()?
        };

        // 1/255 alpha: visually invisible to the user, yet hit-testable by Windows OLE DoDragDrop!
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
        }

        let target_impl = EdgeDropTarget {
            owner_hwnd_raw: owner_hwnd.0 as isize,
            bounds: Mutex::new(bounds),
            captured_paths: Mutex::new(Vec::new()),
            outer_push_frames: AtomicU32::new(0),
            already_triggered: AtomicBool::new(false),
        }
        .into_object();

        let drop_target: IDropTarget = target_impl.to_interface();
        if let Err(e) = unsafe { RegisterDragDrop(hwnd, &drop_target) } {
            warn!("RegisterDragDrop failed on edge strip: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return None;
        }

        debug!("OLE EdgeDropStrip registered on {:?}", edge);
        Some(Self {
            hwnd,
            target_impl,
            enabled: false,
            visible: false,
            bounds,
        })
    }

    pub fn configure(&mut self, enabled: bool, topo: &ScreenTopology, edge: Edge) {
        self.enabled = enabled;
        self.bounds = StripBounds::from_topology(topo, edge);
        if let Ok(mut g) = self.target_impl.bounds.lock() {
            *g = self.bounds;
        }
        if !enabled {
            self.set_visible(false);
        } else if self.visible {
            self.apply_position();
        }
    }

    pub fn set_visible(&mut self, show: bool) {
        let want_show = show && self.enabled;
        if want_show == self.visible {
            return;
        }
        self.visible = want_show;
        unsafe {
            if want_show {
                self.apply_position();
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    fn apply_position(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                self.bounds.x,
                self.bounds.y,
                self.bounds.width,
                self.bounds.height,
                SWP_NOACTIVATE,
            );
        }
    }
}

impl Drop for EdgeDropStrip {
    fn drop(&mut self) {
        unsafe {
            let _ = RevokeDragDrop(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn strip_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}
