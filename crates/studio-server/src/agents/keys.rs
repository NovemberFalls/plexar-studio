//! Logical key names -> bytes for `POST /api/agent/{ref}/keys`.

/// Bytes for a key name (case-insensitive), or None when unknown.
pub fn key_bytes(name: &str) -> Option<String> {
    let k = name.to_lowercase();
    let fixed = match k.as_str() {
        "enter" => "\r",
        "esc" | "escape" => "\x1b",
        "tab" => "\t",
        "shift+tab" => "\x1b[Z",
        "backspace" => "\x7f",
        "space" => " ",
        "up" => "\x1b[A",
        "down" => "\x1b[B",
        "right" => "\x1b[C",
        "left" => "\x1b[D",
        "home" => "\x1b[H",
        "end" => "\x1b[F",
        "pageup" => "\x1b[5~",
        "pagedown" => "\x1b[6~",
        "delete" => "\x1b[3~",
        _ => "",
    };
    if !fixed.is_empty() {
        return Some(fixed.to_string());
    }
    if let Some(letter) = k.strip_prefix("ctrl+") {
        let mut it = letter.chars();
        if let (Some(c), None) = (it.next(), it.next()) {
            if c.is_ascii_lowercase() {
                return Some(((c as u8 - 96) as char).to_string());
            }
        }
        return None;
    }
    let mut it = k.chars();
    match (it.next(), it.next()) {
        (Some(c), None) if c.is_ascii_lowercase() || c.is_ascii_digit() => Some(c.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        assert_eq!(key_bytes("ESC").as_deref(), Some("\x1b"));
        assert_eq!(key_bytes("ctrl+c").as_deref(), Some("\x03"));
        assert_eq!(key_bytes("Enter").as_deref(), Some("\r"));
        assert_eq!(key_bytes("shift+tab").as_deref(), Some("\x1b[Z"));
        assert_eq!(key_bytes("y").as_deref(), Some("y"));
        assert_eq!(key_bytes("7").as_deref(), Some("7"));
        assert_eq!(key_bytes("bogus"), None);
        assert_eq!(key_bytes("ctrl+1"), None);
        assert_eq!(key_bytes("ctrl+ab"), None);
    }
}
