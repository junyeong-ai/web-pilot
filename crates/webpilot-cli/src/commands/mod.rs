pub mod action;
pub mod capture;
pub mod console;
pub mod context;
pub mod cookie;
pub mod device;
pub mod diff;
pub mod dom;
pub mod eval;
pub mod fetch;
pub mod find;
pub mod frame;
pub mod network;
pub mod policy;
pub mod profile;
pub mod record;
pub mod self_cmd;
pub mod session;
pub mod setup;
pub mod status;
pub mod tab;
pub mod uninstall;
pub mod wait;

use std::time::Duration;

use clap::Subcommand;

/// Parse a `--timeout`, given in whole seconds.
fn seconds(value: &str) -> Result<Duration, std::num::ParseIntError> {
    value.parse().map(Duration::from_secs)
}

/// A time limit as the wire carries it.
fn whole_ms(limit: Duration) -> u64 {
    limit.as_millis().try_into().unwrap_or(u64::MAX)
}

#[derive(Subcommand)]
pub enum Command {
    /// Read or picture the page
    Capture(capture::CaptureArgs),
    /// Execute a browser action
    Action(action::ActionArgs),
    /// Evaluate JavaScript in the page context
    Eval(eval::EvalArgs),
    /// Wait until something appears, goes, changes or loads
    Wait(wait::WaitArgs),
    /// List the tabs, or open, close or pin one
    Tab(tab::TabArgs),
    /// List the iframes, or choose the one commands act in
    Frame(frame::FrameArgs),
    /// Read/write DOM elements (innerHTML, textContent, attributes)
    Dom(dom::DomArgs),
    /// Fetch URL using browser session cookies
    Fetch(fetch::FetchArgs),
    /// Compare DOM snapshots or screenshots
    Diff(diff::DiffArgs),
    /// Find elements by role, text, label, placeholder, tag, or the row they are in
    Find(find::FindArgs),
    /// Monitor network requests (fetch/XHR)
    Network(network::NetworkArgs),
    /// Read what the page's console holds
    Console(console::ConsoleArgs),
    /// Export/import session state (cookies, localStorage, sessionStorage)
    Session(session::SessionArgs),
    /// Gate operations (actions, eval, fetch) with allow/deny policies
    Policy(policy::PolicyArgs),
    /// Manage cookies
    Cookie(cookie::CookieArgs),
    /// Emulate device viewport and user agent
    Device(device::DeviceArgs),
    /// CPU performance profiling
    Profile(profile::ProfileArgs),
    /// Record sequential frames for AI analysis
    Record(record::RecordArgs),
    /// Check connection status
    Status,
    /// Manage isolated browser contexts for multi-agent use
    Context(context::ContextArgs),
    /// Install the Claude skill, Chrome extension, and NM host (post-install setup)
    Setup(setup::SetupArgs),
    /// Manage this installation: update or remove it
    #[command(name = "self")]
    SelfCmd(self_cmd::SelfArgs),
    /// Retained spelling of `self uninstall`, kept working for installed copies
    /// of `scripts/uninstall.sh` that invoke it.
    #[command(hide = true)]
    Uninstall(uninstall::UninstallArgs),
    /// Run as an MCP server over stdio for AI-agent hosts
    Mcp(crate::mcp::McpArgs),
    /// Stop the entire headless Chrome session. Use `context close NAME` to close one context.
    Quit,
}
