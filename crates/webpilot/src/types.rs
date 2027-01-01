//! Data shapes shared between CLI, host, and extension: DOM, cookies, console,
//! network, frames, tabs, policy. Error types live in `crate::error`; action
//! types in `crate::action`.

use crate::action::ActionKind;
use serde::{Deserialize, Serialize};

// ── Console ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleLevel {
    Log,
    Error,
    Warn,
    Info,
    Debug,
}

serde_plain::derive_display_from_serialize!(ConsoleLevel);
serde_plain::derive_fromstr_from_deserialize!(ConsoleLevel);

/// What produced an entry. `Level` is the console API's own taxonomy, so an
/// uncaught error — which the console shows but no `console.*` call made — needs
/// its own discriminator rather than being flattened into `error` and told apart
/// by reading the message. The browser reports each of these to its console and
/// so does the monitor; `console` is the only one an agent can attribute to a
/// deliberate `console.*` call.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleSource {
    Console,
    /// An exception that reached the top of the stack.
    Exception,
    /// A promise rejection nothing handled.
    Rejection,
}

serde_plain::derive_display_from_serialize!(ConsoleSource);
serde_plain::derive_fromstr_from_deserialize!(ConsoleSource);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsoleEntry {
    pub source: ConsoleSource,
    pub level: ConsoleLevel,
    pub message: String,
    pub timestamp: u64,
}

impl ConsoleEntry {
    /// The row's label: the source when it names something more specific than a
    /// `console.*` call, otherwise the level. An uncaught error and a
    /// `console.error` are both `error`-level, and only this tells them apart in
    /// the text an agent reads.
    pub fn label(&self) -> String {
        match self.source {
            ConsoleSource::Console => self.level.to_string(),
            other => other.to_string(),
        }
    }
}

// ── Cookies ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SameSite {
    Strict,
    Lax,
    /// Chrome's cookies API uses "no_restriction" for SameSite=None.
    #[serde(alias = "no_restriction")]
    None,
    Unspecified,
}

// `cookie set --same-site lax` parses through the same wire spelling the JSON
// uses — one source, no hand-written match.
serde_plain::derive_display_from_serialize!(SameSite);
serde_plain::derive_fromstr_from_deserialize!(SameSite);

/// CHIPS cookie partition key — the top-level site a partitioned cookie is
/// keyed under, the shape CDP (`Network.CookiePartitionKey`) and
/// `chrome.cookies` (`CookiePartitionKey`) share.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartitionKey {
    pub top_level_site: String,
    /// Whether the cookie was set under a cross-site ancestor frame — part of
    /// the key in both APIs. Default false matches the common shape.
    #[serde(default)]
    pub has_cross_site_ancestor: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookieInfo {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    pub same_site: SameSite,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration: Option<f64>,
    /// Host-only scope: the cookie applies to exactly its host, never
    /// subdomains. Carried through session export/import so a round-trip can't
    /// silently widen a host-only auth cookie to its parent domain. Default
    /// false keeps an older session file (without the field) importing as a
    /// domain cookie, unchanged.
    #[serde(default)]
    pub host_only: bool,
    /// CHIPS partition key — present only for a partitioned cookie. Chrome
    /// keys cookie IDENTITY by partition, so dropping this on a session
    /// round-trip would re-import an unpartitioned twin the partitioned
    /// (embedded) context never sends, under a clean success. Absent for
    /// regular cookies and in older session files (which import unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<PartitionKey>,
}

// ── Policy ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PolicyVerdict {
    Allow,
    Deny,
}

serde_plain::derive_display_from_serialize!(PolicyVerdict);
serde_plain::derive_fromstr_from_deserialize!(PolicyVerdict);

