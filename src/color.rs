//! Conversions between the packed `0xRRGGBB` colors used on the wire
//! (`net::Profile`/`net::PeerVisual`) and `slint::Color`.

use std::cell::RefCell;
use std::path::PathBuf;

pub fn u32_to_color(v: u32) -> slint::Color {
    slint::Color::from(slint::RgbaColor::<u8> {
        alpha: 255,
        red: ((v >> 16) & 0xFF) as u8,
        green: ((v >> 8) & 0xFF) as u8,
        blue: (v & 0xFF) as u8,
    })
}

pub fn color_to_u32(c: slint::Color) -> u32 {
    ((c.red() as u32) << 16) | ((c.green() as u32) << 8) | (c.blue() as u32)
}

/// Best-effort clipboard copy: silently does nothing if the platform has no
/// clipboard available (e.g. a headless Wayland session).
///
/// The connection is kept for as long as the app runs: on Linux the text is
/// handed out by whoever copied it, so closing it right away left nothing to
/// paste unless a clipboard manager had been quick enough to take it over.
pub fn copy_to_clipboard(text: &str) {
    with_clipboard(|clipboard| clipboard.set_text(text));
}

fn with_clipboard<T>(work: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>) -> Option<T> {
    thread_local! {
        static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
    }
    CLIPBOARD.with_borrow_mut(|clipboard| {
        if clipboard.is_none() {
            *clipboard = arboard::Clipboard::new().ok();
        }
        match work(clipboard.as_mut()?) {
            Ok(done) => Some(done),
            // Simply not there; the connection is fine.
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(_) => {
                // Opened afresh the next time.
                *clipboard = None;
                None
            }
        }
    })
}

/// A picture on the clipboard: a file copied in a file manager, or pixels.
pub enum Picture {
    File(PathBuf),
    Pixels { width: usize, height: usize, rgba: Vec<u8> },
}

/// The picture on the clipboard, if that is what is on it. Programs that copy
/// text often put a picture of it there as well, and then the text is meant.
pub fn clipboard_picture() -> Option<Picture> {
    let files = with_clipboard(|clipboard| clipboard.get().file_list()).unwrap_or_default();
    if let [file] = files.as_slice() {
        let extension = file.extension()?.to_str()?.to_lowercase();
        return crate::picture::EXTENSIONS.contains(&extension.as_str()).then(|| Picture::File(file.clone()));
    }
    if with_clipboard(|clipboard| clipboard.get_text()).is_some_and(|text| !text.trim().is_empty()) {
        return None;
    }
    let image = with_clipboard(|clipboard| clipboard.get_image())?;
    Some(Picture::Pixels { width: image.width, height: image.height, rgba: image.bytes.into_owned() })
}

/// A colour somebody typed: `#64b4ff`, with or without the `#`, or the short
/// `#6bf`. `None` while it is not finished.
pub fn parse_hex(text: &str) -> Option<u32> {
    let text = text.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    if !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match digits.len() {
        6 => u32::from_str_radix(digits, 16).ok(),
        3 => u32::from_str_radix(&digits.chars().flat_map(|c| [c, c]).collect::<String>(), 16).ok(),
        _ => None,
    }
}

pub fn hex(v: u32) -> String {
    format!("#{:06x}", v & 0xFF_FFFF)
}

/// Darkens (negative `delta`) or lightens a packed color by a flat per-channel amount.
pub fn shift(v: u32, delta: i32) -> u32 {
    let bump = |shift: u32| {
        let channel = ((v >> shift) & 0xFF) as i32;
        (channel + delta).clamp(0, 255) as u32
    };
    (bump(16) << 16) | (bump(8) << 8) | bump(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_reads_back_from_its_code() {
        for text in ["#64B4ff", "64b4ff", " #64b4ff "] {
            assert_eq!(parse_hex(text), Some(0x64b4ff), "{text}");
        }
        assert_eq!(parse_hex("#6bf"), Some(0x66bbff));
        assert_eq!(parse_hex(&hex(0x00000a)), Some(0x00000a));
        for text in ["", "#", "#64b4f", "#64b4ff0", "голубой", "#+1b4ff"] {
            assert_eq!(parse_hex(text), None, "{text}");
        }
    }
}
