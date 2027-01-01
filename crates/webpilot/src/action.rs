//! Browser action — single source of truth for both CLI parsing and wire
//! protocol. Derives `clap::Subcommand` and `serde::{Serialize,Deserialize}`
//! on the same enum so that the CLI surface and the on-wire shape can never
//! drift apart.

use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

/// Index of an interactive element from the most recent capture.
pub type ElementIndex = u32;

/// Browser action.
#[derive(Subcommand, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Click a captured element using native pointer input.
    Click {
        index: ElementIndex,
        #[command(flatten)]
        #[serde(default)]
        modifiers: Modifiers,
    },

    /// Type text into an element.
    Type {
        index: ElementIndex,
        // Typed text legitimately starts with `-` (e.g. a negative number) —
        // accept it as the value, not a flag. `--clear` still parses after it.
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Replace existing value instead of appending.
        #[arg(long)]
        #[serde(default)]
        clear: bool,
    },

    /// Press a key (with optional modifiers).
    KeyPress {
        // A key name can legitimately be a single `-` (the minus key) or another
        // hyphen-led token — accept it as the value, not a flag, exactly as
        // `type`/`select` accept hyphen-led text.
        #[arg(allow_hyphen_values = true)]
        key: String,
        #[command(flatten)]
        #[serde(default)]
        modifiers: Modifiers,
    },

    /// Navigate to a URL.
    Navigate { url: String },

    /// Scroll the page.
    Scroll {
        direction: ScrollDir,
        #[arg(long, default_value_t = default_scroll_amount())]
        #[serde(default = "default_scroll_amount")]
        amount: u32,
    },

    /// Scroll until an element is in view.
    #[command(name = "scroll-to")]
    ScrollTo { index: ElementIndex },

    /// Browser history: back.
    Back,

    /// Browser history: forward.
    Forward,

    /// Reload the page.
    Reload,

    /// Hover over an element.
    Hover { index: ElementIndex },

    /// Focus an element.
    Focus { index: ElementIndex },

    /// Select an option of a `<select>` element, by its value or the label it shows.
    Select {
        index: ElementIndex,
        #[arg(allow_hyphen_values = true)]
        option: String,
    },

    /// Attach a file to a file input.
    #[command(allow_missing_positional = true)]
    Upload {
        /// The input's number. Not needed when the page has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<ElementIndex>,
        path: std::path::PathBuf,
    },

    /// Drag one element to another's position.
    Drag {
        source: ElementIndex,
        target: ElementIndex,
        #[arg(long, default_value_t = default_drag_steps())]
        #[serde(default = "default_drag_steps")]
        steps: u32,
    },
}

#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDir {
    Up,
    Down,
}

/// Modifier keys for `KeyPress` and `Click`.
// Every field is optional and defaults to false, so a misspelled key (an MCP
// caller sending `control`/`command` instead of `ctrl`/`meta`) would otherwise be
// silently dropped and the chord sent as a bare key with no error. Reject the
// unknown field instead, so the caller learns the exact name to use.
#[derive(Args, Serialize, Deserialize, Debug, Default, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Modifiers {
    #[arg(long)]
    #[serde(default)]
    pub ctrl: bool,
    #[arg(long)]
    #[serde(default)]
    pub shift: bool,
    #[arg(long)]
    #[serde(default)]
    pub alt: bool,
    #[arg(long)]
    #[serde(default)]
    pub meta: bool,
}

/// Categorical action kind for policy lookups and audit logging.
///
/// Wire format matches `Action`'s `kind` discriminator exactly: snake_case.
/// `Display` and `FromStr` are derived from the serde representation, so a
/// value round-trips through any path (CLI text → enum → wire JSON → enum →
/// policy lookup) from one definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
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
}

serde_plain::derive_display_from_serialize!(ActionKind);
serde_plain::derive_fromstr_from_deserialize!(ActionKind);

impl Action {
    pub fn validate_snapshot(&self, snapshot_id: Option<&str>) -> Result<(), crate::WebPilotError> {
        let detail = match (self.index(), snapshot_id) {
            (Some(_), None | Some("")) => {
                "an action on an element needs the snapshot_id its index came from (--snapshot-id ID)"
                    .into()
            }
            // Taken and ignored, it would read as a check that the page is still
            // the one observed.
            (None, Some(_)) => format!(
                "snapshot_id says which snapshot an element's index came from, and this {} names none",
                self.kind()
            ),
            _ => return Ok(()),
        };
        Err(crate::WebPilotError::InvalidArgument { detail })
    }