/// A policy-gated operation, keyed by *effect* rather than by command name, so
/// every surface that produces the effect is gated by one key. Superset of
/// [`ActionKind`] plus:
/// - `eval` — run code in the page's MAIN world. Covers caller-supplied script
///   (`eval`, the `frame switch` predicate) *and* the fixed monitoring hooks
///   `console start` / `network start` install, since both execute
///   agent-initiated JS in the page exactly as `eval=deny` means to forbid.
/// - `fetch` — issue a credentialed page-context request.
/// - `navigate` — load a URL into a browsing context: the `navigate` action,
///   `capture --url`, and `tab new URL` all sit behind this one key.
/// - `dom_set` — page mutation.
/// - `tab_close` — destroy a tab.
/// - `cookie_set` / `cookie_delete` — cookie-jar mutation.
/// - `cookie_list` — read cookie *values* (session tokens), a credential-read
///   surface, so it is gated even though it is read-only.
/// - `session_export` / `session_import` — credential egress / ingress.
///
/// Read-only observation of non-secret page state (capture without a URL, find,
/// `dom get`) and bookkeeping on WebPilot's own capture buffers (console /
/// network read & clear) are intentionally ungated. Shares the snake_case wire
/// string space of `ActionKind`, so every key is looked up identically in both
/// transport modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKey {
    Click,
    Type,
    KeyPress,
    Navigate,
    Back,
    Forward,
    Reload,
    Scroll,
    ScrollTo,
    Hover,
    Focus,
    Select,
    Upload,
    Drag,
    Eval,
    Fetch,
    DomSet,
    TabClose,
    CookieList,
    CookieSet,
    CookieDelete,
    SessionExport,
    SessionImport,
    /// Device emulation (`device set`/`preset`/`reset`): changes the viewport and,
    /// notably, the user agent the page sees — a spoofing effect a `default deny`
    /// policy must be able to forbid. Headless-only (browser mode has no `device`),
    /// so it never appears on the wire `Command` surface; enforced directly at the
    /// `device` command's CDP sink.
    Device,
    /// Disposing a browser context (`context close [--all]`): destroys the
    /// context and every tab in it — a strictly more destructive effect than
    /// `tab_close` (which IS gated), and `--all` can wipe OTHER agents' contexts.
    /// A `default deny` policy must be able to forbid it. Headless-only (contexts
    /// are headless's multi-agent mechanism); enforced at the command's sink.
    ContextClose,
    /// Writing a downloaded file to disk. A download is a side effect of a
    /// navigation, not a command of its own — a link click, a `capture --url`
    /// onto an attachment response, or page JS can all start one — so it is
    /// gated at the browser rather than at a command: the verdict selects
    /// Chrome's own download behavior (`deny` refuses the transfer outright,
    /// `allowAndName` accepts it into WebPilot's artifact root). That makes the
    /// deny a real block, not an after-the-fact cancellation.
    Download,
}

impl PolicyKey {
    /// Every variant, in declaration order — the single source the `policy`
    /// command builds its "valid operations" guidance from, so the help text can
    /// never drift from the enum (an added key is missing from the guidance, an
    /// removed one lingers). Kept honest by `policy_key_all_lists_every_variant`.
    pub const ALL: [PolicyKey; 26] = [
        Self::Click,
        Self::Type,
        Self::KeyPress,
        Self::Navigate,
        Self::Back,
        Self::Forward,
        Self::Reload,
        Self::Scroll,
        Self::ScrollTo,
        Self::Hover,
        Self::Focus,
        Self::Select,
        Self::Upload,
        Self::Drag,
        Self::Eval,
        Self::Fetch,
        Self::DomSet,
        Self::TabClose,
        Self::CookieList,
        Self::CookieSet,
        Self::CookieDelete,
        Self::SessionExport,
        Self::SessionImport,
        Self::Device,
        Self::ContextClose,
        Self::Download,
    ];
}

impl From<ActionKind> for PolicyKey {
    fn from(kind: ActionKind) -> Self {
        match kind {
            ActionKind::Click => Self::Click,
            ActionKind::Type => Self::Type,
            ActionKind::KeyPress => Self::KeyPress,
            ActionKind::Navigate => Self::Navigate,
            ActionKind::Back => Self::Back,
            ActionKind::Forward => Self::Forward,
            ActionKind::Reload => Self::Reload,
            ActionKind::Scroll => Self::Scroll,
            ActionKind::ScrollTo => Self::ScrollTo,
            ActionKind::Hover => Self::Hover,
            ActionKind::Focus => Self::Focus,
            ActionKind::Select => Self::Select,
            ActionKind::Upload => Self::Upload,
            ActionKind::Drag => Self::Drag,
        }
    }
}

serde_plain::derive_display_from_serialize!(PolicyKey);
serde_plain::derive_fromstr_from_deserialize!(PolicyKey);

// ── Tabs ─────────────────────────────────────────────────────────────────────

