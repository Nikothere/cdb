//! The bind system: one key combination that brings the chat window up from
//! anywhere, and the platform mechanisms that can make that happen.
//!
//! [`bind::Bind`] is the platform-independent model (recording, display,
//! config round-trip). Each [`Backend`] below registers it with whatever
//! owns the keyboard on this system; [`Binds`] picks the one that can
//! actually work here and keeps its status in a form the UI can show.

mod bind;
#[cfg(target_os = "linux")]
mod gnome;
mod grab;
#[cfg(target_os = "linux")]
mod kde;

use std::sync::Arc;

pub use bind::{Bind, Capture};

/// Called from a backend's own thread when the bind is pressed. The
/// argument is the X timestamp of the key press when the mechanism provides
/// one (0 otherwise); window activation needs it to count as a user action.
pub type Activation = Arc<dyn Fn(u32) + Send + Sync>;

trait Backend {
    /// Short name of the mechanism, for the status line.
    fn mechanism(&self) -> &'static str;
    fn bind(&mut self, bind: Bind) -> Result<(), String>;
    fn unbind(&mut self);
}

/// Outcome of the last [`Binds::apply`], ready to be shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No bind set.
    Cleared,
    Active { bind: Bind, mechanism: &'static str },
    Failed { bind: Bind, mechanism: &'static str, reason: String },
    /// Nothing on this system can register a global bind.
    Unsupported,
}

impl Status {
    /// One line for the Settings tab.
    pub fn message(&self) -> String {
        let named = |mechanism: &str| match mechanism {
            "KDE global shortcut" => tr!("KDE global shortcut", "комбинации клавиш KDE", "комбінації клавіш KDE", "globalna KDE prečica"),
            "GNOME shortcut" => tr!("GNOME shortcut", "комбинации клавиш GNOME", "комбінації клавіш GNOME", "GNOME prečica"),
            "system hotkey" => tr!("system hotkey", "системное сочетание", "системне сполучення", "sistemska prečica"),
            "X11 key grab" => tr!("X11 key grab", "перехват клавиш X11", "перехоплення клавіш X11", "X11 presretanje tastera"),
            other => other.to_string(),
        };
        match self {
            Status::Cleared => tr!("No bind set.", "Сочетание не задано.", "Сполучення не задано.", "Prečica nije zadata.").into(),
            Status::Active { bind, mechanism } => {
                let mechanism = named(mechanism);
                tr!("Active: {bind} - via {mechanism}.", "Работает: {bind} (через {mechanism}).", "Працює: {bind} (через {mechanism}).", "Aktivno: {bind} ({mechanism}).")
            }
            Status::Failed { bind, mechanism, reason } => {
                let mechanism = named(mechanism);
                tr!("{bind} could not be registered ({mechanism}): {reason}.",
                    "Не удалось включить {bind} ({mechanism}): {reason}.",
                    "Не вдалося ввімкнути {bind} ({mechanism}): {reason}.",
                    "{bind} nije moguće registrovati ({mechanism}): {reason}.")
            }
            Status::Unsupported => {
                tr!("No way to register a global bind on this system. Bind a shortcut to \
                 'p2p-chat --focus' instead.",
                    "В этой системе нельзя включить глобальное сочетание. Назначьте сочетание на команду «p2p-chat --focus».",
                    "У цій системі не можна ввімкнути глобальне сполучення. Призначте сполучення на команду «p2p-chat --focus».",
                    "Na ovom sistemu nije moguće registrovati globalnu prečicu. Umesto toga dodelite prečicu komandi 'p2p-chat --focus'.")
                    .into()
            }
        }
    }
}

pub struct Binds {
    backend: Option<Box<dyn Backend>>,
    status: Status,
}

impl Binds {
    /// Picks the best mechanism available on this system. `on_activate` is
    /// called from a background thread every time the bind fires.
    pub fn new(on_activate: Activation) -> Self {
        #[cfg(target_os = "linux")]
        // Preferred wherever it exists: it's the only mechanism that works
        // under a Wayland compositor, and it works under X11 too.
        if let Some(backend) = kde::KdeBinds::connect(on_activate.clone()) {
            return Self { backend: Some(Box::new(backend)), status: Status::Cleared };
        }

        #[cfg(target_os = "linux")]
        if let Some(backend) = gnome::GnomeBinds::connect() {
            return Self { backend: Some(Box::new(backend)), status: Status::Cleared };
        }

        match grab::GrabBinds::new(on_activate) {
            Some(backend) => Self { backend: Some(Box::new(backend)), status: Status::Cleared },
            None => Self { backend: None, status: Status::Unsupported },
        }
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// Registers `bind` (or clears the bind when `None`), replacing whatever
    /// was registered before.
    pub fn apply(&mut self, bind: Option<Bind>) -> &Status {
        let Some(backend) = self.backend.as_mut() else {
            self.status = Status::Unsupported;
            return &self.status;
        };

        backend.unbind();
        self.status = match bind {
            None => Status::Cleared,
            Some(bind) => match backend.bind(bind) {
                Ok(()) => Status::Active { bind, mechanism: backend.mechanism() },
                Err(reason) => Status::Failed { bind, mechanism: backend.mechanism(), reason },
            },
        };
        &self.status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind() -> Bind {
        Bind::parse("Alt+C").expect("parse")
    }

    #[test]
    fn status_messages_name_the_bind_and_mechanism() {
        let active = Status::Active { bind: bind(), mechanism: "KDE global shortcut" };
        assert_eq!(active.message(), "Active: Alt+C - via KDE global shortcut.");

        let failed = Status::Failed {
            bind: bind(),
            mechanism: "X11 key grab",
            reason: "already used by KWin".into(),
        };
        assert_eq!(
            failed.message(),
            "Alt+C could not be registered (X11 key grab): already used by KWin."
        );
    }
}
