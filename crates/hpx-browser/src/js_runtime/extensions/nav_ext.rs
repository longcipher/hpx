//! Script-initiated navigation (`location.href = ...`).
//!
//! The JS side records the target URL here; the page consumes it after the
//! current script/event-loop turn settles and performs a real navigation.

use deno_core::{OpState, op2};

use crate::js_runtime::state::DomState;

/// Pending navigation requested by script.
#[derive(Default)]
pub struct NavState {
    pending: Option<String>,
}

impl NavState {
    /// Create an empty navigation state.
    #[must_use]
    pub const fn new() -> Self {
        Self { pending: None }
    }

    /// Take the pending URL, leaving the state empty.
    pub fn take(&mut self) -> Option<String> {
        self.pending.take()
    }
}

#[op2(fast)]
pub(crate) fn op_nav_request(state: &mut OpState, #[string] url: String) {
    let base = state.borrow::<DomState>().base_url.clone();
    let resolved = match url::Url::parse(&url) {
        Ok(parsed) => parsed,
        Err(_) => match base.and_then(|base| base.join(&url).ok()) {
            Some(joined) => joined,
            None => return,
        },
    };
    // `javascript:` URLs execute in the current realm; they are not
    // navigations and must not tear down the document.
    if resolved.scheme() == "javascript" {
        return;
    }
    state.borrow_mut::<NavState>().pending = Some(resolved.to_string());
}

deno_core::extension!(nav_extension, ops = [op_nav_request],);
