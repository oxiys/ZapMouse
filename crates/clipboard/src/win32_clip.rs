use crate::dib::{DibError, dib_to_png, png_to_dib};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};
use thiserror::Error;
use tracing::debug;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::core::{BOOL, PCWSTR};
use zapmouse_protocol::ClipboardBundle;

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("unable to open Windows clipboard after retries")]
    OpenFailed,
    #[error("Windows clipboard API error: {0}")]
    Win32(String),
    #[error("DIB/PNG conversion error: {0}")]
    Dib(#[from] DibError),
}

#[derive(Debug, Clone)]
pub enum LocalClipboardContent {
    Bundle {
        utf8_text: Option<String>,
        html_format: Option<Vec<u8>>,
        png_image: Option<Vec<u8>>,
        content_hash: [u8; 32],
    },
    Files {
        paths: Vec<PathBuf>,
        content_hash: [u8; 32],
    },
    Empty,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn cf_html_format() -> u32 {
    let name = to_wide_null("HTML Format");
    unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) }
}

fn cf_png_format() -> u32 {
    let name = to_wide_null("PNG");
    unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) }
}

pub fn clipboard_sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open_with_retries() -> Result<Self, ClipboardError> {
        for attempt in 0..8 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(12 * (attempt + 1)));
        }
        Err(ClipboardError::OpenFailed)
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Extracts all file/folder paths from a Win32 `HDROP` handle (used for both `CF_HDROP`
/// clipboard reads and OLE `IDropTarget` drag-and-drop).
pub fn extract_hdrop_paths(hdrop: HDROP) -> Vec<PathBuf> {
    unsafe {
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let written = DragQueryFileW(hdrop, i, Some(&mut buf));
            if written > 0 {
                let s = String::from_utf16_lossy(&buf[..written as usize]);
                if !s.is_empty() {
                    paths.push(PathBuf::from(s));
                }
            }
        }
        paths
    }
}

/// Reads the current Windows clipboard (Files `CF_HDROP`, or Text + HTML + Screenshot `CF_DIB`->PNG).
pub fn read_local_clipboard() -> Result<LocalClipboardContent, ClipboardError> {
    let _guard = ClipboardGuard::open_with_retries()?;

    unsafe {
        // 1) Copied files / folders (CF_HDROP) take precedence.
        if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() {
            if let Ok(handle) = GetClipboardData(CF_HDROP.0 as u32) {
                let paths = extract_hdrop_paths(HDROP(handle.0));
                if !paths.is_empty() {
                    let hash = hash_file_list(&paths);
                    return Ok(LocalClipboardContent::Files {
                        paths,
                        content_hash: hash,
                    });
                }
            }
        }

        // 2) Text + HTML + Image bundle
        let utf8_text = if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() {
            read_clipboard_bytes(CF_UNICODETEXT.0 as u32).map(|bytes| {
                let wide: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|&ch| ch != 0)
                    .collect();
                String::from_utf16_lossy(&wide)
            })
        } else {
            None
        };

        let html_fmt = cf_html_format();
        let html_format = if html_fmt != 0 && IsClipboardFormatAvailable(html_fmt).is_ok() {
            read_clipboard_bytes(html_fmt).map(|mut b| {
                while b.last() == Some(&0) {
                    b.pop();
                }
                b
            })
        } else {
            None
        };

        let png_fmt = cf_png_format();
        let png_image = if png_fmt != 0 && IsClipboardFormatAvailable(png_fmt).is_ok() {
            read_clipboard_bytes(png_fmt)
        } else if IsClipboardFormatAvailable(CF_DIB.0 as u32).is_ok() {
            read_clipboard_bytes(CF_DIB.0 as u32).and_then(|dib| match dib_to_png(&dib) {
                Ok(png) => Some(png),
                Err(e) => {
                    debug!("Skipped unsupported CF_DIB clipboard format: {e}");
                    None
                }
            })
        } else {
            None
        };

        if utf8_text.is_none() && html_format.is_none() && png_image.is_none() {
            return Ok(LocalClipboardContent::Empty);
        }

        let content_hash = hash_bundle(
            utf8_text.as_deref(),
            html_format.as_deref(),
            png_image.as_deref(),
        );
        Ok(LocalClipboardContent::Bundle {
            utf8_text,
            html_format,
            png_image,
            content_hash,
        })
    }
}

