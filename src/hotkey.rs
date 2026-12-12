use anyhow::{Context, Result, bail};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

const NAMED: &[(&str, u16)] = &[
    ("space", 0x20),
    ("tab", 0x09),
    ("enter", 0x0D),
    ("backspace", 0x08),
    ("pause", 0x13),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("end", 0x23),
    ("home", 0x24),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("printscreen", 0x2C),
    ("insert", 0x2D),
    ("delete", 0x2E),
    ("scrolllock", 0x91),
];

/// Parses e.g. "ctrl+alt+F9" into (modifiers, virtual-key).
pub fn parse(spec: &str) -> Result<(HOT_KEY_MODIFIERS, u16)> {
    let mut mods = MOD_NOREPEAT;
    let mut key = None;
    for part in spec.split('+').map(|s| s.trim().to_ascii_lowercase()) {
        match part.as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" => mods |= MOD_WIN,
            k if k.len() > 1 && k.starts_with('f') && k[1..].parse::<u16>().is_ok() => {
                let n: u16 = k[1..].parse()?;
                if !(1..=24).contains(&n) {
                    bail!("bad function key {k}");
                }
                key = Some(VK_F1.0 + n - 1);
            }
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => key = Some(k.to_ascii_uppercase().as_bytes()[0] as u16),
            k if k.starts_with("num") && k.len() == 4 && k.as_bytes()[3].is_ascii_digit() => key = Some(VK_NUMPAD0.0 + (k.as_bytes()[3] - b'0') as u16),
            k if k.starts_with("vk") && u16::from_str_radix(&k[2..], 16).is_ok() => key = Some(u16::from_str_radix(&k[2..], 16)?),
            k => match NAMED.iter().find(|(n, _)| *n == k) {
                Some((_, vk)) => key = Some(*vk),
                None => bail!("unknown hotkey part '{k}'"),
            },
        }
    }
    Ok((mods, key.context("hotkey has no key")?))
}

/// Inverse of `parse` (without the NOREPEAT flag).
pub fn format(ctrl: bool, alt: bool, shift: bool, win: bool, vk: u16) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (on, name) in [(ctrl, "ctrl"), (alt, "alt"), (shift, "shift"), (win, "win")] {
        if on {
            parts.push(name.into());
        }
    }
    let key = if (VK_F1.0..=VK_F24.0).contains(&vk) {
        format!("F{}", vk - VK_F1.0 + 1)
    } else if (VK_NUMPAD0.0..=VK_NUMPAD9.0).contains(&vk) {
        format!("num{}", vk - VK_NUMPAD0.0)
    } else if vk < 0x80 && (vk as u8).is_ascii_alphanumeric() {
        (vk as u8 as char).to_string()
    } else if let Some((n, _)) = NAMED.iter().find(|(_, v)| *v == vk) {
        (*n).to_string()
    } else {
        format!("vk{vk:x}")
    };
    parts.push(key);
    parts.join("+")
}