    /// The control the action acts on; a drag's is the one it takes hold of.
    pub fn index(&self) -> Option<ElementIndex> {
        match self {
            Self::Click { index, .. }
            | Self::Type { index, .. }
            | Self::ScrollTo { index }
            | Self::Hover { index }
            | Self::Focus { index }
            | Self::Select { index, .. }
            | Self::Drag { source: index, .. } => Some(*index),
            Self::Upload { index, .. } => *index,
            Self::KeyPress { .. }
            | Self::Navigate { .. }
            | Self::Scroll { .. }
            | Self::Back
            | Self::Forward
            | Self::Reload => None,
        }
    }

    /// Whether the action loads a page rather than acting on the one that is there.
    pub fn leaves_page(&self) -> bool {
        matches!(
            self,
            Self::Navigate { .. } | Self::Back | Self::Forward | Self::Reload
        )
    }

    pub fn kind(&self) -> ActionKind {
        use Action as A;
        match self {
            A::Click { .. } => ActionKind::Click,
            A::Type { .. } => ActionKind::Type,
            A::KeyPress { .. } => ActionKind::KeyPress,
            A::Navigate { .. } => ActionKind::Navigate,
            A::Back => ActionKind::Back,
            A::Forward => ActionKind::Forward,
            A::Reload => ActionKind::Reload,
            A::Scroll { .. } => ActionKind::Scroll,
            A::ScrollTo { .. } => ActionKind::ScrollTo,
            A::Hover { .. } => ActionKind::Hover,
            A::Focus { .. } => ActionKind::Focus,
            A::Select { .. } => ActionKind::Select,
            A::Upload { .. } => ActionKind::Upload,
            A::Drag { .. } => ActionKind::Drag,
        }
    }
}

fn default_scroll_amount() -> u32 {
    600
}

fn default_drag_steps() -> u32 {
    5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_serializes_with_kind_tag() {
        let a = Action::Click {
            index: 3,
            modifiers: Default::default(),
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["kind"], "click");
        assert_eq!(v["index"], 3);
    }

    #[test]
    fn scroll_direction_uses_lowercase() {
        let a = Action::Scroll {
            direction: ScrollDir::Down,
            amount: 600,
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["direction"], "down");
    }

    #[test]
    fn modifiers_default_omitted_via_default_attr() {
        let a = Action::KeyPress {
            key: "Enter".into(),
            modifiers: Modifiers::default(),
        };
        let v = serde_json::to_value(&a).unwrap();
        let mods = &v["modifiers"];
        assert_eq!(mods["ctrl"], false);
        assert_eq!(mods["shift"], false);
    }

    #[test]
    fn modifiers_reject_a_misspelled_key_instead_of_dropping_it() {
        // A correct field deserializes; a near-miss an MCP caller might send
        // (`control` for `ctrl`) is an error, not a silently-bare key press.
        let ok: Modifiers = serde_json::from_value(serde_json::json!({ "ctrl": true })).unwrap();
        assert!(ok.ctrl);
        let bad = serde_json::from_value::<Modifiers>(serde_json::json!({ "control": true }));
        assert!(bad.is_err(), "unknown modifier key must be rejected");
    }

    #[test]
    fn action_kind_matches_variant() {
        assert_eq!(Action::Back.kind(), ActionKind::Back);
        assert_eq!(
            Action::Drag {
                source: 1,
                target: 2,
                steps: 5
            }
            .kind(),
            ActionKind::Drag
        );
    }

    #[test]
    fn action_kind_round_trips() {
        for k in [
            ActionKind::Click,
            ActionKind::Type,
            ActionKind::KeyPress,
            ActionKind::Navigate,
            ActionKind::Scroll,
            ActionKind::ScrollTo,
            ActionKind::Drag,
        ] {
            let parsed: ActionKind = k.to_string().parse().unwrap();
            assert_eq!(parsed, k);
        }
    }
}
