pub mod dib;
pub mod win32_clip;

use sha2::{Digest, Sha256};
use zapmouse_protocol::{ClipboardBundle, ClipboardMessage, PeerId};

pub use dib::{DibError, dib_to_png, png_to_dib};
pub use win32_clip::{
    ClipboardError, LocalClipboardContent, clipboard_sequence_number, extract_hdrop_paths,
    hash_bundle, hash_file_list, read_local_clipboard, write_clipboard_bundle,
    write_clipboard_files,
};

pub const CLIPBOARD_STREAM_PRIORITY: i32 = 0;

/// Anti-loop clipboard state tracker shared across local Win32 clipboard monitoring and
/// QUIC Stream 1 synchronization. Tracks both content SHA-256 hash and Win32 clipboard sequence
/// number so remote writes are never echoed back.
#[derive(Debug, Default)]
pub struct ClipboardLoopGuard {
    last_applied_hash: Option<[u8; 32]>,
    last_applied_seq: Option<u32>,
    next_seq: u64,
}

impl ClipboardLoopGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hash_payload(payload: &[u8]) -> [u8; 32] {
        let digest = Sha256::digest(payload);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    pub fn is_own_win32_sequence(&self, win32_seq: u32) -> bool {
        self.last_applied_seq == Some(win32_seq)
    }

    /// Marks content applied from a remote peer so the resulting local OS clipboard change
    /// notification is never echoed back over the network.
    pub fn mark_remote_applied(&mut self, content_hash: [u8; 32], win32_seq: Option<u32>) {
        self.last_applied_hash = Some(content_hash);
        if let Some(seq) = win32_seq {
            self.last_applied_seq = Some(seq);
        }
    }

    /// Returns `true` if `content_hash` represents new local content that has not already been
    /// synchronized, and records it.
    pub fn accept_local_hash(&mut self, content_hash: [u8; 32]) -> bool {
        if self.last_applied_hash == Some(content_hash) {
            return false;
        }
        self.last_applied_hash = Some(content_hash);
        true
    }

    pub fn prepare_bundle_message(
        &mut self,
        origin_peer: PeerId,
        utf8_text: Option<String>,
        html_format: Option<Vec<u8>>,
        png_image: Option<Vec<u8>>,
        content_hash: [u8; 32],
    ) -> Option<ClipboardMessage> {
        if !self.accept_local_hash(content_hash) {
            return None;
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        Some(ClipboardMessage::Bundle(ClipboardBundle {
            seq: self.next_seq,
            origin_peer,
            content_hash,
            utf8_text,
            html_format,
            png_image,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anti_loop_guard_blocks_remote_echo() {
        let mut guard = ClipboardLoopGuard::new();
        let hash = hash_bundle(Some("hello from peer B"), None, None);

        guard.mark_remote_applied(hash, Some(42));
        assert!(guard.is_own_win32_sequence(42));
        assert!(guard
            .prepare_bundle_message(
                PeerId([1; 16]),
                Some("hello from peer B".to_string()),
                None,
                None,
                hash
            )
            .is_none());

        let hash2 = hash_bundle(Some("new local copy"), None, None);
        let new_msg = guard.prepare_bundle_message(
            PeerId([1; 16]),
            Some("new local copy".to_string()),
            None,
            None,
            hash2,
        );
        assert!(new_msg.is_some());
    }
}
