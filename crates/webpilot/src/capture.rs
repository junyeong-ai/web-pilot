//! Capture specification — what to extract from a page.
//!
//! `CaptureField` lists what to include; `CaptureOpts` controls how to extract.
//! Used by both the CLI parser and the on-wire protocol.

use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CaptureField {
    /// The text of the page with its controls numbered in place.
    Dom,
    /// All the text of the page, in view or not, without numbers.
    Text,
    /// PNG screenshot (saved to file).
    Screenshot,
    /// PDF rendering (saved to file).
    Pdf,
    /// Accessibility tree (saved to file).
    Accessibility,
}

#[derive(Args, Serialize, Deserialize, Debug, Clone, Default)]
pub struct CaptureOpts {
    /// Add the position and size of each element, in CSS pixels.
    #[arg(long)]
    #[serde(default)]
    pub bounds: bool,

    /// Take in the whole page, not only what is in view (not with `--annotate`).
    #[arg(long)]
    #[serde(default)]
    pub full_page: bool,

    /// Capture only the first element this CSS selector matches (screenshot only;
    /// not with `--full-page` or `--annotate`).
    #[arg(long, value_name = "CSS")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,

    /// Mark elements that another element covers at a majority of five sampled points.
    #[arg(long)]
    #[serde(default)]
    pub occlusion: bool,

    /// Take a screenshot with the numbers of the elements drawn on it.
    #[arg(long)]
    #[serde(default)]
    pub annotate: bool,

    /// Save the screenshot as large as it was taken, which is for a person, instead of as
    /// large as a model takes it in.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_size: bool,

    /// Give every element the whole text of the row it stands in, which `find --row`
    /// looks in.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rows: bool,
}

impl CaptureOpts {
    pub fn validate(&self, include: &[CaptureField]) -> Result<(), &'static str> {
        if self.annotate && self.full_page {
            return Err(
                "`annotate` and `full_page` cannot be combined; annotations are viewport-only",
            );
        }
        if self.selector.is_some() {
            if !include.contains(&CaptureField::Screenshot) {
                return Err("`selector` chooses what a screenshot shows; include `screenshot`");
            }
            if self.annotate || self.full_page {
                return Err("`selector` cannot be combined with `annotate` or `full_page`");
            }
        }
        Ok(())
    }
}
