//! PTY injection primitives: the escape-preserving splitter, bracketed paste,
//! and paste-then-submit as TWO writes. Port of the escape-preserving splitter
//! and `bridge_manager._wrap/_paste_and_submit/_wait_for_idle_simple`.
//!
//! The submit CR must never ride in the paste write: Claude Code's TUI consumes a
//! CR inside the bracketed-paste read as pasted content, so the message would sit
//! in the composer forever.

use std::time::{Duration, Instant};

pub trait InjectionTarget: Sync {
    fn write_pty_async(&self, terminal_id: &str, data: &str) -> impl std::future::Future<Output = bool> + Send;
    fn session_idle_and_quiet(&self, terminal_id: &str, quiet_window: Duration) -> Option<bool>;
}
impl<T: InjectionTarget + Send + ?Sized> InjectionTarget for std::sync::Arc<T> {
    fn write_pty_async(&self, id: &str, data: &str) -> impl std::future::Future<Output = bool> + Send {
        (**self).write_pty_async(id, data)
    }
    fn session_idle_and_quiet(&self, id: &str, w: Duration) -> Option<bool> { (**self).session_idle_and_quiet(id, w) }
}

/// A write at or below this many characters goes out as ONE call, uncut.
pub const SINGLE_WRITE_MAX: usize = 200;
/// Chunk size above `SINGLE_WRITE_MAX`.
pub const CHUNK_SIZE: usize = 200;
/// Pause between paced chunks; ConPTY drops bytes when written faster.
pub const INTER_CHUNK_DELAY: Duration = Duration::from_millis(10);
/// Delay between the paste write and the bare CR submit write.
pub const SUBMIT_DELAY: Duration = Duration::from_millis(1000);
pub const BP_START: &str = "\x1b[200~";
pub const BP_END: &str = "\x1b[201~";
pub const SUBMIT: &str = "\r";
pub const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub const TYPING_QUIET_WINDOW: Duration = Duration::from_millis(1000);
pub const MANUAL_WAIT_MAX: Duration = Duration::from_secs(60);

/// Longest escape sequence the splitter guards against.
const MAX_ESCAPE_LEN: usize = 16;

/// Split `data` into ~`chunk_size`-character pieces without ever cutting an
/// escape sequence. Indices are CHARACTERS (Python str semantics).
///
/// A boundary is unsafe when an ESC appears within the 16 characters before it
/// with no final byte (0x40..=0x7E) after it. For CSI (`ESC [`) the terminator
/// search starts AFTER the `[`, which is itself 0x5B and inside the final range.
pub fn split_preserving_escapes(data: &str, chunk_size: usize) -> Vec<String> {
    assert!(chunk_size > 0, "chunk_size must be positive");
    let chars: Vec<char> = data.chars().collect();
    let n = chars.len();
    let mut chunks = Vec::new();
    let mut pos = 0usize;
    while pos < n {
        let mut end = (pos + chunk_size).min(n);
        if end < n {
            let window_start = pos.max(end.saturating_sub(MAX_ESCAPE_LEN));
            if let Some(esc) = (window_start..end).rev().find(|&i| chars[i] == '\x1b') {
                let tail = &chars[esc..end];
                let body: &[char] = if tail.get(1) == Some(&'[') { &tail[2.min(tail.len())..] } else { &tail[1.min(tail.len())..] };
                let terminated = body.iter().any(|&ch| ('\x40'..='\x7e').contains(&ch));
                if !terminated && esc > pos {
                    end = esc;
                }
            }
        }
        chunks.push(chars[pos..end].iter().collect());
        pos = end;
    }
    chunks
}

/// Wrap in bracketed-paste markers. Deliberately NO trailing CR.
pub fn wrap(text: &str) -> String {
    format!("{BP_START}{text}{BP_END}")
}

/// Paste, wait `SUBMIT_DELAY`, then submit with a bare CR. True only if BOTH land.
pub async fn paste_and_submit<M: InjectionTarget + ?Sized>(mgr: &M, terminal_id: &str, text: &str) -> bool {
    paste_and_submit_with_delay(mgr, terminal_id, text, SUBMIT_DELAY).await
}