/// How the tab commands act on was chosen. Browser mode shares Chrome with its
/// user, so it tells a tab the agent took on purpose from one it only borrowed
/// to read; every headless tab is the session's own.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PinState {
    /// A tab the agent opened or switched to: a URL loads in it.
    Own,
    /// The tab the user was viewing, borrowed by a read while nothing was
    /// pinned. Commands act on it, but loading a URL opens a new tab instead.
    Borrowed,
    /// Nothing is pinned (browser mode, before first use or after `tab close`
    /// closed the pinned tab): a read borrows the tab the user is viewing,
    /// loading a URL opens a new tab, and any other command needs one of the two.
    Unpinned,
    /// The pinned tab is gone. Browser mode reports `TabNotFound` until another
    /// tab is chosen; headless reports it once, then moves to a surviving tab.
    Closed,
    /// The pinned tab does not respond (headless): a dialog it raised while no
    /// command was attached, or a script that has not finished, holds it.
    /// Commands that act on it fail `TabUnresponsive`.
    Unresponsive,
}

serde_plain::derive_display_from_serialize!(PinState);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabInfo {
    #[serde(deserialize_with = "deserialize_id_as_string")]
    pub id: String,
    pub url: String,
    pub title: String,
    /// The tab commands act on.
    #[serde(default)]
    pub pinned: bool,
    /// The tab the user is viewing: the active tab of the last focused window.
    /// Always false in headless, which has no viewer.
    #[serde(default)]
    pub viewed: bool,
}

impl TabInfo {
    /// What an action that opened this tab says about it.
    pub fn opened_line(&self) -> String {
        let next = if self.pinned {
            "later commands act there"
        } else {
            "not pinned: a command acts there when it names the tab"
        };
        format!(
            "New tab {} opened: {} ({next})",
            line_safe(&self.id),
            line_safe_clip(&self.url, 200)
        )
    }
}

fn deserialize_id_as_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;
    struct V;
    impl<'de> de::Visitor<'de> for V {
        type Value = String;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string or integer")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<String, E> {
            Ok(v)
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<String, E> {
            Ok(v.to_string())
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<String, E> {
            Ok(v.to_string())
        }
    }
    deserializer.deserialize_any(V)
}

// ── Frame ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameInfo {
    /// Opaque per-mode frame identifier (CDP hex hash in headless, integer
    /// stringified in browser mode). Treat as a token to round-trip back to
    /// `frame switch`; do not parse.
    pub frame_id: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_frame_id: Option<String>,
    pub is_main: bool,
}

// ── Network ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkEntry {
    #[serde(rename = "type")]
    pub req_type: String,
    pub url: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub duration_ms: f64,
    pub timestamp: u64,
}

// ── Dialogs ──────────────────────────────────────────────────────────────────

/// A JavaScript dialog the page raised while WebPilot drove it, and how it was
/// answered. A dialog left to the browser would block the page until someone
/// answered it, so WebPilot answers each one — confirm, prompt and
/// beforeunload by the `accept_dialogs` setting or the action's own
/// `--accept-dialogs` — and reports it, since a dismissed "Delete?" leaves no
/// other trace of why the click changed nothing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Dialog {
    #[serde(rename = "type")]
    pub kind: DialogKind,
    /// The page's own text: empty for `beforeunload`, whose wording the browser
    /// supplies.
    pub message: String,
    /// Whether it was answered OK. An alert has no other answer.
    pub accepted: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    /// "Leave site?" — asked before the page unloads, when it has unsaved state.
    Beforeunload,
}
serde_plain::derive_display_from_serialize!(DialogKind);

impl Dialog {
    /// One agent-facing line, shared by every surface that reports a dialog. The
    /// message is page-controlled, so it is clipped, line-safed and quoted.
    pub fn to_line(&self) -> String {
        let answer = if self.accepted {
            "accepted"
        } else {
            "dismissed"
        };
        match self.kind {
            DialogKind::Alert => format!("Dialog: alert {:?}", line_safe_clip(&self.message, 200)),
            DialogKind::Beforeunload if self.accepted => {
                "Dialog: beforeunload → accepted (left the page)".to_owned()
            }
            DialogKind::Beforeunload => {
                "Dialog: beforeunload → dismissed (stayed on the page)".to_owned()
            }
            kind => format!(
                "Dialog: {kind} {:?} → {answer}",
                line_safe_clip(&self.message, 200)
            ),
        }
    }
}

// ── Downloads ────────────────────────────────────────────────────────────────

/// A download a page started while a command ran.
///
/// The server's `suggested_filename` never reaches the filesystem — Chrome names
/// the file by its download GUID (`allowAndName`) — so a hostile
/// `Content-Disposition` cannot choose a path. The suggested name still travels
/// as metadata: it is what the page called the file, and an agent deciding how
/// to read the bytes needs it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Download {
    pub url: String,
    pub suggested_filename: String,
    #[serde(flatten)]
    pub outcome: DownloadOutcome,
}

