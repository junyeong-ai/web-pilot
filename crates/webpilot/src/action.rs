//! Browser action — single source of truth for both CLI parsing and wire
//! protocol. Derives `clap::Subcommand` and `serde::{Serialize,Deserialize}`
//! on the same enum so that the CLI surface and the on-wire shape can never
//! drift apart.

use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

/// Index of an interactive element from the most recent capture.
pub type ElementIndex = u32;

/// Where a pointer goes: to a captured element, or to a point of the page's viewport
/// in CSS pixels, for what has no element, such as a cell drawn on a canvas.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(untagged)]
pub enum Target {
    Element(ElementIndex),
    #[serde(rename_all = "snake_case")]
    Point {
        x: f64,
        y: f64,
    },
}

impl std::str::FromStr for Target {
    type Err = String;

    /// An index, or `X,Y`.
    fn from_str(s: &str) -> Result<Self, String> {
        let parsed = match s.split_once(',') {
            None => s.parse().ok().map(Self::Element),
            Some((x, y)) => match (x.trim().parse(), y.trim().parse()) {
                (Ok(x), Ok(y)) if f64::is_finite(x + y) => Some(Self::Point { x, y }),
                _ => None,
            },
        };
        parsed.ok_or_else(|| "expected an element index, such as 14, or a point as X,Y".into())
    }
}

/// What typed text goes into: a captured element, or key by key whatever has the focus.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextTarget {
    Focus,
    #[serde(untagged)]
    Element(ElementIndex),
}

impl std::str::FromStr for TextTarget {
    type Err = String;

    /// An index, or `focus`.
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "focus" => Ok(Self::Focus),
            _ => s
                .parse()
                .map(Self::Element)
                .map_err(|_| "expected an element index, such as 14, or the word focus".to_owned()),
        }
    }
}

impl Target {
    fn index(self) -> Option<ElementIndex> {
        match self {
            Self::Element(index) => Some(index),
            Self::Point { .. } => None,
        }
    }
}

