use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use zapmouse_protocol::{FileEntryMeta, TransferMessage, TransferMode};

/// Low QUIC stream priority so bulk file/folder transfers never add latency to mouse input.
pub const FILE_TRANSFER_STREAM_PRIORITY: i32 = -100;
pub const DEFAULT_TRANSFER_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum TransferError {
    #[error("unsafe relative path rejected: {0}")]
    UnsafePath(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("no readable files found to transfer")]
    EmptyPlan,
    #[error("transfer size ({actual_bytes} B) exceeds configured limit ({limit_bytes} B)")]
    SizeLimitExceeded { actual_bytes: u64, limit_bytes: u64 },
}

#[derive(Debug, Clone)]
pub struct PlannedEntry {
    pub source_path: PathBuf,
    pub meta: FileEntryMeta,
}

#[derive(Debug, Clone)]
pub struct TransferPlan {
    pub entries: Vec<PlannedEntry>,
    pub total_bytes: u64,
}

/// Recursively collects files and directories from `roots` into a portable streaming `TransferPlan`.
pub fn build_transfer_plan(
    roots: &[PathBuf],
    max_total_bytes: Option<u64>,
) -> Result<TransferPlan, TransferError> {
    let mut entries = Vec::new();
    let mut total_bytes: u64 = 0;

    for root in roots {
        let Some(base_name) = root.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !root.exists() {
            continue;
        }
        collect_recursive(
            root,
            base_name.to_string(),
            &mut entries,
            &mut total_bytes,
            max_total_bytes,
        )?;
    }

    if entries.is_empty() {
        return Err(TransferError::EmptyPlan);
    }

    Ok(TransferPlan {
        entries,
        total_bytes,
    })
}

fn collect_recursive(
    path: &Path,
    rel_path: String,
    out: &mut Vec<PlannedEntry>,
    total_bytes: &mut u64,
    max_total_bytes: Option<u64>,
) -> Result<(), TransferError> {
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        out.push(PlannedEntry {
            source_path: path.to_path_buf(),
            meta: FileEntryMeta {
                relative_path: rel_path.clone(),
                size_bytes: 0,
                is_dir: true,
            },
        });
        for child in fs::read_dir(path)? {
            let child = child?;
            let child_path = child.path();
            let Some(child_name) = child.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let child_rel = format!("{rel_path}/{child_name}");
            collect_recursive(&child_path, child_rel, out, total_bytes, max_total_bytes)?;
        }
    } else if meta.is_file() {
        let size = meta.len();
        *total_bytes = total_bytes.saturating_add(size);
        if let Some(limit) = max_total_bytes {
            if *total_bytes > limit {
                return Err(TransferError::SizeLimitExceeded {
                    actual_bytes: *total_bytes,
                    limit_bytes: limit,
                });
            }
        }
        out.push(PlannedEntry {
            source_path: path.to_path_buf(),
            meta: FileEntryMeta {
                relative_path: rel_path,
                size_bytes: size,
                is_dir: false,
            },
        });
    }
    Ok(())
}

/// Sanitizes a peer-supplied relative path before joining with a destination directory so
/// path traversal (`..`, drive letters, UNC roots) is structurally impossible.
pub fn resolve_safe_destination(dest_root: &Path, relative_path: &str) -> Result<PathBuf, TransferError> {
    let normalized = relative_path.replace('\\', "/");
    let rel = Path::new(&normalized);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TransferError::UnsafePath(relative_path.to_string()));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(TransferError::UnsafePath(relative_path.to_string()));
    }
    Ok(dest_root.join(clean))
}

/// Computes a non-colliding top-level name mapping when writing directly onto a user's Desktop
/// (e.g., if `report.pdf` already exists, maps `report.pdf` -> `report (1).pdf`).
pub fn allocate_non_colliding_top_levels(
    dest_root: &Path,
    entries: &[FileEntryMeta],
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut claimed: HashSet<String> = HashSet::new();

    for entry in entries {
        let norm = entry.relative_path.replace('\\', "/");
        let Some(top) = norm.split('/').next() else {
            continue;
        };
        if top.is_empty() || map.contains_key(top) {
            continue;
        }
        let unique = find_unique_name(dest_root, top, &claimed);
        claimed.insert(unique.to_ascii_lowercase());
        map.insert(top.to_string(), unique);
    }

    map
}

fn find_unique_name(dest_root: &Path, name: &str, claimed: &HashSet<String>) -> String {
    if !dest_root.join(name).exists() && !claimed.contains(&name.to_ascii_lowercase()) {
        return name.to_string();
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|e| e.to_str());

    for n in 1..10_000u32 {
        let candidate = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        if !dest_root.join(&candidate).exists()
            && !claimed.contains(&candidate.to_ascii_lowercase())
        {
            return candidate;
        }
    }
    format!("{name}_zap")
}

/// Applies top-level rename mapping to a relative path safely.
pub fn remap_relative_path(
    relative_path: &str,
    top_map: &std::collections::HashMap<String, String>,
) -> String {
    let norm = relative_path.replace('\\', "/");
    let mut parts = norm.splitn(2, '/');
    let first = parts.next().unwrap_or("");
    let mapped_first = top_map.get(first).map(String::as_str).unwrap_or(first);
    match parts.next() {
        Some(rest) if !rest.is_empty() => format!("{mapped_first}/{rest}"),
        _ => mapped_first.to_string(),
    }
}

pub fn clipboard_staging_root() -> PathBuf {
    std::env::temp_dir().join("ZapMouse").join("ClipboardDrop")
}

pub fn clipboard_staging_dir(transfer_id: u64) -> PathBuf {
    clipboard_staging_root().join(format!("{transfer_id}"))
}

/// Cleans up old temporary clipboard transfer directories from previous sessions.
pub fn cleanup_old_staging_dirs() {
    let root = clipboard_staging_root();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

pub fn build_transfer_header(
    transfer_id: u64,
    mode: TransferMode,
    total_bytes: u64,
    entries: Vec<FileEntryMeta>,
) -> TransferMessage {
    TransferMessage::Header {
        transfer_id,
        mode,
        total_bytes,
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_destination_rejects_traversal_and_prefixes() {
        let root = Path::new("C:\\Users\\Demo\\Desktop");
        assert!(resolve_safe_destination(root, "../evil.exe").is_err());
        assert!(resolve_safe_destination(root, "C:\\Windows\\System32\\cmd.exe").is_err());
        assert!(resolve_safe_destination(root, "\\\\server\\share\\file.txt").is_err());

        let ok = resolve_safe_destination(root, "folder/photo.png").expect("valid path");
        assert_eq!(ok, root.join("folder").join("photo.png"));
    }

    #[test]
    fn transfer_plan_walks_nested_folder() {
        let dir = std::env::temp_dir().join(format!("zapmouse_plan_{}", std::process::id()));
        let sub = dir.join("nested");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("hello.txt"), b"12345").unwrap();

        let plan = build_transfer_plan(&[dir.clone()], Some(1024)).expect("build plan");
        assert_eq!(plan.total_bytes, 5);
        assert!(plan.entries.iter().any(|e| e.meta.is_dir));
        assert!(plan.entries.iter().any(|e| !e.meta.is_dir && e.meta.relative_path.ends_with("/nested/hello.txt")));

        let _ = fs::remove_dir_all(&dir);
    }
}