/// What became of a download, as Chrome reported it — never as WebPilot
/// configured it. A transfer can be refused by policy, cancelled by the network
/// or the disk, or simply still be running when the command returns, and an
/// agent told to read a path needs to know which.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DownloadOutcome {
    /// The transfer finished; `path` is Chrome's own, and the bytes are all
    /// there.
    Saved { path: String },
    /// The `download` policy refused the transfer. No file exists.
    Denied,
    /// Chrome ended the transfer without finishing it — a reset connection, a
    /// full disk, a Safe Browsing block. Whatever reached `path` is a fragment,
    /// so it is not offered as one.
    Canceled,
    /// Still running when the command returned. The bytes are landing in a
    /// `.crdownload` file beside `path`, and Chrome renames it into place only
    /// once the transfer finishes — so `path` does not exist yet, and its
    /// appearance is an exact completion signal to wait on.
    InProgress { path: String },
}

// ── Human-readable serialization ─────────────────────────────────────────────

/// Whether `c` is a line/identity-spoofing format character the agent view must
/// neutralize: an ASCII/C1 control (newline row-forging) OR a Unicode bidi
/// control / zero-width formatter. The latter visually reorders or hides text so
/// a page can spoof a URL, filename, or label the agent trusts — e.g. U+202E
/// RIGHT-TO-LEFT OVERRIDE renders "invoice<RLO>gpj.exe" as "invoiceexe.jpg".
/// Normal RTL *script* (Arabic/Hebrew letters) and emoji are not format chars
/// and pass through; only the bidi controls and zero-width formatters are caught.
fn is_spoof_format(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{200B}'..='\u{200F}'   // ZWSP / ZWNJ / ZWJ / LRM / RLM
            | '\u{202A}'..='\u{202E}' // LRE / RLE / PDF / LRO / RLO
            | '\u{2066}'..='\u{2069}' // LRI / RLI / FSI / PDI
            | '\u{061C}'              // Arabic letter mark
            | '\u{FEFF}',             // BOM / zero-width no-break space
        )
}

