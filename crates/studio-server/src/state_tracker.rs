//! SessionStateTracker: activity state (idle/busy/waiting/starting), token/cost
//! scrape, effort, context %, and OSC 0/2 terminal-title capture.
//! Port of the tracker half of `web/pty_manager.py`.

use regex::Regex;
use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::Instant;

static ANSI_RE: LazyLock<Regex> =
    // CSI per ECMA-48: parameter bytes 0x30-0x3F (incl. `?`), intermediates 0x20-0x2F, final 0x40-0x7E.
    LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07|\x1b\].*?\x1b\\").unwrap());
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d[\d,]*)\s*tokens?").unwrap());
static COST_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$(\d+\.?\d*)").unwrap());
static EFFORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t●⎿✓✔ℹ>]*Set effort level to (\w+)[ \t]*\r?$").unwrap());
// Claude Code's reply to /model, e.g. "Set model to Opus 5.5 (1M context)".
// Anchored to its own status line without quotes/backslashes so code/prose
// mentioning "Set model to ..." on screen never poisons `live_model`.
static MODEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^[ \t●⎿✓✔ℹ>]*Set model to ([A-Za-z0-9][A-Za-z0-9 ._()/\[\]-]{0,63}?)[ \t]*\r?$"#).unwrap()
});
static RENAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t●⎿✓✔ℹ>]*(?:Conversation|Session) renamed to:[ \t]*([^\r\n]+?)[ \t]*\r?$").unwrap()
});
static CONTEXT_PCT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)context\D{0,30}?(\d{1,3})\s*%").unwrap());
static OSC_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\][02];([^\x07\x1b]*)(?:\x07|\x1b\\)").unwrap());
static TITLE_LEADING_DECORATION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[^A-Za-z0-9_(\\[\"']*\\s*").unwrap());

const IDLE_PATTERNS: [&str; 2] = ["❯", "$ "];
const WAITING_PATTERNS: [&str; 9] = [
    "Allow", "Yes/No", "y/n", "Do you want", "(y)es", "(n)o", "trust this folder", "Enter to confirm", "Esc to cancel",
];

/// Normalize a raw CLI-emitted terminal title, or None if unusable: decode
/// damage, empty after stripping the leading decoration run, or the bare
/// binary name ("claude"/"codex"/"agy").
pub fn normalize_cli_title(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() || value.contains('\u{fffd}') {
        return None;
    }
    let value = TITLE_LEADING_DECORATION_RE.replace(value, "");
    let value = value.trim_end();
    if value.is_empty() {
        return None;
    }
    let value: String = value.chars().take(120).collect();
    let folded = value.to_lowercase();
    // The bare binary name, or the console's default title: the launched
    // executable's path (`...\codex.exe`), which conhost shows before the CLI
    // sets its own. Both name the program, not the conversation.
    let base = folded.rsplit(['\\', '/']).next().unwrap_or(&folded);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if matches!(base, "claude" | "codex" | "agy" | "antigravity") {
        return None;
    }
    Some(value)
}

/// Python's `str[-n:]` on characters.
fn last_chars(s: &str, n: usize) -> &str {
    match s.char_indices().rev().nth(n.saturating_sub(1)) {
        Some((i, _)) if n > 0 => &s[i..],
        _ => if n == 0 { "" } else { s },
    }
}

#[derive(Debug)]
pub struct SessionStateTracker {
    pub state: &'static str,
    pub last_output_time: Instant,
    pub buffer: String,
    pub total_tokens: u64,
    pub total_cost: f64,
    last_token_val: u64,
    last_cost_val: f64,
    pub output_lines: VecDeque<String>,
    line_fragment: String,
    pub reported_context_percent: Option<i64>,
    pub derived_context_percent: Option<i64>,
    pub effort: Option<String>,
    pub live_model: Option<String>,
    pub cli_renamed: Option<String>,
    pub osc_title: Option<String>,
    /// Claude Code's own record for this process (~/.claude/sessions/<pid>.json).
    /// Its "idle" overrides a stale on-screen "busy" (a partial redraw can leave
    /// "esc to interrupt" as the newest text long after the turn ended).
    pub claude_status_file: Option<std::path::PathBuf>,
    /// Antigravity prints "esc to cancel" while a turn runs, so it is not a prompt there.
    pub esc_cancels_turn: bool,
    hook_state: Option<(&'static str, Instant)>,
}

impl Default for SessionStateTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStateTracker {
    pub fn new() -> Self {
        SessionStateTracker {
            state: "starting",
            last_output_time: Instant::now(),
            buffer: String::new(),
            total_tokens: 0,
            total_cost: 0.0,
            last_token_val: 0,
            last_cost_val: 0.0,
            output_lines: VecDeque::new(),
            line_fragment: String::new(),
            reported_context_percent: None,
            derived_context_percent: None,
            effort: None,
            live_model: None,
            cli_renamed: None,
            osc_title: None,
            claude_status_file: None,
            esc_cancels_turn: false,
            hook_state: None,
        }
    }

    pub fn apply_hook_state(&mut self, state: &'static str, now: Instant) {
        self.state = state;
        self.hook_state = Some((state, now));
    }

    pub fn context_percent(&self) -> Option<i64> {
        self.reported_context_percent.or(self.derived_context_percent)
    }

    pub fn feed(&mut self, raw: &str) {
        self.feed_at(raw, Instant::now())
    }

    pub fn feed_at(&mut self, raw: &str, now: Instant) {
        self.last_output_time = now;
        match self.hook_state {
            Some((st, at)) if st != "busy" && now.saturating_duration_since(at) < std::time::Duration::from_millis(500) => {
                self.state = st;
            }
            _ => {
                self.hook_state = None;
                self.state = "busy";
            }
        }
        for m in OSC_TITLE_RE.captures_iter(raw) {
            let v = m[1].trim();
            if !v.is_empty() {
                self.osc_title = Some(v.to_string());
            }
        }
        let clean = ANSI_RE.replace_all(raw, "");
        self.buffer.push_str(&clean);
        if self.buffer.chars().count() > 2000 {
            self.buffer = last_chars(&self.buffer, 2000).to_string();
        }
        let combined = format!("{}{}", self.line_fragment, clean);
        let mut lines: Vec<&str> = combined.split('\n').collect();
        self.line_fragment = lines.pop().unwrap_or("").to_string();
        for l in lines {
            if !l.trim().is_empty() {
                if self.output_lines.len() == 500 {
                    self.output_lines.pop_front();
                }
                self.output_lines.push_back(l.to_string());
            }
        }
        for m in TOKEN_RE.captures_iter(&clean) {
            if let Ok(v) = m[1].replace(',', "").parse::<u64>() {
                if v > self.last_token_val {
                    self.total_tokens = v;
                    self.last_token_val = v;
                }
            }
        }
        for m in COST_RE.captures_iter(&clean) {
            if let Ok(v) = m[1].parse::<f64>() {
                if v > self.last_cost_val {
                    self.total_cost = v;
                    self.last_cost_val = v;
                }
            }
        }
        if let Some(m) = CONTEXT_PCT_RE.captures(&clean) {
            self.reported_context_percent = m[1].parse().ok();
        }
        if let Some(m) = EFFORT_RE.captures(&clean) {
            self.effort = Some(m[1].to_string());
        }
        if let Some(m) = MODEL_RE.captures(&clean) {
            self.live_model = Some(m[1].trim().to_string());
        }
        for m in RENAME_RE.captures_iter(&clean) {
            let full = &m[0];
            let raw_title = &m[1];
            // Box-drawing glyphs mean this came from a TUI table/preview (e.g. agy's /resume list),
            // never a CLI confirmation line.
            let has_box = |s: &str| s.chars().any(|c| ('\u{2500}'..='\u{257f}').contains(&c));
            if has_box(full) || has_box(raw_title) {
                continue;
            }
            if let Some(t) = normalize_cli_title(Some(raw_title)) {
                self.cli_renamed = Some(t);
            }
        }
    }

    pub fn tick(&mut self) -> &'static str {
        self.tick_at(Instant::now())
    }

    pub fn tick_at(&mut self, now: Instant) -> &'static str {
        if let Some((st, at)) = self.hook_state {
            if now.saturating_duration_since(at) < std::time::Duration::from_secs(15) {
                if st == "idle" || st == "waiting" {
                    self.state = st;
                    return self.state;
                }
                if st == "busy" {
                    if self.claude_says_idle() {
                        self.hook_state = None;
                        self.state = "idle";
                    } else {
                        self.state = "busy";
                    }
                    return self.state;
                }
            }
        }
        let st = self.tick_screen(now);
        if st == "busy" && self.claude_says_idle() {
            self.state = "idle";
        }
        self.state
    }

    fn claude_says_idle(&self) -> bool {
        let Some(f) = &self.claude_status_file else { return false };
        let Ok(raw) = std::fs::read_to_string(f) else { return false };
        serde_json::from_str::<serde_json::Value>(&raw).ok().and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s == "idle")).unwrap_or(false)
    }

    fn tick_screen(&mut self, now: Instant) -> &'static str {
        let elapsed = now.saturating_duration_since(self.last_output_time).as_secs_f64();
        if elapsed < 1.0 {
            return self.state;
        }
        let tail = last_chars(&self.buffer, 200);
        let low = tail.to_lowercase();
        for p in WAITING_PATTERNS {
            if self.esc_cancels_turn && p == "Esc to cancel" {
                continue;
            }
            if low.contains(&p.to_lowercase()) {
                self.state = "waiting";
                return self.state;
            }
        }
        let rfind_from = |needle: &str, from: usize| -> Option<usize> { low[from..].rfind(needle).map(|i| i + from) };
        if let Some(busy_at) = low.rfind("esc to interrupt") {
            let later = rfind_from("shift+tab to cycle", busy_at).max(rfind_from("for shortcuts", busy_at));
            if later.map(|l| busy_at > l).unwrap_or(true) {
                self.state = "busy";
                return self.state;
            }
        }
        let footer_at = low.rfind("shift+tab to cycle").max(low.rfind("for shortcuts"));
        if let Some(f) = footer_at {
            if !low[f..].contains("esc to interrupt") {
                self.state = "idle";
                return self.state;
            }
        }
        for p in IDLE_PATTERNS {
            if tail.contains(p) {
                self.state = "idle";
                return self.state;
            }
        }
        if elapsed > 10.0 && self.state == "busy" {
            self.state = "idle";
        }
        self.state
    }
}

