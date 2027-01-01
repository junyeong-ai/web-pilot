//! Structured error type for WebPilot.
//!
//! Each variant carries the data needed to render AI-friendly guidance via
//! `Display`. There is no message-string parsing anywhere — guidance is
//! computed from typed fields, so it remains stable across translations,
//! reformatting, or refactors.
//!
//! Wire format:
//!   `{ "code": "ElementNotFound", "message": "...", ...data }`
//! where `code` is the discriminator and `...data` are variant-specific
//! fields. `WireError` is the on-wire shim; `WebPilotError::from_wire`
//! reconstructs the typed variant tolerantly.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::line_safe;

/// `ElementNotFound` guidance: a populated page names its valid range; an
/// empty one says so plainly — "[1]-[0]" would be a nonsensical empty range.
fn element_not_found_text(requested: u32, available: u32) -> String {
    if available == 0 {
        format!(
            "Element [{requested}] not found — the page has no interactive elements. Capture the page again."
        )
    } else {
        format!(
            "Element [{requested}] not found (page has [1]-[{available}]). Capture the page again for current indices."
        )
    }
}

fn closed_tab_text(pinned_tab: Option<&str>) -> String {
    let now = match pinned_tab {
        Some(tab) => format!("commands act on tab {} again", line_safe(tab)),
        None => "no open tab is pinned".into(),
    };
    format!("The tab opened for it was closed; {now}.")
}

/// Structured error type. Use `Display` for AI-friendly guidance.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WebPilotError {
    #[error("{}", element_not_found_text(*.requested, *.available))]
    ElementNotFound { requested: u32, available: u32 },

    #[error(
        "Element [{index}] belongs to an outdated snapshot: a newer capture, a navigation to another document, or a change to the element invalidated it. Capture the page again and act with the new snapshot ID."
    )]
    StaleSnapshot { index: u32 },

    #[error(
        "Nothing in the current frame matches {selector}. Capture the page again; wait for an element that is still rendering, or switch into the frame that holds it."
    )]
    SelectorNotFound { selector: String },

    /// No control of the page matches what `find` was given, nor came while it looked.
    /// `hint` says what kept one that comes close from matching.
    #[error(
        "No control matches {filter}. {}.",
        .hint.as_deref().unwrap_or("None came while find looked either. It looks only for what can be pressed or filled; capture --include text reads everything else")
    )]
    NoMatch {
        filter: String,
        hint: Option<String>,
    },

    #[error("{kind} timed out after {elapsed_ms}ms")]
    Timeout { kind: String, elapsed_ms: u64 },

    #[error(
        "Execution outcome unknown for {operation}: {reason}. Observe the page before retrying; the operation may already have run."
    )]
    OutcomeUnknown { operation: String, reason: String },

    #[error("Navigation failed: {url}: {reason}")]
    NavigationFailed { url: String, reason: String },

    /// A URL load that had opened a tab for itself failed with `cause`.
    #[error("{cause}. {}", closed_tab_text(.pinned_tab.as_deref()))]
    NewTabClosed {
        cause: Box<WebPilotError>,
        closed_tab: String,
        /// The tab commands act on again, when it is still open.
        pinned_tab: Option<String>,
    },

    #[error("No web page open. Navigate to a URL first.")]
    NoPage,

    #[error("Frame not found: {selector}. List the page's frames to pick one.")]
    FrameNotFound { selector: String },

    #[error("Invalid argument: {detail}")]
    InvalidArgument { detail: String },

    #[error("Bridge not loaded. Capturing the page loads it.")]
    BridgeUnavailable,

    #[error("Chrome connection lost: {detail}. Check the browser session before retrying.")]
    ConnectionLost { detail: String },

    #[error(
        "Extension v{extension} does not match this binary's bundled v{expected}. Reinstall: webpilot setup extension, then reload it at your browser's extensions page"
    )]
    VersionMismatch { extension: String, expected: String },

    #[error("Blocked by policy: {operation}. Check: webpilot policy list")]
    PolicyDenied { operation: String },

    #[error("Tab not found: {tab_id}. List the open tabs and switch to one, or open a new tab.")]
    TabNotFound { tab_id: String },

    #[error(
        "Tab {tab_id} is not responding: a dialog it raised while no command was attached, or a script that has not finished, holds it. Close that tab and continue in another one."
    )]
    TabUnresponsive { tab_id: String },

    #[error(
        "No tab is pinned yet: take a snapshot of the page to work on, open a new tab, or switch to one."
    )]
    NoPinnedTab,

    #[error("Context not found: {name}. List: webpilot context list")]
    ContextNotFound { name: String },

    #[error(
        "Context '{name}' is in use by another live process and was not closed. Stop that session first, then retry."
    )]
    ContextInUse { name: String },

    #[error("Cookie not found: {name}. List: webpilot cookie list URL")]
    CookieNotFound { name: String },

    #[error("Session error: {detail}")]
    Session { detail: String },

    #[error("{detail}")]
    Other { detail: String },
}

