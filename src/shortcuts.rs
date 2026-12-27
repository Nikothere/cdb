//! Ctrl+C, Ctrl+V and the rest of them on a keyboard that is not typing
//! Latin letters.
//!
//! Slint recognises a shortcut by the letter the key types, so with the
//! Russian layout on, Ctrl+C arrives as Ctrl+С (the Cyrillic one) and does
//! nothing. Everything else on the system goes by the key itself in that
//! case, and so does this: the press is taken before Slint sees it and
//! handed on as the Latin letter of the same key.

use std::cell::Cell;

use slint::winit_030::winit::event::{ElementState, WindowEvent};
use slint::winit_030::winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};

thread_local! {
    /// The key last pressed in the window. Only the UI thread sees any.
    static PRESSED: Cell<Option<char>> = const { Cell::new(None) };
}

/// What the key being pressed right now types on a US layout, whatever it
/// types on this one. For the bind recorder, which only gets the text.
pub fn pressed_key() -> Option<char> {
    PRESSED.get()
}

/// Starts translating shortcuts in `window`.
pub fn install(window: &slint::Window) {
    let mut modifiers = ModifiersState::empty();
    window.on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::ModifiersChanged(now) => modifiers = now.state(),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                if event.state == ElementState::Pressed {
                    PRESSED.set(match event.physical_key {
                        PhysicalKey::Code(code) => us_character(code),
                        PhysicalKey::Unidentified(_) => None,
                    });
                }
                let Some(letter) = latin_shortcut(modifiers, &event.logical_key, event.physical_key)
                else {
                    return EventResult::Propagate;
                };
                let text = slint::SharedString::from(letter);
                let sent = window.dispatch_event_with_result(match event.state {
                    ElementState::Pressed if event.repeat => {
                        slint::platform::WindowEvent::KeyPressRepeated { text }
                    }
                    ElementState::Pressed => slint::platform::WindowEvent::KeyPressed { text },
                    ElementState::Released => slint::platform::WindowEvent::KeyReleased { text },
                });
                if sent.is_ok() {
                    return EventResult::PreventDefault;
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// The Latin letter to use for a key pressed with Ctrl, or `None` to leave
/// the press as it is.
///
/// Only where the layout types something outside ASCII: on a Latin layout
/// that merely has its letters elsewhere (AZERTY, Dvorak), the letter typed
/// is the one that is meant. Alt is left alone because Ctrl+Alt is how some
/// layouts type a character (AltGr).
fn latin_shortcut(modifiers: ModifiersState, typed: &Key, key: PhysicalKey) -> Option<char> {
    if !modifiers.control_key() || modifiers.alt_key() || modifiers.super_key() {
        return None;
    }
    let Key::Character(typed) = typed else { return None };
    if typed.is_ascii() {
        return None;
    }
    let PhysicalKey::Code(code) = key else { return None };
    us_character(code).filter(char::is_ascii_alphabetic)
}

/// What a key types on a US layout, for the keys that type anything there.
fn us_character(code: KeyCode) -> Option<char> {
    Some(match code {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        KeyCode::Digit0 => '0',
        KeyCode::Digit1 => '1',
        KeyCode::Digit2 => '2',
        KeyCode::Digit3 => '3',
        KeyCode::Digit4 => '4',
        KeyCode::Digit5 => '5',
        KeyCode::Digit6 => '6',
        KeyCode::Digit7 => '7',
        KeyCode::Digit8 => '8',
        KeyCode::Digit9 => '9',
        KeyCode::Backquote => '`',
        KeyCode::Minus => '-',
        KeyCode::Equal => '=',
        KeyCode::BracketLeft => '[',
        KeyCode::BracketRight => ']',
        KeyCode::Backslash => '\\',
        KeyCode::Semicolon => ';',
        KeyCode::Quote => '\'',
        KeyCode::Comma => ',',
        KeyCode::Period => '.',
        KeyCode::Slash => '/',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Key {
        Key::Character(text.into())
    }

    #[test]
    fn russian_letters_become_the_latin_ones_on_the_same_keys() {
        let ctrl = ModifiersState::CONTROL;
        for (letter, code, latin) in [
            ("с", KeyCode::KeyC, 'c'),
            ("м", KeyCode::KeyV, 'v'),
            ("ч", KeyCode::KeyX, 'x'),
            ("ф", KeyCode::KeyA, 'a'),
            ("я", KeyCode::KeyZ, 'z'),
        ] {
            assert_eq!(latin_shortcut(ctrl, &typed(letter), PhysicalKey::Code(code)), Some(latin));
        }
        // Ctrl+Shift+Z, with the capital letter Shift makes of it.
        let redo = ctrl | ModifiersState::SHIFT;
        assert_eq!(latin_shortcut(redo, &typed("Я"), PhysicalKey::Code(KeyCode::KeyZ)), Some('z'));
    }

    #[test]
    fn typing_and_latin_layouts_are_left_alone() {
        let key = PhysicalKey::Code(KeyCode::KeyC);
        assert_eq!(latin_shortcut(ModifiersState::empty(), &typed("с"), key), None);
        assert_eq!(latin_shortcut(ModifiersState::CONTROL, &typed("c"), key), None);
        // Dvorak has its J on the key marked C.
        assert_eq!(latin_shortcut(ModifiersState::CONTROL, &typed("j"), key), None);
        let altgr = ModifiersState::CONTROL | ModifiersState::ALT;
        assert_eq!(latin_shortcut(altgr, &typed("ć"), key), None);
    }
}
