//! Names and characters to Linux key codes, for a US keyboard.

use anyhow::{Result, bail};

pub const SHIFT: u16 = 42;

/// Key and whether shift is held, or nothing if a US keyboard lacks the character.
pub fn for_char(c: char) -> Option<(u16, bool)> {
    const ROWS: [(u16, &str, &str); 4] = [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ];
    match c {
        ' ' => return Some((57, false)),
        '\n' => return Some((28, false)),
        '\t' => return Some((15, false)),
        _ => {}
    }
    ROWS.iter().find_map(|(first, plain, shifted)| {
        let find = |row: &str| row.chars().position(|k| k == c).map(|i| first + i as u16);
        find(plain).map(|k| (k, false)).or_else(|| find(shifted).map(|k| (k, true)))
    })
}

fn for_name(name: &str) -> Option<u16> {
    Some(match name {
        "ctrl" | "control" | "lctrl" => 29,
        "rctrl" => 97,
        "shift" | "lshift" => SHIFT,
        "rshift" => 54,
        "alt" | "lalt" => 56,
        "altgr" | "ralt" => 100,
        "win" | "super" | "meta" | "windows" | "cmd" => 125,
        "menu" | "apps" => 127,
        "enter" | "return" => 28,
        "esc" | "escape" => 1,
        "tab" => 15,
        "space" => 57,
        "backspace" => 14,
        "delete" | "del" => 111,
        "insert" | "ins" => 110,
        "home" => 102,
        "end" => 107,
        "pageup" | "pgup" => 104,
        "pagedown" | "pgdn" => 109,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "capslock" => 58,
        "numlock" => 69,
        "scrolllock" => 70,
        "printscreen" | "print" => 99,
        "pause" => 119,
        "plus" => 13,
        "minus" => 12,
        _ => {
            if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
                return match n {
                    1..=10 => Some(58 + n),
                    11 | 12 => Some(76 + n),
                    _ => None,
                };
            }
            let mut chars = name.chars();
            return match (chars.next(), chars.next()) {
                (Some(c), None) => for_char(c).map(|(key, _)| key),
                _ => None,
            };
        }
    })
}

/// `ctrl+shift+esc`, `win+r`, `f5`, `ctrl++`
pub fn parse_chord(text: &str) -> Result<Vec<u16>> {
    let lower = text.trim().to_lowercase();
    let mut names: Vec<&str> = lower.split('+').map(str::trim).collect();
    if lower == "+" || lower.ends_with("++") {
        names.retain(|n| !n.is_empty());
        names.push("plus");
    }
    let mut codes = Vec::new();
    for name in names {
        match for_name(name) {
            Some(code) => codes.push(code),
            None => bail!("unknown key \"{name}\" in \"{text}\". Examples: win+r, ctrl+alt+delete, f5, enter, pageup"),
        }
    }
    Ok(codes)
}

/// Pixel on an axis of `size` pixels to the 0..=32767 of a USB tablet.
pub fn absolute(pixel: i32, size: u32) -> u32 {
    let last = size.saturating_sub(1).max(1);
    let pixel = pixel.clamp(0, last as i32) as u64;
    ((pixel * 32767 + u64::from(last) / 2) / u64::from(last)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters() {
        assert_eq!(for_char('a'), Some((30, false)));
        assert_eq!(for_char('Z'), Some((44, true)));
        assert_eq!(for_char('0'), Some((11, false)));
        assert_eq!(for_char('\\'), Some((43, false)));
        assert_eq!(for_char('?'), Some((53, true)));
        assert_eq!(for_char('`'), Some((41, false)));
        assert_eq!(for_char('č'), None);
    }

    #[test]
    fn chords() {
        assert_eq!(parse_chord("Win+R").unwrap(), [125, 19]);
        assert_eq!(parse_chord("ctrl+alt+delete").unwrap(), [29, 56, 111]);
        assert_eq!(parse_chord("ctrl++").unwrap(), [29, 13]);
        assert_eq!(parse_chord("f12").unwrap(), [88]);
        assert!(parse_chord("ctrl+nope").is_err());
    }

    #[test]
    fn every_pixel_can_be_hit() {
        for size in [800, 1080, 1920, 3840] {
            for pixel in 0..size {
                let back = u64::from(absolute(pixel as i32, size)) * u64::from(size) / 32768;
                assert!(back.abs_diff(pixel.into()) <= 1, "{pixel} of {size} became {back}");
            }
            assert_eq!(absolute(size as i32, size), 32767);
        }
    }
}
