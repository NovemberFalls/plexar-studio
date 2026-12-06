//! Python-compatible `json.dumps` (ensure_ascii=True): the CLI prints exactly
//! what `studio_cli.py` printed so agents parsing the output see no difference.

use serde_json::Value;

fn escape_into(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
}

fn write(v: &Value, indent: Option<usize>, level: usize, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => escape_into(s, out),
        Value::Array(a) if a.is_empty() => out.push_str("[]"),
        Value::Object(m) if m.is_empty() => out.push_str("{}"),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                sep(i, indent, level + 1, out);
                write(item, indent, level + 1, out);
            }
            close(']', indent, level, out);
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                sep(i, indent, level + 1, out);
                escape_into(k, out);
                out.push_str(": ");
                write(item, indent, level + 1, out);
            }
            close('}', indent, level, out);
        }
    }
}

fn sep(i: usize, indent: Option<usize>, level: usize, out: &mut String) {
    match indent {
        Some(n) => {
            if i > 0 {
                out.push(',');
            }
            out.push('\n');
            out.push_str(&" ".repeat(n * level));
        }
        None => {
            if i > 0 {
                out.push_str(", ");
            }
        }
    }
}

fn close(ch: char, indent: Option<usize>, level: usize, out: &mut String) {
    if let Some(n) = indent {
        out.push('\n');
        out.push_str(&" ".repeat(n * level));
    }
    out.push(ch);
}

/// `json.dumps(v)` (compact separators `, ` and `: `).
pub fn dumps(v: &Value) -> String {
    let mut s = String::new();
    write(v, None, 0, &mut s);
    s
}

/// `json.dumps(v, indent=2)`.
pub fn dumps_indent(v: &Value) -> String {
    let mut s = String::new();
    write(v, Some(2), 0, &mut s);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_python() {
        assert_eq!(dumps(&json!({"a": [1, 2], "b": null, "c": "x"})), r#"{"a": [1, 2], "b": null, "c": "x"}"#);
        assert_eq!(dumps_indent(&json!({"a": [1, {"b": []}], "c": {}})), "{\n  \"a\": [\n    1,\n    {\n      \"b\": []\n    }\n  ],\n  \"c\": {}\n}");
        let b = '\\';
        assert_eq!(dumps(&json!("caf\u{e9} \u{1F600} \u{7f}")), format!("\"caf{b}u00e9 {b}ud83d{b}ude00 {b}u007f\""));
        assert_eq!(dumps(&json!("a\"b\\c\nd")), r#""a\"b\\c\nd""#);
        assert_eq!(dumps(&json!(1.5)), "1.5");
    }
}
