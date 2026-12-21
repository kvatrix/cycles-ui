//! Display names and Windows virtual-key codes.

const NAMED: &[(&str, i32)] = &[
    ("Mouse 1", 0x01),
    ("Mouse 2", 0x02),
    ("Mouse 3", 0x04),
    ("Mouse 4", 0x05),
    ("Mouse 5", 0x06),
    ("Backspace", 0x08),
    ("Tab", 0x09),
    ("Enter", 0x0D),
    ("Shift", 0x10),
    ("Control", 0x11),
    ("Alt", 0x12),
    ("Pause", 0x13),
    ("CapsLock", 0x14),
    ("Escape", 0x1B),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("ArrowLeft", 0x25),
    ("ArrowUp", 0x26),
    ("ArrowRight", 0x27),
    ("ArrowDown", 0x28),
    ("PrintScreen", 0x2C),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("ContextMenu", 0x5D),
    ("NumLock", 0x90),
    ("ScrollLock", 0x91),
    (";", 0xBA),
    ("=", 0xBB),
    (",", 0xBC),
    ("-", 0xBD),
    (".", 0xBE),
    ("/", 0xBF),
    ("`", 0xC0),
    ("[", 0xDB),
    ("\\", 0xDC),
    ("]", 0xDD),
    ("'", 0xDE),
];

/// The virtual key of a menu key name; a chord ("Ctrl+Shift+X") binds its
/// last key, as a feature holds one key. 0 for none or unknown.
pub fn vk(name: &str) -> i32 {
    let last = name.rsplit('+').next().unwrap_or("").trim();
    let last = if last.is_empty() && name.ends_with('+') {
        "="
    } else {
        last
    };
    if let Some(&(_, v)) = NAMED.iter().find(|(n, _)| *n == last) {
        return v;
    }
    match last {
        "Ctrl" => return 0x11,
        "Meta" => return 0x5B,
        _ => {}
    }
    let mut chars = last.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let c = c.to_ascii_uppercase();
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return c as i32;
        }
    }
    if let Some(n) = last.strip_prefix('F').and_then(|n| n.parse::<i32>().ok())
        && (1..=24).contains(&n)
    {
        return 0x6F + n;
    }
    if let Some(n) = last
        .strip_prefix("Numpad")
        .and_then(|n| n.parse::<i32>().ok())
        && (0..=9).contains(&n)
    {
        return 0x60 + n;
    }
    0
}

/// The menu name of a virtual key ("" for none).
pub fn name(vk: i32) -> String {
    if vk == 0 {
        return String::new();
    }
    if let Some(&(n, _)) = NAMED.iter().find(|(_, v)| *v == vk) {
        return match n {
            "Control" => "Ctrl".into(),
            n => n.into(),
        };
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        0x60..=0x69 => format!("Numpad{}", vk - 0x60),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0xA0 | 0xA1 => "Shift".into(),
        0xA2 | 0xA3 => "Ctrl".into(),
        0xA4 | 0xA5 => "Alt".into(),
        0x5B | 0x5C => "Meta".into(),
        _ => format!("Key {vk}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for n in [
            "V", "Space", "Mouse 4", "F5", "7", "Insert", "Ctrl", "Numpad3", "]",
        ] {
            assert_eq!(name(vk(n)), n);
        }
        assert_eq!(vk("Ctrl+Shift+X"), 'X' as i32);
        assert_eq!(vk(""), 0);
    }
}