impl WebPilotError {
    pub fn with_unknown_outcome(self, operation: impl Into<String>) -> Self {
        if matches!(self, Self::Timeout { .. } | Self::ConnectionLost { .. }) {
            Self::OutcomeUnknown {
                operation: operation.into(),
                reason: self.to_string(),
            }
        } else {
            self
        }
    }

    /// Stable CLI exit code per error kind.
    pub fn exit_code(&self) -> i32 {
        use WebPilotError as E;
        match self {
            E::ElementNotFound { .. }
            | E::StaleSnapshot { .. }
            | E::SelectorNotFound { .. }
            | E::NoMatch { .. }
            | E::TabNotFound { .. }
            | E::NoPinnedTab
            | E::ContextNotFound { .. }
            | E::CookieNotFound { .. }
            | E::FrameNotFound { .. } => 4,
            E::Timeout { .. } | E::TabUnresponsive { .. } => 5,
            E::OutcomeUnknown { .. } => 9,
            E::PolicyDenied { .. } => 6,
            E::ConnectionLost { .. } | E::BridgeUnavailable | E::VersionMismatch { .. } => 3,
            E::InvalidArgument { .. } => 7,
            E::NavigationFailed { .. } | E::NoPage => 8,
            E::NewTabClosed { cause, .. } => cause.exit_code(),
            E::Session { .. } | E::Other { .. } | E::ContextInUse { .. } => 1,
        }
    }

