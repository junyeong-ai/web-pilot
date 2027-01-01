//! Transport abstraction.
//!
//! Every CLI command — regardless of mode — produces a `protocol::Command`
//! and consumes a `protocol::ResponseData`. The `Transport` trait is the
//! sole boundary between command logic and how those bytes reach Chrome:
//!   - `IpcTransport`   → Unix socket → Native Messaging Host → Extension.
//!   - `LocalTransport` → CDP WebSocket → headless Chrome.
//!
//! With this abstraction, command handlers are written exactly once, in
//! `commands`. What a new `protocol::Command` still needs per mode is the effect
//! itself: an arm in `LocalTransport::send` and a case in the extension's
//! `router.js`. `IpcTransport` only carries it.

pub mod ipc;
pub mod local;
pub(crate) mod local_context;

use anyhow::Result;
use std::sync::atomic::{AtomicU32, Ordering};
use webpilot::WebPilotError;
use webpilot::protocol::{Command, ResponseData, TabRef};

pub use ipc::IpcTransport;
pub use local::LocalTransport;

/// Send a typed `Command`, await typed `ResponseData`. Errors are
/// `WebPilotError` — no message-string inspection on the caller side.
pub trait Transport: Send {
    /// Send the commands that follow to `tab` rather than to the pinned tab, which
    /// stays pinned (`Request::tab`).
    fn act_in(&mut self, tab: Option<TabRef>);

    fn send(
        &mut self,
        command: Command,
    ) -> impl std::future::Future<Output = Result<ResponseData>> + Send;
}

/// Convert a per-variant `Option<WebPilotError>` flag into an error if set.
pub fn lift_error<T>(success: bool, error: Option<WebPilotError>, payload: T) -> Result<T> {
    if !success {
        return Err(error
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("operation failed without error detail")));
    }
    Ok(payload)
}

/// Navigate before another command runs, surfacing navigation failures
/// (`NavigationFailed`/`Timeout`) rather than swallowing them — a pre-step
/// that lands on the wrong page must fail loudly, not profile/record silently.
pub async fn navigate_to<T: Transport>(
    transport: &mut T,
    url: String,
) -> Result<Vec<webpilot::types::Download>> {
    use webpilot::Action;
    match transport
        .send(Command::Action {
            snapshot_id: None,
            action: Action::Navigate { url },
            capture: false,
            accept_dialogs: false,
            timeout_ms: None,
        })
        .await?
    {
        ResponseData::Action {
            success,
            error,
            downloads,
            tab_id: _,
            dom: _,
            url_changed: _,
            new_tab: _,
            capture_error: _,
            asks_for_file: _,
            page_was_loading: _,
            dialogs: _,
        } => lift_error(success, error, downloads),
        ResponseData::Error { error } => Err(error.into()),
        other => Err(anyhow::anyhow!("unexpected navigate response: {other:?}")),
    }
}

/// Monotonic ID generator shared by transport implementations.
#[derive(Default)]
pub(crate) struct IdGen(AtomicU32);

impl IdGen {
    pub fn next(&self) -> u32 {
        let prev = self.0.fetch_add(1, Ordering::Relaxed);
        prev.checked_add(1).unwrap_or(1)
    }
}
