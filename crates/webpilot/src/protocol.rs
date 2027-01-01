//! Wire protocol between CLI client, host, and extension.
//!
//! All shapes derive Serialize/Deserialize so the same types are used on both
//! sides of the IPC boundary — there is no separate "wire" struct that drifts
//! from the in-process type.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::action::Action;
use crate::capture::{CaptureField, CaptureOpts};
use crate::error::WebPilotError;
use crate::snapshot::{DomSnapshot, PageText};
use crate::types::{
    CookieInfo, Dialog, Download, FrameInfo, NetworkEntry, PinState, PolicyKey, SameSite, TabInfo,
};
use crate::wait::WaitCondition;

/// Wire envelope: monotonic id + command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u32,
    pub command: Command,
    /// The tab the command acts in, leaving the pin where it is; without it, the
    /// pinned tab. It travels with the command because callers share the pin: one
    /// that moved the pin first could find it moved again by another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<TabRef>,
}

/// The tab a caller names, `new` or an ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum TabRef {
    /// One that is opened for the URL the command loads.
    New,
    Id(String),
}

impl TabRef {
    /// Whether a command that loads a URL, or does not, can act in it.
    pub fn validate(&self, loads_url: bool) -> Result<(), crate::WebPilotError> {
        if *self == Self::New && !loads_url {
            return Err(crate::WebPilotError::InvalidArgument {
                detail: "a new tab is opened for a URL, and this command loads none: load the URL in a new tab first, then name the tab's ID".into(),
            });
        }
        Ok(())
    }
}

impl From<String> for TabRef {
    fn from(name: String) -> Self {
        match name.as_str() {
            "new" => Self::New,
            _ => Self::Id(name),
        }
    }
}

impl From<TabRef> for String {
    fn from(tab: TabRef) -> Self {
        match tab {
            TabRef::New => "new".into(),
            TabRef::Id(id) => id,
        }
    }
}

impl Request {
    pub fn new(id: u32, command: Command) -> Self {
        Self {
            id,
            command,
            tab: None,
        }
    }
}

/// `Capture` with no `include` defaults to the DOM — the most-used capture and a
/// sensible floor. An empty list yields a useless result (no DOM, no screenshot,
/// no error), so a wire caller that omits the field gets the DOM, matching the
/// CLI surface's own default.
fn default_capture_include() -> Vec<CaptureField> {
    vec![CaptureField::Dom]
}

/// The longest limit a command may set: past `i32::MAX` ms (about 24 days) a
/// page's `setTimeout` overflows and fires at once.
const MAX_TIME_LIMIT_MS: u64 = i32::MAX as u64;

/// All command kinds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Command {
    Capture {
        #[serde(default = "default_capture_include")]
        include: Vec<CaptureField>,
        #[serde(default)]
        opts: CaptureOpts,
        #[serde(default)]
        url: Option<String>,
        /// With `url`: answer OK to a beforeunload the current page raises on
        /// being left, whatever the `accept_dialogs` setting says.
        #[serde(default)]
        accept_dialogs: bool,
        /// With `url`: how long the page may take to load (`time_limit`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Action {
        action: Action,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot_id: Option<String>,
        #[serde(default)]
        capture: bool,
        /// Answer OK to the confirm, prompt and beforeunload dialogs this action
        /// raises, whatever the `accept_dialogs` setting says.
        #[serde(default)]
        accept_dialogs: bool,
        /// How long a page this action loads may take (`time_limit`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Eval {
        code: String,
        /// How long the code may run (`time_limit`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Wait {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        condition: WaitCondition,
        #[serde(default = "default_wait_timeout_ms")]
        timeout_ms: u64,
    },
    WaitCancel {
        request_id: String,
    },
    Status,
    TabList,
    TabSwitch {
        tab_id: String,
    },
    TabNew {
        url: String,
        /// How long the page may take to load (`time_limit`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    TabClose {
        tab_id: String,
    },
    DomSet {
        selector: String,
        property: DomProperty,
        value: String,
    },
    DomGet {
        selector: String,
        property: DomProperty,
    },
    Fetch {
        url: String,
        #[serde(default)]
        method: Option<String>,
        #[serde(default)]
        body: Option<String>,
        /// Request headers as ordered `(name, value)` pairs — passed straight to
        /// `fetch`'s `headers` init. Empty by default: no content type is implied,
        /// so the caller controls it (a JSON body needs an explicit
        /// `content-type: application/json`). `credentials: include` is separate
        /// and always on — `fetch` runs as the page's authenticated session.
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    FrameList,
    FrameSwitch {
        selector: FrameSelector,
    },
    CookieList {
        url: String,
    },
    CookieSet {
        url: String,
        name: String,
        value: String,
        #[serde(default)]
        http_only: bool,
        #[serde(default)]
        secure: bool,
        /// SameSite attribute. Omitted leaves it off so Chrome applies its
        /// default — the read side (`cookie list`) reports it, so a set must be
        /// able to specify it for a faithful round-trip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        same_site: Option<SameSite>,
        /// Absolute expiry as Unix-epoch seconds. Omitted = a session cookie.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires: Option<f64>,
    },
    CookieDelete {
        url: String,
        name: String,
    },
    ConsoleRead {
        /// Only entries with `timestamp >= since` (ms epoch) — the incremental
        /// cursor that lets an agent poll without re-reading or a destructive
        /// `console clear`. Same shape as `NetworkRead`.
        #[serde(default)]
        since: Option<u64>,
    },
    ConsoleClear,
    NetworkStart,
    NetworkRead {
        #[serde(default)]
        since: Option<u64>,
    },
    NetworkClear,
    SessionExport,
    SessionImport {
        data: String,
    },
    Ping,
}