    /// PascalCase code identifier (matches wire `code` field).
    pub fn code(&self) -> &'static str {
        use WebPilotError as E;
        match self {
            E::ElementNotFound { .. } => "ElementNotFound",
            E::StaleSnapshot { .. } => "StaleSnapshot",
            E::VersionMismatch { .. } => "VersionMismatch",
            E::SelectorNotFound { .. } => "SelectorNotFound",
            E::NoMatch { .. } => "NoMatch",
            E::Timeout { .. } => "Timeout",
            E::OutcomeUnknown { .. } => "OutcomeUnknown",
            E::NavigationFailed { .. } => "NavigationFailed",
            E::NewTabClosed { cause, .. } => cause.code(),
            E::NoPage => "NoPage",
            E::FrameNotFound { .. } => "FrameNotFound",
            E::InvalidArgument { .. } => "InvalidArgument",
            E::BridgeUnavailable => "BridgeUnavailable",
            E::ConnectionLost { .. } => "ConnectionLost",
            E::PolicyDenied { .. } => "PolicyDenied",
            E::TabNotFound { .. } => "TabNotFound",
            E::TabUnresponsive { .. } => "TabUnresponsive",
            E::NoPinnedTab => "NoPinnedTab",
            E::ContextNotFound { .. } => "ContextNotFound",
            E::ContextInUse { .. } => "ContextInUse",
            E::CookieNotFound { .. } => "CookieNotFound",
            E::Session { .. } => "Session",
            E::Other { .. } => "Other",
        }
    }

    /// Reconstruct a typed variant from the on-wire shape.
    /// Unknown codes map to `Other { detail: message }` — never fail to parse.
    pub fn from_wire(mut w: WireError) -> Self {
        if let Some(closed_tab) = w.data.remove("closed_tab") {
            let pinned_tab = w.data.remove("pinned_tab");
            return Self::NewTabClosed {
                cause: Box::new(Self::from_wire(w)),
                closed_tab: closed_tab.as_str().unwrap_or_default().to_owned(),
                pinned_tab: pinned_tab.and_then(|id| id.as_str().map(str::to_owned)),
            };
        }
        let f = &w.data;
        let str_field = |k: &str| f.get(k).and_then(|v| v.as_str()).map(str::to_owned);
        let u32_field = |k: &str| f.get(k).and_then(|v| v.as_u64()).map(|v| v as u32);
        let u64_field = |k: &str| f.get(k).and_then(|v| v.as_u64());

        match w.code.as_str() {
            "ElementNotFound" => Self::ElementNotFound {
                requested: u32_field("requested").unwrap_or(0),
                available: u32_field("available").unwrap_or(0),
            },
            "StaleSnapshot" => Self::StaleSnapshot {
                index: u32_field("index").unwrap_or(0),
            },
            "VersionMismatch" => Self::VersionMismatch {
                extension: str_field("extension").unwrap_or_default(),
                expected: str_field("expected").unwrap_or_default(),
            },
            "SelectorNotFound" => Self::SelectorNotFound {
                selector: str_field("selector").unwrap_or(w.message),
            },
            "NoMatch" => Self::NoMatch {
                filter: str_field("filter").unwrap_or(w.message),
                hint: str_field("hint"),
            },
            "Timeout" => Self::Timeout {
                kind: str_field("kind").unwrap_or_else(|| "operation".into()),
                elapsed_ms: u64_field("elapsed_ms").unwrap_or(0),
            },
            "OutcomeUnknown" => Self::OutcomeUnknown {
                operation: str_field("operation").unwrap_or_default(),
                reason: str_field("reason").unwrap_or(w.message),
            },
            "NavigationFailed" => Self::NavigationFailed {
                url: str_field("url").unwrap_or_default(),
                reason: str_field("reason").unwrap_or(w.message),
            },
            "NoPage" => Self::NoPage,
            "FrameNotFound" => Self::FrameNotFound {
                selector: str_field("selector").unwrap_or(w.message),
            },
            // The bridge quotes the page here: an option's value, or the name of
            // the element that covers a click target.
            "InvalidArgument" => Self::InvalidArgument {
                detail: line_safe(&str_field("detail").unwrap_or(w.message)).into_owned(),
            },
            "BridgeUnavailable" => Self::BridgeUnavailable,
            "ConnectionLost" => Self::ConnectionLost {
                detail: str_field("detail").unwrap_or(w.message),
            },
            "PolicyDenied" => Self::PolicyDenied {
                operation: str_field("operation").unwrap_or(w.message),
            },
            "TabNotFound" => Self::TabNotFound {
                tab_id: str_field("tab_id").unwrap_or(w.message),
            },
            "TabUnresponsive" => Self::TabUnresponsive {
                tab_id: str_field("tab_id").unwrap_or(w.message),
            },
            "NoPinnedTab" => Self::NoPinnedTab,
            "ContextNotFound" => Self::ContextNotFound {
                name: str_field("name").unwrap_or(w.message),
            },
            "ContextInUse" => Self::ContextInUse {
                name: str_field("name").unwrap_or(w.message),
            },
            "CookieNotFound" => Self::CookieNotFound {
                name: str_field("name").unwrap_or(w.message),
            },
            "Session" | "SessionError" => Self::Session {
                detail: str_field("detail").unwrap_or(w.message),
            },
            _ => Self::Other { detail: w.message },
        }
    }

    /// Project to wire shape for protocol responses.
    pub fn to_wire(&self) -> WireError {
        use WebPilotError as E;
        if let E::NewTabClosed {
            cause,
            closed_tab,
            pinned_tab,
        } = self
        {
            let mut wire = cause.to_wire();
            wire.message = self.to_string();
            wire.data
                .insert("closed_tab".into(), closed_tab.as_str().into());
            wire.data
                .insert("pinned_tab".into(), pinned_tab.as_deref().into());
            return wire;
        }
        let mut data = serde_json::Map::new();
        let mut put = |k: &str, v: serde_json::Value| {
            data.insert(k.into(), v);
        };
        match self {
            E::ElementNotFound {
                requested,
                available,
            } => {
                put("requested", (*requested).into());
                put("available", (*available).into());
            }
            E::StaleSnapshot { index } => put("index", (*index).into()),
            E::VersionMismatch {
                extension,
                expected,
            } => {
                put("extension", extension.clone().into());
                put("expected", expected.clone().into());
            }
            E::SelectorNotFound { selector } => put("selector", selector.clone().into()),
            E::NoMatch { filter, hint } => {
                put("filter", filter.clone().into());
                if let Some(hint) = hint {
                    put("hint", hint.clone().into());
                }
            }
            E::Timeout { kind, elapsed_ms } => {
                put("kind", kind.clone().into());
                put("elapsed_ms", (*elapsed_ms).into());
            }
            E::OutcomeUnknown { operation, reason } => {
                put("operation", operation.clone().into());
                put("reason", reason.clone().into());
            }
            E::NavigationFailed { url, reason } => {
                put("url", url.clone().into());
                put("reason", reason.clone().into());
            }
            E::FrameNotFound { selector } => put("selector", selector.clone().into()),
            E::PolicyDenied { operation } => put("operation", operation.clone().into()),
            E::TabNotFound { tab_id } | E::TabUnresponsive { tab_id } => {
                put("tab_id", tab_id.clone().into())
            }
            E::ContextNotFound { name } => put("name", name.clone().into()),
            E::ContextInUse { name } => put("name", name.clone().into()),
            E::CookieNotFound { name } => put("name", name.clone().into()),
            // The detail-carrying variants whose Display PREFIXES `detail`
            // ("Invalid argument: …", "Chrome connection lost: …", "Session
            // error: …") must round-trip the RAW detail, not just the formatted
            // `message`: `from_wire` rebuilds `detail` and Display re-prefixes it,
            // so without the raw field the prefix would double on every hop.
            E::InvalidArgument { detail }
            | E::ConnectionLost { detail }
            | E::Session { detail } => put("detail", detail.clone().into()),
            _ => {}
        }
        WireError {
            code: self.code().to_owned(),
            message: self.to_string(),
            data,
        }
    }
}

