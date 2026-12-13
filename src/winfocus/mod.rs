//! Window activation: who the keyboard belongs to.
//!
//! Focusing a widget inside our own UI is not the same as being the active
//! window - if the system still considers the game or the browser active,
//! that's where the keystrokes go. These backends ask the window manager to
//! make us active when the bind fires, notice when we stop being active, and
//! hand the keyboard back when a message is sent.

#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
pub use x11::WindowFocus;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::WindowFocus;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub use unsupported::WindowFocus;