/// Browser action.
#[derive(Subcommand, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Click an element, or a point of the page.
    Click {
        /// An element's number, or a point of the viewport in CSS pixels.
        #[arg(value_name = "INDEX|X,Y")]
        target: Target,
        /// Press twice, which opens a file or a row where one press selects it.
        #[arg(long)]
        #[serde(default)]
        double: bool,
        /// Press the right button, which opens the page's own context menu.
        #[arg(long, conflicts_with = "double")]
        #[serde(default)]
        right: bool,
        #[command(flatten)]
        #[serde(default)]
        modifiers: Modifiers,
    },

    /// Type text into an element, or key by key into whatever has the focus.
    Type {
        #[arg(value_name = "INDEX|focus")]
        target: TextTarget,
        // Typed text legitimately starts with `-` (e.g. a negative number) —
        // accept it as the value, not a flag. `--clear` still parses after it.
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Replace the element's value instead of appending.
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

    /// Scroll the page, or what lies in the middle of it when the page itself does not scroll.
    Scroll {
        direction: ScrollDir,
        #[arg(long, default_value_t = default_scroll_amount())]
        #[serde(default = "default_scroll_amount")]
        amount: u32,
        /// Scroll what holds this element instead, or turn the wheel at this point,
        /// which also zooms a map.
        #[arg(long, value_name = "INDEX|X,Y")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        over: Option<Target>,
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

    /// Hover over an element, or a point of the page.
    Hover {
        /// An element's number, or a point of the viewport in CSS pixels.
        #[arg(value_name = "INDEX|X,Y")]
        target: Target,
    },

    /// Focus an element.
    Focus { index: ElementIndex },

    /// Select an option of a `<select>` element, by its value or the label it shows.
    Select {
        index: ElementIndex,
        #[arg(allow_hyphen_values = true)]
        option: String,
    },

    /// Give the page files.
    Upload {
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<std::path::PathBuf>,
        /// The file input, or the control that asks for a file when it is clicked. Not
        /// needed when the page has one file input.
        #[arg(long, value_name = "INDEX")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to: Option<ElementIndex>,
    },

    /// Drag from one element or point of the page to another.
    Drag {
        /// An element's number, or a point of the viewport in CSS pixels.
        #[arg(value_name = "INDEX|X,Y")]
        source: Target,
        /// The same, for where it ends.
        #[arg(value_name = "INDEX|X,Y")]
        target: Target,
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
    Left,
    Right,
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
    /// Refuse what the types allow and no action means.
    pub fn validate(&self, snapshot_id: Option<&str>) -> Result<(), crate::WebPilotError> {
        let invalid = |detail: String| Err(crate::WebPilotError::InvalidArgument { detail });
        if matches!(
            self,
            Self::Type {
                target: TextTarget::Focus,
                clear: true,
                ..
            }
        ) {
            return invalid("clear replaces the value of an element; name it by its index".into());
        }
        if matches!(
            self,
            Self::Click {
                double: true,
                right: true,
                ..
            }
        ) {
            return invalid("a click is double or right, not both".into());
        }
        if matches!(self, Self::Upload { paths, .. } if paths.is_empty()) {
            return invalid("an upload needs a file".into());
        }
        match (self.elements().next(), snapshot_id) {
            (Some(_), None | Some("")) => invalid(
                "an action on an element needs the snapshot_id its index came from (--snapshot-id ID)"
                    .into(),
            ),
            // Taken and ignored, it would read as a check that the page is still
            // the one observed.
            (None, Some(_)) => invalid(format!(
                "snapshot_id says which snapshot an element's index came from, and this {} names no element",
                self.kind()
            )),
            _ => Ok(()),
        }
    }

    /// The captured elements the action names.
    pub fn elements(&self) -> impl Iterator<Item = ElementIndex> {
        let named = match *self {
            Self::Click { target, .. } | Self::Hover { target } => [target.index(), None],
            Self::Scroll { over, .. } => [over.and_then(Target::index), None],
            Self::Drag { source, target, .. } => [source.index(), target.index()],
            Self::Upload { to, .. } => [to, None],
            Self::Type { target, .. } => match target {
                TextTarget::Element(index) => [Some(index), None],
                TextTarget::Focus => [None, None],
            },
            Self::ScrollTo { index } | Self::Focus { index } | Self::Select { index, .. } => {
                [Some(index), None]
            }
            Self::KeyPress { .. }
            | Self::Navigate { .. }
            | Self::Back
            | Self::Forward
            | Self::Reload => [None, None],
        };
        named.into_iter().flatten()
    }

    /// Whether the action is done to a control of the page, which answers only once the
    /// page's scripts have run.
    pub fn acts_on_control(&self) -> bool {
        self.elements().next().is_some() || matches!(self, Self::Upload { .. })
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
            target: Target::Element(3),
            double: false,
            right: false,
            modifiers: Default::default(),
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["kind"], "click");
        assert_eq!(v["target"], 3);
    }

    #[test]
    fn a_target_is_an_index_or_a_point() {
        assert_eq!("14".parse(), Ok(Target::Element(14)));
        assert_eq!("320, 24.5".parse(), Ok(Target::Point { x: 320.0, y: 24.5 }));
        for bad in ["", "x", "1,", "1,2,3", "-1"] {
            assert!(bad.parse::<Target>().is_err(), "{bad}");
        }
        for target in [Target::Element(14), Target::Point { x: 1.0, y: 2.0 }] {
            let wire = serde_json::to_value(target).unwrap();
            assert_eq!(serde_json::from_value::<Target>(wire).unwrap(), target);
        }
        for (word, target) in [
            ("focus", TextTarget::Focus),
            ("14", TextTarget::Element(14)),
        ] {
            assert_eq!(word.parse(), Ok(target));
            let wire = serde_json::to_value(target).unwrap();
            assert_eq!(wire.to_string().trim_matches('"'), word);
            assert_eq!(serde_json::from_value::<TextTarget>(wire).unwrap(), target);
        }
    }

    #[test]
    fn a_snapshot_goes_with_an_element_and_only_with_one() {
        let click = |target| Action::Click {
            target,
            double: false,
            right: false,
            modifiers: Default::default(),
        };
        let (element, point) = (
            click(Target::Element(1)),
            click(Target::Point { x: 1.0, y: 1.0 }),
        );
        assert!(element.validate(Some("s")).is_ok() && element.validate(None).is_err());
        assert!(point.validate(None).is_ok() && point.validate(Some("s")).is_err());
        let replace = Action::Type {
            target: TextTarget::Focus,
            text: "x".into(),
            clear: true,
        };
        assert!(replace.validate(None).is_err());
    }

    #[test]
    fn scroll_direction_uses_lowercase() {
        let a = Action::Scroll {
            direction: ScrollDir::Down,
            amount: 600,
            over: None,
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
                source: Target::Element(1),
                target: Target::Element(2),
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