impl From<WireError> for WebPilotError {
    fn from(w: WireError) -> Self {
        Self::from_wire(w)
    }
}

/// On-wire error shape. `code` discriminates; `data` carries typed fields
/// (flattened into the JSON object alongside `code` and `message`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(flatten)]
    pub data: serde_json::Map<String, serde_json::Value>,
}

impl Serialize for WebPilotError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_wire().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WebPilotError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_wire(WireError::deserialize(deserializer)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncertain_outcomes_round_trip_and_require_observation() {
        let error = WebPilotError::Timeout {
            kind: "Runtime.evaluate".into(),
            elapsed_ms: 500,
        }
        .with_unknown_outcome("click");
        assert_eq!(error.exit_code(), 9);
        assert_eq!(error.code(), "OutcomeUnknown");
        assert_eq!(WebPilotError::from_wire(error.to_wire()), error);
        let absent = WebPilotError::StaleSnapshot { index: 1 };
        assert_eq!(absent.clone().with_unknown_outcome("click"), absent);
    }

    #[test]
    fn element_not_found_message_carries_data() {
        let e = WebPilotError::ElementNotFound {
            requested: 5,
            available: 3,
        };
        let s = e.to_string();
        assert!(s.contains("[5]"));
        assert!(s.contains("[1]-[3]"));
        assert_eq!(e.exit_code(), 4);
    }

    #[test]
    fn element_not_found_on_an_empty_page_says_so_not_an_empty_range() {
        let e = WebPilotError::ElementNotFound {
            requested: 1,
            available: 0,
        };
        let s = e.to_string();
        assert!(
            s.contains("no interactive elements"),
            "an empty page must be named plainly: {s}"
        );
        assert!(
            !s.contains("[1]-[0]"),
            "never render the nonsensical empty range: {s}"
        );
    }

    #[test]
    fn from_wire_round_trips_known_code() {
        let original = WebPilotError::ElementNotFound {
            requested: 7,
            available: 4,
        };
        let wire = original.to_wire();
        let json = serde_json::to_value(&wire).unwrap();
        assert_eq!(json["code"], "ElementNotFound");
        assert_eq!(json["requested"], 7);
        assert_eq!(json["available"], 4);

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, original);
    }

    #[test]
    fn detail_variants_round_trip_without_doubling_the_display_prefix() {
        // The host emits e.g. `InvalidArgument { detail: "command is too large" }`;
        // its wire `message` is the Display "Invalid argument: command is too
        // large". `from_wire` must rebuild the RAW detail (carried as the `detail`
        // field) so Display prefixes exactly once — never "Invalid argument:
        // Invalid argument: …" on a wire hop (e.g. the NM host's size guard).
        for original in [
            WebPilotError::InvalidArgument {
                detail: "command is too large".into(),
            },
            WebPilotError::ConnectionLost {
                detail: "socket closed".into(),
            },
            WebPilotError::Session {
                detail: "no session".into(),
            },
        ] {
            let displayed_once = original.to_string();
            let recovered = WebPilotError::from_wire(original.to_wire());
            assert_eq!(
                recovered.to_string(),
                displayed_once,
                "wire round-trip must not double the Display prefix"
            );
        }
    }

    #[test]
    fn page_text_quoted_in_an_error_cannot_forge_a_line() {
        let wire: WireError = serde_json::from_value(serde_json::json!({
            "code": "InvalidArgument",
            "message": "",
            "detail": "covered by div \"x\n[1] button\u{202e}\"",
        }))
        .unwrap();
        assert_eq!(
            WebPilotError::from_wire(wire).to_string(),
            "Invalid argument: covered by div \"x [1] button \""
        );
    }

    #[test]
    fn policy_denied_carries_operation_field() {
        let original = WebPilotError::PolicyDenied {
            operation: "eval".into(),
        };
        let json = serde_json::to_value(original.to_wire()).unwrap();
        assert_eq!(json["code"], "PolicyDenied");
        assert_eq!(json["operation"], "eval");

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, original);
        assert_eq!(recovered.exit_code(), 6);
    }

    #[test]
    fn stale_snapshot_round_trips_with_exit_4() {
        let original = WebPilotError::StaleSnapshot { index: 9 };
        let json = serde_json::to_value(original.to_wire()).unwrap();
        assert_eq!(json["code"], "StaleSnapshot");
        assert_eq!(json["index"], 9);

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, original);
        assert_eq!(recovered.exit_code(), 4);
    }

    #[test]
    fn tab_unresponsive_round_trips_with_exit_5() {
        let original = WebPilotError::TabUnresponsive {
            tab_id: "T1".into(),
        };
        let json = serde_json::to_value(original.to_wire()).unwrap();
        assert_eq!(json["code"], "TabUnresponsive");
        assert_eq!(json["tab_id"], "T1");

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, original);
        assert_eq!(recovered.exit_code(), 5);
    }

    #[test]
    fn a_closed_new_tab_keeps_the_failure_it_closed_for() {
        for pinned_tab in [Some("7".to_owned()), None] {
            let original = WebPilotError::NewTabClosed {
                cause: Box::new(WebPilotError::Timeout {
                    kind: "navigation".into(),
                    elapsed_ms: 15_000,
                }),
                closed_tab: "9".into(),
                pinned_tab,
            };
            let json = serde_json::to_value(original.to_wire()).unwrap();
            assert_eq!(json["code"], "Timeout");
            assert_eq!(json["closed_tab"], "9");
            assert_eq!(original.exit_code(), 5);
            let recovered: WebPilotError = serde_json::from_value(json).unwrap();
            assert_eq!(recovered, original);
        }
    }

    #[test]
    fn no_pinned_tab_round_trips_with_exit_4() {
        let json = serde_json::to_value(WebPilotError::NoPinnedTab.to_wire()).unwrap();
        assert_eq!(json["code"], "NoPinnedTab");

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, WebPilotError::NoPinnedTab);
        assert_eq!(recovered.exit_code(), 4);
    }

    #[test]
    fn version_mismatch_round_trips_with_exit_3() {
        let original = WebPilotError::VersionMismatch {
            extension: "1.0.0".into(),
            expected: "2.0.0".into(),
        };
        let json = serde_json::to_value(original.to_wire()).unwrap();
        assert_eq!(json["code"], "VersionMismatch");
        assert_eq!(json["extension"], "1.0.0");
        assert_eq!(json["expected"], "2.0.0");

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, original);
        assert_eq!(recovered.exit_code(), 3);
    }

    #[test]
    fn context_in_use_round_trips_with_exit_1() {
        let original = WebPilotError::ContextInUse {
            name: "agent-2".into(),
        };
        let json = serde_json::to_value(original.to_wire()).unwrap();
        assert_eq!(json["code"], "ContextInUse");
        assert_eq!(json["name"], "agent-2");

        let recovered: WebPilotError = serde_json::from_value(json).unwrap();
        assert_eq!(recovered, original);
        assert_eq!(recovered.exit_code(), 1);
    }

    #[test]
    fn from_wire_handles_unknown_code_via_other() {
        let json = serde_json::json!({"code": "MysteryCode", "message": "boom"});
        let e: WebPilotError = serde_json::from_value(json).unwrap();
        assert!(matches!(e, WebPilotError::Other { .. }));
        assert_eq!(e.to_string(), "boom");
    }

    #[test]
    fn exit_codes_partition_kinds() {
        let e = WebPilotError::Timeout {
            kind: "wait".into(),
            elapsed_ms: 1000,
        };
        assert_eq!(e.exit_code(), 5);

        let e = WebPilotError::InvalidArgument {
            detail: "bad".into(),
        };
        assert_eq!(e.exit_code(), 7);
    }
}