impl Command {
    /// Operation whose effects must be observed if its transport reply is lost.
    /// This classifies execution effects independently of permission gates.
    pub fn unconfirmed_operation(&self) -> Option<String> {
        let operation = match self {
            Self::Action { action, .. } => return Some(action.kind().to_string()),
            Self::Capture { url: Some(_), .. } => "navigate",
            Self::Eval { .. } => "eval",
            Self::Fetch { .. } => "fetch",
            Self::DomSet { .. } => "dom_set",
            Self::TabNew { .. } => "tab_new",
            Self::TabClose { .. } => "tab_close",
            Self::TabSwitch { .. } => "tab_switch",
            Self::FrameSwitch { .. } => "frame_switch",
            Self::CookieSet { .. } => "cookie_set",
            Self::CookieDelete { .. } => "cookie_delete",
            Self::SessionImport { .. } => "session_import",
            Self::ConsoleClear => "console_clear",
            Self::NetworkStart => "network_start",
            Self::NetworkClear => "network_clear",
            Self::Capture { url: None, .. }
            | Self::DomGet { .. }
            | Self::Wait { .. }
            | Self::WaitCancel { .. }
            | Self::Status
            | Self::TabList
            | Self::FrameList
            | Self::CookieList { .. }
            | Self::ConsoleRead { .. }
            | Self::NetworkRead { .. }
            | Self::SessionExport
            | Self::Ping => return None,
        };
        Some(operation.into())
    }

    /// The limit the caller set on this command, in place of the configured one.
    /// Whoever waits for the reply waits this much longer.
    pub fn time_limit(&self) -> Option<Duration> {
        let ms = match self {
            Self::Wait { timeout_ms, .. } => *timeout_ms,
            Self::Capture { timeout_ms, .. }
            | Self::Action { timeout_ms, .. }
            | Self::Eval { timeout_ms, .. }
            | Self::TabNew { timeout_ms, .. } => (*timeout_ms)?,
            _ => return None,
        };
        Some(Duration::from_millis(ms.min(MAX_TIME_LIMIT_MS)))
    }

    pub fn validate(&self) -> Result<(), crate::WebPilotError> {
        if let Self::Action {
            action,
            snapshot_id,
            ..
        } = self
        {
            action.validate(snapshot_id.as_deref())?;
        }
        Ok(())
    }

    /// The URL this command loads into a browsing context: the effect the
    /// `navigate` key gates.
    pub fn loaded_url(&self) -> Option<&str> {
        match self {
            Command::Action {
                action: Action::Navigate { url },
                ..
            }
            | Command::Capture { url: Some(url), .. }
            | Command::TabNew { url, .. } => Some(url),
            _ => None,
        }
    }

