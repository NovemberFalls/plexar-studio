//! Bounded raw PTY replay owned by a session, independent of socket consumers.
//! Port of `web/terminal_history.py`.

use std::collections::VecDeque;

/// The retained-history cap per session (8 MiB, as in Python).
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Replay frames are coalesced up to this many bytes.
pub const REPLAY_FRAME_BYTES: usize = 64 * 1024;

/// Merge CONSECUTIVE `(seq, data)` chunks into frames of at most `max_bytes`.
///
/// Merging only, never splitting: a chunk boundary may already sit inside an
/// escape sequence, so a chunk already larger than `max_bytes` is emitted alone.
/// Each merged frame carries the seq of its LAST member ("accepted through seq").
pub fn coalesce_chunks(chunks: &[(u64, String)], max_bytes: usize) -> Vec<(u64, String)> {
    let mut frames = Vec::new();
    let mut buffer = String::new();
    let mut buffered = 0usize;
    let mut last_seq: Option<u64> = None;
    for (seq, data) in chunks {
        let size = data.len();
        if !buffer.is_empty() && buffered + size > max_bytes {
            frames.push((last_seq.unwrap_or(0), std::mem::take(&mut buffer)));
            buffered = 0;
        }
        buffer.push_str(data);
        buffered += size;
        last_seq = Some(*seq);
    }
    if let Some(seq) = last_seq {
        // An empty-string chunk still produces a frame, as in Python.
        frames.push((seq, buffer));
    }
    frames
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub reset: bool,
    pub truncated: bool,
    pub sequence: u64,
    pub chunks: Vec<(u64, String)>,
}

#[derive(Debug)]
pub struct TerminalHistory {
    pub max_bytes: usize,
    chunks: VecDeque<(u64, String, usize)>,
    size: usize,
    pub sequence: u64,
    pub dropped: bool,
}

impl Default for TerminalHistory {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BYTES)
    }
}

impl TerminalHistory {
    pub fn new(max_bytes: usize) -> Self {
        TerminalHistory { max_bytes, chunks: VecDeque::new(), size: 0, sequence: 0, dropped: false }
    }

    pub fn append(&mut self, data: &str) {
        self.sequence += 1;
        let mut data = data.to_string();
        if data.len() > self.max_bytes {
            // Keep the last max_bytes bytes, starting on a char boundary.
            let mut start = data.len() - self.max_bytes;
            while !data.is_char_boundary(start) {
                start += 1;
            }
            data = data[start..].to_string();
            self.dropped = true;
        }
        let n = data.len();
        self.chunks.push_back((self.sequence, data, n));
        self.size += n;
        while self.size > self.max_bytes {
            match self.chunks.pop_front() {
                Some((_, _, sz)) => {
                    self.size -= sz;
                    self.dropped = true;
                }
                None => break,
            }
        }
    }

    /// `after` is the client's cursor (`None` = no cursor).
    pub fn snapshot(&self, after: Option<i64>) -> Snapshot {
        let first = self.chunks.front().map(|c| c.0).unwrap_or(self.sequence + 1) as i64;
        let seq = self.sequence as i64;
        let gap = matches!(after, Some(a) if a < first - 1 || a > seq);
        let reset = after.is_none() || gap;
        let chunks = if reset {
            self.chunks.iter().map(|(s, d, _)| (*s, d.clone())).collect()
        } else {
            // An up-to-date cursor must not touch the deque at all.
            let a = after.unwrap_or(0);
            let mut out = Vec::new();
            if a < seq {
                for (s, d, _) in self.chunks.iter().rev() {
                    if (*s as i64) <= a {
                        break;
                    }
                    out.push((*s, d.clone()));
                }
                out.reverse();
            }
            out
        };
        Snapshot { reset, truncated: if reset { self.dropped } else { false }, sequence: self.sequence, chunks }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(v: &[(u64, &str)]) -> Vec<(u64, String)> {
        v.iter().map(|(s, d)| (*s, d.to_string())).collect()
    }

    #[test]
    fn coalesce_merges_and_keeps_last_seq() {
        let frames = coalesce_chunks(&c(&[(1, "aa"), (2, "bb"), (3, "cc")]), 4);
        assert_eq!(frames, c(&[(2, "aabb"), (3, "cc")]));
    }

    #[test]
    fn coalesce_never_splits_an_oversize_chunk() {
        let big = "x".repeat(10);
        let frames = coalesce_chunks(&[(1, "a".into()), (2, big.clone()), (3, "b".into())], 4);
        assert_eq!(frames, vec![(1, "a".into()), (2, big), (3, "b".into())]);
    }

    #[test]
    fn coalesce_round_trips_bytes_in_order() {
        let chunks: Vec<(u64, String)> = (1..=500).map(|i| (i, format!("{i}\x1b[0m-"))).collect();
        let joined: String = chunks.iter().map(|c| c.1.as_str()).collect();
        let frames = coalesce_chunks(&chunks, 64);
        assert_eq!(frames.iter().map(|f| f.1.as_str()).collect::<String>(), joined);
        assert_eq!(frames.last().unwrap().0, 500);
        assert!(frames.iter().all(|f| f.1.len() <= 64));
    }

    #[test]
    fn snapshot_cursor_rules() {
        let mut h = TerminalHistory::new(1024);
        h.append("a");
        h.append("b");
        h.append("c");
        let s = h.snapshot(None);
        assert!(s.reset && !s.truncated && s.sequence == 3 && s.chunks.len() == 3);
        let s = h.snapshot(Some(1));
        assert!(!s.reset);
        assert_eq!(s.chunks, c(&[(2, "b"), (3, "c")]));
        let s = h.snapshot(Some(3));
        assert!(!s.reset && s.chunks.is_empty());
        // ahead of the sequence = reset
        assert!(h.snapshot(Some(9)).reset);
        // first_seq - 1 is still in-window
        assert!(!h.snapshot(Some(0)).reset);
    }

    #[test]
    fn eviction_sets_truncated_and_gap_resets() {
        let mut h = TerminalHistory::new(4);
        for d in ["ab", "cd", "ef"] {
            h.append(d);
        }
        let s = h.snapshot(Some(0));
        assert!(s.reset && s.truncated);
        assert_eq!(s.chunks, c(&[(2, "cd"), (3, "ef")]));
        // an oversize single append keeps its tail on a char boundary
        let mut h = TerminalHistory::new(3);
        h.append("éééé");
        let s = h.snapshot(None);
        assert_eq!(s.chunks[0].1, "é");
        assert!(s.truncated);
    }
}
