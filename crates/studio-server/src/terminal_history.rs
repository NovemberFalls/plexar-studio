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

/// Encode coalesced chunks into binary frames: `[0x01][seq: u64 BE][raw UTF-8 bytes]`.
pub fn encode_binary_output_frames(chunks: &[(u64, String)], max_bytes: usize) -> Vec<Vec<u8>> {
    coalesce_chunks(chunks, max_bytes).into_iter().map(|(seq, data)| {
        let mut frame = Vec::with_capacity(9 + data.len());
        frame.push(BINARY_OUTPUT_TAG);
        frame.extend_from_slice(&seq.to_be_bytes());
        frame.extend_from_slice(data.as_bytes());
        frame
    }).collect()
}

pub const BINARY_OUTPUT_TAG: u8 = 0x01;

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
    buf: Vec<u8>,
    head: usize,
    size: usize,
    chunks: VecDeque<(u64, usize)>,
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
        TerminalHistory {
            max_bytes,
            buf: Vec::with_capacity(max_bytes.min(64 * 1024)),
            head: 0,
            size: 0,
            chunks: VecDeque::new(),
            sequence: 0,
            dropped: false,
        }
    }

    fn write_ring(&mut self, slice: &[u8]) {
        if self.head == 0 && self.buf.len() == self.size && self.size + slice.len() <= self.max_bytes {
            self.buf.extend_from_slice(slice);
            return;
        }
        if self.buf.len() < self.max_bytes { self.buf.resize(self.max_bytes, 0); }
        let tail = (self.head + self.size) % self.max_bytes;
        let first = (self.max_bytes - tail).min(slice.len());
        self.buf[tail..tail + first].copy_from_slice(&slice[..first]);
        if first < slice.len() { self.buf[..slice.len() - first].copy_from_slice(&slice[first..]); }
    }

    fn read_chunk(&self, offset: usize, len: usize) -> String {
        if len == 0 { return String::new(); }
        let start = offset % self.max_bytes;
        let first = (self.max_bytes - start).min(len);
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&self.buf[start..start + first]);
        if first < len { out.extend_from_slice(&self.buf[..len - first]); }
        String::from_utf8(out).expect("ring chunk is valid UTF-8")
    }

    pub fn append(&mut self, data: &str) {
        self.sequence += 1;
        let mut slice = data.as_bytes();
        if slice.len() > self.max_bytes {
            let mut start = slice.len() - self.max_bytes;
            while !data.is_char_boundary(start) { start += 1; }
            slice = &slice[start..];
            self.dropped = true;
        }
        let n = slice.len();
        while self.size + n > self.max_bytes {
            match self.chunks.pop_front() {
                Some((_, sz)) => {
                    self.head = if self.max_bytes == 0 { 0 } else { (self.head + sz) % self.max_bytes };
                    self.size -= sz;
                    self.dropped = true;
                }
                None => break,
            }
        }
        if self.size == 0 { self.head = 0; }
        if n > 0 { self.write_ring(slice); }
        self.chunks.push_back((self.sequence, n));
        self.size += n;
    }

    pub fn retained_bytes(&self) -> usize { self.size }
    pub fn ring_capacity(&self) -> usize { self.buf.capacity() }

    /// `after` is the client's cursor (`None` = no cursor).
    pub fn snapshot(&self, after: Option<i64>) -> Snapshot {
        let first = self.chunks.front().map(|c| c.0).unwrap_or(self.sequence + 1) as i64;
        let seq = self.sequence as i64;
        let gap = matches!(after, Some(a) if a < first - 1 || a > seq);
        let reset = after.is_none() || gap;
        let chunks = if reset {
            let mut out = Vec::new();
            let mut offset = self.head;
            for &(s, len) in &self.chunks {
                out.push((s, self.read_chunk(offset, len)));
                if self.max_bytes > 0 { offset = (offset + len) % self.max_bytes; }
            }
            out
        } else {
            let a = after.unwrap_or(0);
            let mut out = Vec::new();
            if a < seq {
                let mut tail = self.head + self.size;
                for &(s, len) in self.chunks.iter().rev() {
                    if (s as i64) <= a { break; }
                    tail -= len;
                    out.push((s, self.read_chunk(tail, len)));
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
    use proptest::prelude::*;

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

    #[test]
    fn encode_binary_output_frames_basics() {
        let chunks = c(&[(1, "a"), (2, "b")]);
        let frames = encode_binary_output_frames(&chunks, 10);
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!(f[0], BINARY_OUTPUT_TAG);
        assert_eq!(&f[1..9], &2u64.to_be_bytes());
        assert_eq!(&f[9..], b"ab");

        let empty = encode_binary_output_frames(&[(1, "".to_string())], 10);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].len(), 9);
        assert_eq!(empty[0][0], BINARY_OUTPUT_TAG);
        assert_eq!(&empty[0][1..9], &1u64.to_be_bytes());
    }

    proptest! {
        #[test]
        fn proptest_matches_reference(cap in 0usize..128, ops in prop::collection::vec(any::<String>(), 1..20)) {
            let mut h = TerminalHistory::new(cap);
            let mut ref_chunks: VecDeque<(u64, String)> = VecDeque::new();
            let mut ref_size = 0;
            let mut ref_seq = 0;
            let mut ref_dropped = false;

            for data in ops {
                h.append(&data);
                ref_seq += 1;
                let mut d = data.clone();
                if d.len() > cap {
                    let mut start = d.len() - cap;
                    while !d.is_char_boundary(start) { start += 1; }
                    d = d[start..].to_string();
                    ref_dropped = true;
                }
                let n = d.len();
                while ref_size + n > cap {
                    if let Some((_, sz)) = ref_chunks.pop_front() {
                        ref_size -= sz.len();
                        ref_dropped = true;
                    } else { break; }
                }
                ref_chunks.push_back((ref_seq, d));
                ref_size += n;
            }

            let snap = h.snapshot(None);
            let expected = Snapshot {
                reset: true,
                truncated: ref_dropped,
                sequence: ref_seq,
                chunks: ref_chunks.into_iter().collect(),
            };
            prop_assert_eq!(snap, expected);
            prop_assert!(h.buf.len() <= cap);
            prop_assert!(h.retained_bytes() <= cap);
        }
    }
}