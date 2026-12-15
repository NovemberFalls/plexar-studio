//! The prompt a session is waiting on (permission, question, plan), read off
//! the rendered terminal screen so the phone can show and answer it (REMOTE.md
//! "Pending prompts"). The parse is of Claude Code's / Codex's numbered-choice
//! box: a question line, then `❯ 1. Yes` / `  2. No ...` rows.
//! shortcut: screen-scraped, not Claude Code's hook payload; switch to hooks if a CLI redesign breaks it.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

static OPTION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[│|]?\s*(?:[❯›>]\s*)?(\d{1,2})[.)]\s+(.+?)\s*[│|]?\s*$").unwrap());
const BORDER: &[char] = &['│', '|', '╭', '╮', '╰', '╯', '─', '┃'];
const TEXT_HINTS: [&str; 4] = ["tell claude", "type something", "type here", "something else"];
const DETAIL_MAX: usize = 2000;

fn clean(line: &str) -> String {
    line.trim().trim_matches(BORDER).trim().to_string()
}

/// `rows` is the visible screen, top to bottom. None when no choice box is on it.
pub fn parse(rows: &[String]) -> Option<Value> {
    // The LAST run of consecutive numbered rows starting at 1 (blank rows allowed between).
    let mut opts: Vec<(usize, String, String)> = Vec::new();
    let mut end = None;
    for (i, r) in rows.iter().enumerate().rev() {
        if let Some(c) = OPTION_RE.captures(r) {
            end.get_or_insert(i);
            opts.push((i, c[1].to_string(), c[2].trim().to_string()));
            if &c[1] == "1" {
                break;
            }
        } else if end.is_some() && !clean(r).is_empty() {
            // A wrapped option label continues on the next row; tolerate one such row.
            if opts.last().map(|o| o.0 == i + 1).unwrap_or(false) {
                continue;
            }
            return None;
        }
    }
    // The box sits at the bottom: at most a few footer rows ("Esc to cancel") below it.
    if rows[end? + 1..].iter().filter(|r| !clean(r).is_empty()).count() > 3 {
        return None;
    }
    opts.reverse();
    if opts.first().map(|o| o.1.as_str()) != Some("1") || opts.len() < 2 {
        return None;
    }
    let first = opts[0].0;
    // The question: the nearest non-blank line above the options.
    let mut q_at = None;
    for i in (0..first).rev() {
        let c = clean(&rows[i]);
        if !c.is_empty() {
            q_at = Some(i);
            break;
        }
    }
    let q_at = q_at?;
    let question = clean(&rows[q_at]);
    // Detail: the box body above the question, back to the box top or a blank gap of 2.
    let mut detail: Vec<String> = Vec::new();
    let mut blanks = 0;
    let mut tool = None;
    for i in (0..q_at).rev() {
        let raw = rows[i].trim();
        if raw.starts_with('╭') || raw.starts_with('─') && raw.chars().all(|c| c == '─' || c.is_whitespace()) {
            break;
        }
        let c = clean(&rows[i]);
        if c.is_empty() {
            blanks += 1;
            if blanks >= 2 && !detail.is_empty() {
                break;
            }
            continue;
        }
        blanks = 0;
        detail.push(c);
        if detail.len() >= 40 {
            break;
        }
    }
    detail.reverse();
    if let Some(h) = detail.first() {
        if h.split_whitespace().count() <= 4 && !h.ends_with('?') {
            tool = Some(h.clone());
            detail.remove(0);
        }
    }
    let low = question.to_lowercase();
    let kind = if low.contains("proceed") && (low.contains("plan") || detail.iter().any(|d| d.to_lowercase().contains("plan"))) || low.contains("would you like to proceed") {
        "plan"
    } else if low.contains("do you want") || low.contains("allow") || low.contains("trust") {
        "permission"
    } else {
        "question"
    };
    let options: Vec<Value> = opts.iter().map(|(_, k, l)| json!({"key": k, "label": l})).collect();
    let text_key = opts.iter().find(|(_, _, l)| TEXT_HINTS.iter().any(|h| l.to_lowercase().contains(h))).map(|(_, k, _)| k.clone());
    let mut detail_s = detail.join("\n");
    if detail_s.chars().count() > DETAIL_MAX {
        detail_s = detail_s.chars().take(DETAIL_MAX).collect::<String>() + "…";
    }
    let mut h = DefaultHasher::new();
    (&question, &detail_s, &opts.iter().map(|o| &o.2).collect::<Vec<_>>()).hash(&mut h);
    Some(json!({
        "id": format!("{:016x}", h.finish()),
        "kind": kind,
        "tool": tool,
        "detail": if detail_s.is_empty() { Value::Null } else { json!(detail_s) },
        "question": question,
        "options": options,
        "allow_text": text_key.is_some(),
        "text_key": text_key,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    #[test]
    fn bash_permission_box() {
        let p = parse(&rows(
            "some output\n\n╭──────────────────────────╮\n│ Bash command             │\n│                          │\n│   rm -rf build           │\n│   Remove the build dir   │\n│                          │\n│ Do you want to proceed?  │\n│ ❯ 1. Yes                 │\n│   2. Yes, and don't ask again for rm commands │\n│   3. No, and tell Claude what to do differently (esc) │\n╰──────────────────────────╯\n",
        ))
        .unwrap();
        assert_eq!(p["kind"], "permission");
        assert_eq!(p["tool"], "Bash command");
        assert_eq!(p["detail"], "rm -rf build\nRemove the build dir");
        assert_eq!(p["question"], "Do you want to proceed?");
        assert_eq!(p["options"].as_array().unwrap().len(), 3);
        assert_eq!(p["options"][0], json!({"key": "1", "label": "Yes"}));
        assert_eq!(p["allow_text"], true);
        assert_eq!(p["text_key"], "3");
    }

    #[test]
    fn borderless_question_and_stable_id() {
        let s = rows("Which database should we use?\n\n❯ 1. Postgres\n  2. SQLite\n  3. Type something.\n");
        let a = parse(&s).unwrap();
        assert_eq!(a["kind"], "question");
        assert_eq!(a["question"], "Which database should we use?");
        assert_eq!(a["text_key"], "3");
        // The cursor moving between options does not change the id.
        let b = parse(&rows("Which database should we use?\n\n  1. Postgres\n❯ 2. SQLite\n  3. Type something.\n")).unwrap();
        assert_eq!(a["id"], b["id"]);
    }

    #[test]
    fn plan_prompt() {
        let p = parse(&rows("Here is Claude's plan:\n  do the thing\n\nWould you like to proceed?\n❯ 1. Yes, and auto-accept edits\n  2. Yes, and manually approve edits\n  3. No, keep planning\n")).unwrap();
        assert_eq!(p["kind"], "plan");
    }

    #[test]
    fn no_box_and_numbered_prose_are_not_prompts() {
        assert!(parse(&rows("❯ \n? for shortcuts")).is_none());
        assert!(parse(&rows("Steps:\n1. build\n2. test\nThen we ship.\nAnd check logs.\nAnd tag it.\n❯ ")).is_none());
    }
}