pub async fn paste_and_submit_with_delay<M: InjectionTarget + ?Sized>(mgr: &M, terminal_id: &str, text: &str, delay: Duration) -> bool {
    if !mgr.write_pty_async(terminal_id, &wrap(text)).await {
        return false;
    }
    tokio::time::sleep(delay).await;
    mgr.write_pty_async(terminal_id, SUBMIT).await
}

/// Wait until the session is idle AND the user has been typing-quiet for 1 s.
/// False on timeout or a dead/unknown session.
pub async fn wait_for_idle_simple<M: InjectionTarget + ?Sized>(mgr: &M, terminal_id: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match mgr.session_idle_and_quiet(terminal_id, TYPING_QUIET_WINDOW) {
            None => return false,
            Some(true) => return true,
            Some(false) => tokio::time::sleep(IDLE_POLL_INTERVAL).await,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn joined(v: &[String]) -> String {
        v.concat()
    }

    #[test]
    fn short_input_is_one_chunk() {
        assert_eq!(split_preserving_escapes("hello", 200), vec!["hello".to_string()]);
        assert!(split_preserving_escapes("", 200).is_empty());
    }

    #[test]
    fn markers_survive_every_offset() {
        for pad in 0..40 {
            let s = format!("{}{}{}{}", "a".repeat(pad), BP_START, "b".repeat(30), BP_END);
            for size in [6usize, 7, 10, 16, 20] {
                let chunks = split_preserving_escapes(&s, size);
                assert_eq!(joined(&chunks), s);
                for c in &chunks {
                    // no chunk may END inside a marker
                    for m in [BP_START, BP_END] {
                        for k in 1..m.len() {
                            assert!(!c.ends_with(&m[..k]) || c.ends_with(m), "pad {pad} size {size}: {c:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn csi_bracket_is_not_a_terminator() {
        // Boundary lands right after "ESC [": must rewind to before the ESC.
        let s = "abc\x1b[200~xyz".to_string();
        let chunks = split_preserving_escapes(&s, 8);
        assert_eq!(chunks[0], "abc");
        assert!(chunks[1].starts_with("\x1b[200~"));
    }

    #[test]
    fn stray_esc_never_stalls() {
        let s = format!("\x1b{}", "z".repeat(50));
        let chunks = split_preserving_escapes(&s, 10);
        assert_eq!(joined(&chunks), s);
        assert!(chunks.iter().all(|c| !c.is_empty()));
    }

    proptest! {
        #[test]
        fn prop_round_trip_and_no_empty_chunk(
            parts in proptest::collection::vec(prop_oneof![
                "[a-z ]{0,30}".prop_map(|s| s),
                Just("\x1b[200~".to_string()),
                Just("\x1b[201~".to_string()),
                Just("\x1b[38;5;196m".to_string()),
                Just("\x1b]0;title\x07".to_string()),
                Just("é漢".to_string()),
                Just("\x1b".to_string()),
            ], 0..60),
            size in 1usize..64,
        ) {
            let s: String = parts.concat();
            let chunks = split_preserving_escapes(&s, size);
            prop_assert_eq!(joined(&chunks), s.clone());
            prop_assert!(chunks.iter().all(|c| !c.is_empty()));
            // A chunk is never longer than chunk_size characters.
            prop_assert!(chunks.iter().all(|c| c.chars().count() <= size));
            // No complete bracketed-paste marker is ever split across a boundary.
            let mut offset = 0usize;
            let total: Vec<char> = s.chars().collect();
            for c in &chunks[..chunks.len().saturating_sub(1)] {
                offset += c.chars().count();
                let start = offset.saturating_sub(5);
                for i in start..offset {
                    if i + 6 <= total.len() {
                        let w: String = total[i..i + 6].iter().collect();
                        if (w == BP_START || w == BP_END) && size >= 6 {
                            prop_assert!(i >= offset, "marker at {} split by boundary {}", i, offset);
                        }
                    }
                }
            }
        }
    }
}
