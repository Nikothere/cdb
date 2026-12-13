//! Stand-in for platforms this app has no activation code for: the window
//! manager's own behaviour is then all there is.

use std::sync::Arc;

pub struct WindowFocus;

impl WindowFocus {
    pub fn start(_on_deactivated: impl Fn() + Send + 'static) -> Option<Arc<Self>> {
        None
    }

    pub fn activate_self(&self, _timestamp: u32) {}

    pub fn activate_previous(&self) {}
}
