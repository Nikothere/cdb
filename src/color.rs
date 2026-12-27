//! Conversions between the packed `0xRRGGBB` colors used on the wire
//! (`net::Profile`/`net::PeerVisual`) and `slint::Color`.

use std::cell::RefCell;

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
    thread_local! {
        static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
    }
    CLIPBOARD.with_borrow_mut(|clipboard| {
        if clipboard.is_none() {
            *clipboard = arboard::Clipboard::new().ok();
        }
        if let Some(open) = clipboard && open.set_text(text).is_err() {
            // Opened afresh the next time.
            *clipboard = None;
        }
    });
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