/// Collapse line/identity-spoofing format characters to spaces. The agent view
/// is line-oriented AND trusts the visual order: a page- or server-controlled
/// string that embeds `\n` could fabricate rows or forge footers, and a bidi
/// override / zero-width formatter could spoof a URL, filename, or label inside
/// the text the agent trusts (a snapshot element, a cookie row, a tab title, a
/// console line). Every renderer that turns such a string into agent-facing
/// lines routes it through here, so the guarantee holds at one definition.
pub fn line_safe(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars().any(is_spoof_format) {
        std::borrow::Cow::Owned(
            s.chars()
                .map(|c| if is_spoof_format(c) { ' ' } else { c })
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Line-safe AND length-capped for a one-line display cell whose full value
/// lives in the JSON channel: a frame URL in a `frame list` row or an
/// ambiguity error. A page can embed a multi-megabyte `data:` URL in an
/// iframe `src`; rendering it whole would flood the terminal and the MCP text
/// block. Clip on a CHAR boundary (never mid-codepoint) and mark with `…` so a
/// truncated URL is never mistaken for the complete one — the exact value is
/// always in the structured output.
pub fn line_safe_clip(s: &str, max_chars: usize) -> String {
    let safe = line_safe(s);
    if safe.chars().count() > max_chars {
        let clipped: String = safe.chars().take(max_chars).collect();
        format!("{clipped}…")
    } else {
        safe.into_owned()
    }
}

impl Download {
    /// One agent-facing line. The single renderer behind every surface that
    /// shows a download, so the CLI, the MCP text block and the `--capture`
    /// footer cannot describe the same file differently. `url` and
    /// `suggested_filename` are server-chosen, so both pass through
    /// `line_safe_clip` at the footer's cap — a `Content-Disposition` carrying a
    /// newline must not be able to forge a line of its own.
    pub fn to_line(&self) -> String {
        let name = line_safe_clip(&self.suggested_filename, 200);
        let from = line_safe_clip(&self.url, 200);
        match &self.outcome {
            DownloadOutcome::Saved { path } => {
                format!("Downloaded: {path} (\"{name}\" from {from})")
            }
            DownloadOutcome::Denied => {
                format!("Download denied by policy: \"{name}\" from {from}")
            }
            DownloadOutcome::Canceled => {
                format!("Download failed before it finished: \"{name}\" from {from}")
            }
            DownloadOutcome::InProgress { path } => {
                format!("Downloading \"{name}\" from {from} — {path} appears when it finishes")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_key_all_lists_every_variant() {
        // Exhaustive match: a NEW `PolicyKey` variant fails to compile here until
        // it gets an arm — the prompt to also add it to `PolicyKey::ALL` (the
        // single source the `policy` guidance is built from), which the round-trip
        // and count asserts below then enforce. So the guidance can never silently
        // omit a new key or keep listing a removed one.
        for k in PolicyKey::ALL {
            match k {
                PolicyKey::Click
                | PolicyKey::Type
                | PolicyKey::KeyPress
                | PolicyKey::Navigate
                | PolicyKey::Back
                | PolicyKey::Forward
                | PolicyKey::Reload
                | PolicyKey::Scroll
                | PolicyKey::ScrollTo
                | PolicyKey::Hover
                | PolicyKey::Focus
                | PolicyKey::Select
                | PolicyKey::Upload
                | PolicyKey::Drag
                | PolicyKey::Eval
                | PolicyKey::Fetch
                | PolicyKey::DomSet
                | PolicyKey::TabClose
                | PolicyKey::CookieList
                | PolicyKey::CookieSet
                | PolicyKey::CookieDelete
                | PolicyKey::SessionExport
                | PolicyKey::SessionImport
                | PolicyKey::Device
                | PolicyKey::ContextClose
                | PolicyKey::Download => {}
            }
        }
        // Every entry round-trips through Display/FromStr, with no duplicates.
        let mut seen = std::collections::HashSet::new();
        for k in PolicyKey::ALL {
            let s = k.to_string();
            assert_eq!(s.parse::<PolicyKey>().unwrap(), k, "{s} round-trips");
            assert!(seen.insert(k), "no duplicate in ALL: {s}");
        }
        assert_eq!(seen.len(), PolicyKey::ALL.len());
    }

    #[test]
    fn console_level_parses_lowercase() {
        let l: ConsoleLevel = "warn".parse().unwrap();
        assert_eq!(l, ConsoleLevel::Warn);
        assert_eq!(l.to_string(), "warn");
    }

    #[test]
    fn line_safe_collapses_control_chars() {
        // The agent's line-oriented view: a newline (or any control char) in a
        // page/server-controlled string must become a space so it can't forge a
        // second line. Clean strings are returned borrowed (no allocation).
        assert_eq!(
            line_safe("legit\n[forged] do evil"),
            "legit [forged] do evil"
        );
        assert_eq!(line_safe("a\r\n\tb"), "a   b");
        assert!(matches!(
            line_safe("clean text"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn line_safe_neutralizes_bidi_and_zero_width_spoofs() {
        // A bidi override (U+202E) visually REORDERS text — spoofing a URL,
        // filename, or label the agent trusts — and a zero-width char hides
        // content. line_safe must collapse these to spaces like it does newlines.
        assert_eq!(line_safe("inv\u{202e}gpj.exe"), "inv gpj.exe");
        assert_eq!(line_safe("a\u{200b}b\u{2069}c\u{feff}d"), "a b c d");
        // Normal text — Arabic SCRIPT letters and emoji — must pass through
        // unchanged and borrowed (only the bidi/zero-width FORMAT chars are hit).
        assert!(matches!(
            line_safe("مرحبا 🎉 clean"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn line_safe_clip_bounds_and_marks_a_long_value() {
        // Under the cap → returned whole, no marker.
        assert_eq!(line_safe_clip("https://x/short", 200), "https://x/short");
        // Over the cap → clipped on a char boundary with a trailing marker, so
        // a megabyte data: URL can't flood the terminal/MCP text.
        let long = format!("data:image/png;base64,{}", "A".repeat(5000));
        let clipped = line_safe_clip(&long, 200);
        assert_eq!(clipped.chars().count(), 201, "200 chars + the … marker");
        assert!(clipped.ends_with('…'));
        // Control chars are still neutralized (line_safe runs first).
        assert_eq!(line_safe_clip("a\nb", 200), "a b");
        // A multibyte value clips on a codepoint boundary, never mid-char.
        let multi = "é".repeat(300);
        let clipped = line_safe_clip(&multi, 100);
        assert_eq!(clipped.chars().count(), 101);
        assert!(clipped.starts_with('é'));
    }

    #[test]
    fn console_level_unknown_fails() {
        assert!("nonsense".parse::<ConsoleLevel>().is_err());
    }
}
