//! What a wait waits for: one condition per call.

use clap::Subcommand;
use serde::{Deserialize, Serialize};

#[derive(Subcommand, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "until", rename_all = "snake_case")]
pub enum WaitCondition {
    /// Wait until a CSS selector matches.
    Selector {
        value: String,
        /// Wait until nothing it matches is shown any more.
        #[arg(long)]
        #[serde(default)]
        gone: bool,
    },
    /// Wait until the page's text contains a substring.
    Text {
        // Page text can start with `-`, as in `-50%`.
        #[arg(allow_hyphen_values = true)]
        value: String,
        /// Wait until the text is no longer there.
        #[arg(long)]
        #[serde(default)]
        gone: bool,
    },
    /// Wait until the page's text differs from what it was at your last command on it:
    /// for a result whose wording you do not know.
    Change,
    /// Wait until the page has moved to another document since your last command on it, and it loads.
    Navigation,
    /// Wait until DOM mutations settle for 500ms.
    Idle,
}

impl WaitCondition {
    /// The condition as a timeout names it, which an agent reads without the call
    /// that caused it at hand.
    pub fn describe(&self) -> String {
        let of = |kind: &str, value: &str, gone: bool| {
            let end = if gone { " --gone" } else { "" };
            format!("wait {kind} {value:?}{end}")
        };
        match self {
            Self::Selector { value, gone } => of("selector", value, *gone),
            Self::Text { value, gone } => of("text", value, *gone),
            Self::Change => "wait change".into(),
            Self::Navigation => "wait navigation".into(),
            Self::Idle => "wait idle".into(),
        }
    }
}