/// Applies a received `ClipboardBundle` to the local Windows clipboard and returns the new
/// Windows clipboard sequence number for anti-loop suppression.
pub fn write_clipboard_bundle(bundle: &ClipboardBundle) -> Result<u32, ClipboardError> {
    {
        let _guard = ClipboardGuard::open_with_retries()?;
        unsafe {
            EmptyClipboard().map_err(|e| ClipboardError::Win32(e.to_string()))?;

            if let Some(text) = &bundle.utf8_text {
                let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let bytes = std::slice::from_raw_parts(
                    wide.as_ptr() as *const u8,
                    wide.len() * size_of::<u16>(),
                );
                set_clipboard_bytes(CF_UNICODETEXT.0 as u32, bytes)?;
            }

            if let Some(html) = &bundle.html_format {
                let html_fmt = cf_html_format();
                if html_fmt != 0 {
                    let mut with_null = html.clone();
                    if with_null.last() != Some(&0) {
                        with_null.push(0);
                    }
                    set_clipboard_bytes(html_fmt, &with_null)?;
                }
            }

            if let Some(png_bytes) = &bundle.png_image {
                let dib = png_to_dib(png_bytes)?;
                set_clipboard_bytes(CF_DIB.0 as u32, &dib)?;
                let png_fmt = cf_png_format();
                if png_fmt != 0 {
                    let _ = set_clipboard_bytes(png_fmt, png_bytes);
                }
            }
        }
    }
    Ok(clipboard_sequence_number())
}

/// Places a list of local file/folder paths onto the Windows clipboard as `CF_HDROP` so the user
/// can immediately press `Ctrl+V` inside Explorer or any Windows app.
pub fn write_clipboard_files(paths: &[PathBuf]) -> Result<u32, ClipboardError> {
    if paths.is_empty() {
        return Ok(clipboard_sequence_number());
    }

    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        wide_list.extend(p.as_os_str().encode_wide());
        wide_list.push(0);
    }
    wide_list.push(0); // double-null terminator required by DROPFILES

    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };

    let mut payload = Vec::with_capacity(size_of::<DROPFILES>() + wide_list.len() * 2);
    unsafe {
        let hdr_bytes = std::slice::from_raw_parts(
            (&header as *const DROPFILES) as *const u8,
            size_of::<DROPFILES>(),
        );
        payload.extend_from_slice(hdr_bytes);
        let str_bytes = std::slice::from_raw_parts(
            wide_list.as_ptr() as *const u8,
            wide_list.len() * size_of::<u16>(),
        );
        payload.extend_from_slice(str_bytes);
    }

    {
        let _guard = ClipboardGuard::open_with_retries()?;
        unsafe {
            EmptyClipboard().map_err(|e| ClipboardError::Win32(e.to_string()))?;
            set_clipboard_bytes(CF_HDROP.0 as u32, &payload)?;
        }
    }
    Ok(clipboard_sequence_number())
}

unsafe fn read_clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    let handle = unsafe { GetClipboardData(format).ok()? };
    let hglobal = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
    let out = slice.to_vec();
    let _ = unsafe { GlobalUnlock(hglobal) };
    Some(out)
}

unsafe fn set_clipboard_bytes(format: u32, data: &[u8]) -> Result<(), ClipboardError> {
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) }
        .map_err(|e| ClipboardError::Win32(format!("GlobalAlloc failed: {e}")))?;
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(ClipboardError::Win32("GlobalLock returned null".to_string()));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
        let _ = GlobalUnlock(hglobal);
    }
    if let Err(e) = unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) } {
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(ClipboardError::Win32(format!("SetClipboardData failed: {e}")));
    }
    Ok(())
}

pub fn hash_bundle(
    utf8_text: Option<&str>,
    html_format: Option<&[u8]>,
    png_image: Option<&[u8]>,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"zapmouse-clip-bundle-v1:");
    if let Some(t) = utf8_text {
        hasher.update(b"T:");
        hasher.update((t.len() as u64).to_le_bytes());
        hasher.update(t.as_bytes());
    }
    if let Some(h) = html_format {
        hasher.update(b"H:");
        hasher.update((h.len() as u64).to_le_bytes());
        hasher.update(h);
    }
    if let Some(p) = png_image {
        hasher.update(b"P:");
        hasher.update((p.len() as u64).to_le_bytes());
        hasher.update(p);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn hash_file_list(paths: &[PathBuf]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"zapmouse-clip-files-v1:");
    for p in paths {
        hasher.update(p.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        if let Ok(meta) = std::fs::metadata(p) {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(mtime) = meta.modified() {
                if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                    hasher.update(dur.as_secs().to_le_bytes());
                }
            }
        }
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}