/// Strip ANSI sequences (used by `/api/terminals/{id}/output`-style consumers).
pub fn strip_ansi(s: &str) -> String {
    ANSI_RE.replace_all(s, "").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn later(t: &SessionStateTracker, s: u64) -> Instant {
        t.last_output_time + Duration::from_secs(s)
    }

    #[test]
    fn strip_ansi_removes_private_mode_csi() {
        // ESC[?25h (show cursor), ESC[?9001h, ESC[?1004h: pwsh emits these. The old pattern
        // only allowed digits and ';' as parameters, so they survived and "hi" never started a
        // line (Windows CI, 2026-12-06; the Python app has the same pattern).
        let raw = "\u{1b}[?9001h\u{1b}[?1004h\u{1b}[?25hPS C:> \u{1b}[?25lecho hi\r\n\u{1b}[?25hhi\r\n";
        assert_eq!(strip_ansi(raw), "PS C:> echo hi\r\nhi\r\n");
        assert_eq!(strip_ansi("\u{1b}[1;31mred\u{1b}[0m \u{1b}[2 q"), "red ");
    }

    #[test]
    fn starts_starting_then_busy_then_idle_on_prompt() {
        let mut t = SessionStateTracker::new();
        assert_eq!(t.state, "starting");
        t.feed("working...\r\n❯ ");
        assert_eq!(t.state, "busy");
        assert_eq!(t.tick_at(t.last_output_time), "busy");
        let at = later(&t, 2);
        assert_eq!(t.tick_at(at), "idle");
    }

    #[test]
    fn waiting_beats_idle() {
        let mut t = SessionStateTracker::new();
        t.feed("Do you want to proceed? ❯ ");
        let at = later(&t, 2);
        assert_eq!(t.tick_at(at), "waiting");
    }

    #[test]
    fn busy_footer_beats_glyph_and_later_footer_means_idle() {
        let mut t = SessionStateTracker::new();
        t.feed("❯ \n esc to interrupt");
        let at = later(&t, 2);
        assert_eq!(t.tick_at(at), "busy");
        t.feed(" ? for shortcuts");
        let at = later(&t, 2);
        assert_eq!(t.tick_at(at), "idle");
    }

    #[test]
    fn silent_busy_goes_idle_after_ten_seconds() {
        let mut t = SessionStateTracker::new();
        t.feed("thinking");
        assert_eq!(t.tick_at(later(&t, 5)), "busy");
        assert_eq!(t.tick_at(later(&t, 11)), "idle");
    }

    #[test]
    fn claude_idle_record_beats_a_stale_busy_footer() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("7.json");
        let mut t = SessionStateTracker::new();
        t.feed("running Stop hooks 0/2\r\nbypass permissions on (shift+tab to cycle) \u{b7} esc to interrupt\r\n");
        assert_eq!(t.tick_at(later(&t, 2)), "busy");
        t.claude_status_file = Some(f.clone());
        std::fs::write(&f, r#"{"status":"busy"}"#).unwrap();
        assert_eq!(t.tick_at(later(&t, 2)), "busy");
        std::fs::write(&f, r#"{"status":"idle"}"#).unwrap();
        assert_eq!(t.tick_at(later(&t, 2)), "idle");
    }

    #[test]
    fn scrapes_tokens_cost_effort_context_and_lines() {
        let mut t = SessionStateTracker::new();
        t.feed("\x1b[1m1,234 tokens\x1b[0m $0.42\nSet effort level to high\nContext window is 73% full\npartial");
        assert_eq!(t.total_tokens, 1234);
        assert_eq!(t.total_cost, 0.42);
        assert_eq!(t.effort.as_deref(), Some("high"));
        assert_eq!(t.context_percent(), Some(73));
        assert_eq!(t.output_lines.len(), 3);
        t.feed("10 tokens");
        assert_eq!(t.total_tokens, 1234, "only a larger value replaces");
        t.feed("\n\x1b[2mSet model to Opus 5.5 (1M context)\x1b[0m\n");
        assert_eq!(t.live_model.as_deref(), Some("Opus 5.5 (1M context)"));
    }

    #[test]
    fn antigravity_esc_to_cancel_is_working_not_waiting() {
        let screen = "thinking...\nesc to cancel";
        let mut t = SessionStateTracker::new();
        t.esc_cancels_turn = true;
        t.feed(screen);
        assert_ne!(t.tick_at(later(&t, 2)), "waiting");
        t.feed("Do you want to proceed?");
        assert_eq!(t.tick_at(later(&t, 2)), "waiting");
        let mut c = SessionStateTracker::new();
        c.feed(screen);
        assert_eq!(c.tick_at(later(&c, 2)), "waiting", "other harnesses are unchanged");
    }

    #[test]
    fn osc_title_capture() {
        let mut t = SessionStateTracker::new();
        t.feed("\x1b]0;✳ My Task\x07hello\x1b]8;;http://x\x07");
        assert_eq!(t.osc_title.as_deref(), Some("✳ My Task"));
        t.feed("\x1b]2;Second\x1b\\");
        assert_eq!(t.osc_title.as_deref(), Some("Second"));
        assert!(!t.buffer.contains('\x1b'));
    }

    #[test]
    fn normalize_title_rules() {
        assert_eq!(normalize_cli_title(Some("✳ My Task")), Some("My Task".into()));
        assert_eq!(normalize_cli_title(Some("⠂ (draft) plan  ")), Some("(draft) plan".into()));
        assert_eq!(normalize_cli_title(Some("✳ Claude")), None);
        assert_eq!(normalize_cli_title(Some("codex")), None);
        assert_eq!(normalize_cli_title(Some(r"C:\x\agy.exe")), None);
        assert_eq!(normalize_cli_title(Some("antigravity")), None);
        assert_eq!(normalize_cli_title(Some("bad \u{fffd} title")), None);
        assert_eq!(normalize_cli_title(Some("✳ ✶ ")), None);
        assert_eq!(normalize_cli_title(None), None);
        assert_eq!(normalize_cli_title(Some(&"x".repeat(200))).unwrap().len(), 120);
        assert_eq!(normalize_cli_title(Some("a ✳ b")), Some("a ✳ b".into()));
        // QA M8 suspect: conhost's first title is the launched exe's PATH. It is
        // the binary name too; seeding it made Codex's default title (the cwd
        // basename) look like a rename.
        assert_eq!(normalize_cli_title(Some(r"C:\Users\x\AppData\Local\OpenAI\Codex\bin\9ba\codex.exe")), None);
        assert_eq!(normalize_cli_title(Some(r"C:\Users\x\.local\bin\claude.exe")), None);
        assert_eq!(normalize_cli_title(Some("/usr/local/bin/codex")), None);
    }

    #[test]
    fn apply_hook_state_holds_authoritative_states_and_clears() {
        let mut t = SessionStateTracker::new();
        let t0 = Instant::now();
        t.feed_at("running...\r\nesc to interrupt", t0);
        assert_eq!(t.tick_at(t0 + Duration::from_secs(2)), "busy");

        // Authoritative "waiting" resists trailing redraw (<500ms) and stale busy footer (<15s).
        let h_wait = t0 + Duration::from_secs(3);
        t.apply_hook_state("waiting", h_wait);
        assert_eq!(t.state, "waiting");
        t.feed_at("\r\nesc to interrupt", h_wait + Duration::from_millis(200));
        assert_eq!(t.state, "waiting");
        assert_eq!(t.tick_at(h_wait + Duration::from_secs(5)), "waiting");

        // Authoritative "idle" similarly resists trailing redraw and stale busy footer.
        let h_idle = t0 + Duration::from_secs(10);
        t.apply_hook_state("idle", h_idle);
        assert_eq!(t.state, "idle");
        t.feed_at("\r\nesc to interrupt", h_idle + Duration::from_millis(100));
        assert_eq!(t.state, "idle");
        assert_eq!(t.tick_at(h_idle + Duration::from_secs(4)), "idle");

        // Output >= 500ms later clears the hook override and flips back to "busy".
        t.feed_at("new output", h_idle + Duration::from_millis(600));
        assert_eq!(t.state, "busy");

        // Authoritative "busy" takes effect immediately over an idle prompt, until claude_says_idle().
        let mut t2 = SessionStateTracker::new();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("hook.json");
        t2.claude_status_file = Some(f.clone());
        t2.feed_at("❯ ", t0);
        let h_busy = t0 + Duration::from_secs(2);
        assert_eq!(t2.tick_at(h_busy), "idle");
        t2.apply_hook_state("busy", h_busy);
        assert_eq!(t2.state, "busy");
        assert_eq!(t2.tick_at(h_busy + Duration::from_secs(3)), "busy");
        std::fs::write(&f, r#"{"status":"idle"}"#).unwrap();
        assert_eq!(t2.tick_at(h_busy + Duration::from_secs(4)), "idle");
    }

    #[test]
    fn ignores_mid_line_prose_and_code_mentioning_set_model_to() {
        let mut t = SessionStateTracker::new();
        t.feed(r#"reading source: Regex::new(r"Set model to ([^\r\n]+)"), watching PID files, distinguishing Antigravity's "esc to""#);
        t.feed("Note: you can Set model to Opus 5.5 in settings.\r\n");
        assert_eq!(t.live_model, None);
        t.feed("  ⎿  Set model to Claude Sonnet 5.5 (1M context)\r\n");
        assert_eq!(t.live_model.as_deref(), Some("Claude Sonnet 5.5 (1M context)"));
    }

    #[test]
    fn captures_cli_rename_lines() {
        let mut t = SessionStateTracker::new();
        t.feed("  ⎿  Conversation renamed to: p.mobile\r\n");
        assert_eq!(t.cli_renamed.as_deref(), Some("p.mobile"));
        t.feed("Session renamed to: studio-fix\r\n");
        assert_eq!(t.cli_renamed.as_deref(), Some("studio-fix"));
    }

    #[test]
    fn ignores_box_drawn_resume_table_lines_mentioning_rename() {
        let mut t = SessionStateTracker::new();
        t.feed("│ Session renamed to: DB title sync)│                             │ trees/v4-optimal/crates/studio-serv\r\n");
        assert_eq!(t.cli_renamed, None);
        t.feed("Session renamed to: p.studio │ extra\r\n");
        assert_eq!(t.cli_renamed, None);
        t.feed("Session renamed to: p.studio\r\n");
        assert_eq!(t.cli_renamed.as_deref(), Some("p.studio"));
    }
}