    /// The policy key this command is gated by, if any. Drives the single
    /// enforcement point at the transport boundary. Read-only observation
    /// (capture, status, list/read commands) returns `None` — only operations
    /// that mutate page/browser state or move credentials are gated.
    pub fn policy_key(&self) -> Option<PolicyKey> {
        match self {
            Command::Action { action, .. } => Some(PolicyKey::from(action.kind())),
            Command::Eval { .. } => Some(PolicyKey::Eval),
            Command::Fetch { .. } => Some(PolicyKey::Fetch),
            // `set-html` assigns `innerHTML`: agent-supplied markup parsed into
            // the page, and an inline event-handler attribute in it runs JS
            // immediately — `<img src=x onerror=…>` fires on the failed load — a
            // direct, single-call JS-execution sink with the same effect as
            // `eval`. It is therefore gated by `eval`, not `dom_set`: denying
            // `eval` (the least-privilege base) must also deny this, or set-html
            // would reproduce arbitrary JS injection behind a narrower key.
            // `set-text` (textContent, literal) and `set-attr` (one attribute,
            // no immediate execution — an `on*` handler it sets still needs a
            // later click/navigate, themselves gated) stay `dom_set`.
            Command::DomSet { property, .. } => Some(match property {
                DomProperty::Html => PolicyKey::Eval,
                DomProperty::Text | DomProperty::Attr { .. } => PolicyKey::DomSet,
            }),
            Command::TabClose { .. } => Some(PolicyKey::TabClose),
            // `network start` installs its hook by executing JS in the page's MAIN
            // world — agent-initiated code injection, gated by the same key as
            // `eval`. Reading or clearing the captured buffer afterwards is
            // bookkeeping and stays ungated.
            Command::NetworkStart => Some(PolicyKey::Eval),
            // Cookie reads return live session-cookie *values*, so the same
            // `cookie list` key gates both `cookie list` and `cookie get`.
            Command::CookieList { .. } => Some(PolicyKey::CookieList),
            Command::CookieSet { .. } => Some(PolicyKey::CookieSet),
            Command::CookieDelete { .. } => Some(PolicyKey::CookieDelete),
            Command::SessionExport => Some(PolicyKey::SessionExport),
            Command::SessionImport { .. } => Some(PolicyKey::SessionImport),
            // Navigation is keyed by effect, not command name: a `capture --url`
            // and `tab new URL` load a URL into a browsing context exactly as the
            // `navigate` action does, so all three sit behind `navigate`. A
            // URL-less capture only reads the current page and is not gated.
            Command::Capture { url: Some(_), .. } | Command::TabNew { .. } => {
                Some(PolicyKey::Navigate)
            }
            // A predicate runs caller-supplied script, so it sits behind the
            // same gate as `eval`; structural frame selectors do not.
            Command::FrameSwitch {
                selector: FrameSelector::Predicate { .. },
            } => Some(PolicyKey::Eval),
            // Read-only observation: no page/browser mutation, no credential
            // movement. Listed exhaustively (no wildcard) so a newly added
            // privileged command cannot silently default to ungated — the
            // compiler forces every variant to declare its gate.
            Command::Capture { url: None, .. }
            | Command::FrameSwitch { .. }
            | Command::Wait { .. }
            | Command::WaitCancel { .. }
            | Command::Status
            | Command::TabList
            | Command::TabSwitch { .. }
            | Command::DomGet { .. }
            | Command::FrameList
            | Command::ConsoleRead { .. }
            | Command::ConsoleClear
            | Command::NetworkRead { .. }
            | Command::NetworkClear
            | Command::Ping => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DomProperty {
    Html,
    Text,
    Attr { name: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum FrameSelector {
    Main,
    Name { value: String },
    Url { pattern: String },
    Predicate { js: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RunMode {
    Headless,
    Browser,
}

serde_plain::derive_display_from_serialize!(RunMode);

/// The connection and the tab commands act on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusInfo {
    pub connected: bool,
    pub mode: RunMode,
    /// How the reported tab is held; absent while nothing is connected, or in
    /// a reply from a host that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<PinState>,
    /// The pinned tab, or while nothing is pinned the tab the user is viewing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_title: Option<String>,
    /// Chrome version (always populated when `connected`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chrome_version: Option<String>,
    /// WebPilot extension version (browser mode only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
}

fn default_wait_timeout_ms() -> u64 {
    10_000
}

// ── Response ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u32,
    pub result: ResponseData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ResponseData {
    Capture {
        #[serde(skip_serializing_if = "Option::is_none")]
        dom: Option<DomSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<PageText>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accessibility_tree: Option<String>,
        /// The tab the capture was taken in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        screenshot_path: Option<String>,
        /// The size of the saved image, and its pixels per CSS pixel of the page when
        /// that is not one: a position in the image divided by it is a point of the page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screenshot_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screenshot_height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screenshot_scale: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        screenshot_error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pdf_path: Option<String>,
        // Browser mode delivers raw bytes inline (the extension can't write
        // files); the CLI is the single writer and persists these to a path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pdf_b64: Option<String>,
        page_url: String,
        page_title: String,
        /// The page was read after the longest wait for it to settle.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        still_loading: bool,
        /// Files Chrome wrote to disk while this command ran. A navigation that
        /// resolves to an attachment leaves the page where it was, so without
        /// this the agent sees an unchanged snapshot and reads the command as a
        /// no-op — then retries, downloading the file again. Empty on every
        /// command that downloaded nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        downloads: Vec<Download>,
        /// The dialogs the page raised since the previous command, and how each
        /// was answered.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dialogs: Vec<Dialog>,
    },
    Action {
        success: bool,
        /// The tab the action ran in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
        #[serde(skip_serializing_if = "Option::is_none")]
        dom: Option<DomSnapshot>,
        #[serde(skip_serializing_if = "Option::is_none")]
        url_changed: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new_tab: Option<TabInfo>,
        /// Why the requested `--capture` snapshot is absent. The action itself
        /// succeeded — failing the whole command would invite a retry that
        /// re-runs the side effect (a double click), so the capture failure is
        /// reported alongside the success instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_error: Option<String>,
        /// The page asked for a file, and its dialog was closed: nobody is there to
        /// choose in it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        asks_for_file: bool,
        /// The action was done to a control of a page that was still loading after the
        /// longest wait for it: the script that answers may not have run.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        page_was_loading: bool,
        /// Files Chrome wrote to disk while this command ran. A navigation that
        /// resolves to an attachment leaves the page where it was, so without
        /// this the agent sees an unchanged snapshot and reads the command as a
        /// no-op — then retries, downloading the file again. Empty on every
        /// command that downloaded nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        downloads: Vec<Download>,
        /// The dialogs the page raised since the previous command, and how each
        /// was answered.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dialogs: Vec<Dialog>,
    },
    Eval {
        success: bool,
        /// The tab the code ran in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    Wait {
        success: bool,
        /// The condition held when the wait began. Something that was to go away may
        /// then not have come yet.
        #[serde(default)]
        already: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    Status(StatusInfo),
    Tabs {
        tabs: Vec<TabInfo>,
    },
    CommandResult {
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    FetchResult {
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    Frames {
        frames: Vec<FrameInfo>,
        /// `None` when the main frame is active.
        #[serde(skip_serializing_if = "Option::is_none")]
        active_frame_id: Option<String>,
    },
    FrameSwitched {
        success: bool,
        /// `None` when switched back to the main frame.
        #[serde(skip_serializing_if = "Option::is_none")]
        frame_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    Cookies {
        cookies: Vec<CookieInfo>,
    },
    CookieResult {
        success: bool,
        /// How many cookies a `cookie delete` actually removed — same-name
        /// cookies coexist across scopes (domain vs host-only, paths), so the
        /// count makes "all of them" verifiable. Absent for `cookie set`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deleted: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    /// What the page's console holds, as the events by which Chrome tells it. An
    /// object's `description` is its content.
    ConsoleEvents {
        events: Vec<serde_json::Value>,
    },
    NetworkEntries {
        entries: Vec<NetworkEntry>,
        /// The monitor's buffer, which holds 500, is full: older requests may have
        /// been evicted, so one that is missing here may still have been made.
        #[serde(default)]
        truncated: bool,
        /// Whether the recorder was in place before this document's first script,
        /// which is what decides whether an empty buffer means "the page requested
        /// nothing" or "nothing was watching". False for a document built while no
        /// WebPilot process was attached — one loaded between two CLI invocations,
        /// or a popup, which is already loading when its target appears — and
        /// always false in browser mode, which injects at navigation settle. The
        /// recorder stamps it from the null `documentElement` only a document-start
        /// injection sees.
        #[serde(default)]
        covers_load: bool,
    },
    SessionExport {
        path: String,
    },
    SessionResult {
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WebPilotError>,
    },
    Pong,
    Error {
        error: WebPilotError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_with_no_include_defaults_to_dom() {
        // A wire caller (raw IPC, or the host parsing a request) that omits
        // `include` must get the DOM, never a useless empty capture.
        let cmd: Command = serde_json::from_str(r#"{"type":"Capture"}"#).unwrap();
        let Command::Capture { include, .. } = cmd else {
            panic!("expected Capture, got {cmd:?}");
        };
        assert_eq!(include, vec![CaptureField::Dom]);
    }

    #[test]
    fn capture_respects_an_explicit_include() {
        let cmd: Command =
            serde_json::from_str(r#"{"type":"Capture","include":["screenshot"]}"#).unwrap();
        let Command::Capture { include, .. } = cmd else {
            panic!("expected Capture, got {cmd:?}");
        };
        assert_eq!(include, vec![CaptureField::Screenshot]);
    }
}
