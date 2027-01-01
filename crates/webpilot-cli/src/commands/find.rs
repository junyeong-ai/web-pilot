use anyhow::Result;
use clap::Args;
use webpilot::capture::{CaptureField, CaptureOpts};
use webpilot::protocol::{Command, ResponseData};
use webpilot::snapshot::{ElementFilter, InteractiveElement};
use webpilot::types::line_safe;
use webpilot::{Action, Target, TextTarget};

use super::action::Effect;
use crate::output::CommandOutput;
use crate::transport::Transport;

// Derives serde alongside clap so the MCP `browser_find` tool deserializes the
// same struct the CLI parses — one filter surface, no parallel mapping. Unknown
// fields are rejected so a misspelled filter never silently matches everything.
#[derive(Args, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindArgs {
    /// Computed ARIA role, matched exactly (button, link, textbox).
    #[arg(long)]
    #[serde(default)]
    pub role: Option<String>,
    // Text of a page, or typed into it, can start with `-`, as in "-50%".
    /// Substring of the visible text or accessible name.
    #[arg(long, allow_hyphen_values = true)]
    #[serde(default)]
    pub text: Option<String>,
    /// Substring of the label.
    #[arg(long, allow_hyphen_values = true)]
    #[serde(default)]
    pub label: Option<String>,
    /// Substring of the placeholder.
    #[arg(long, allow_hyphen_values = true)]
    #[serde(default)]
    pub placeholder: Option<String>,
    /// Tag name, matched exactly (input, button).
    #[arg(long)]
    #[serde(default)]
    pub tag: Option<String>,
    /// Click the match.
    #[arg(long, group = "act")]
    #[serde(default)]
    pub click: bool,
    /// Replace the value of the matching field with this text.
    #[arg(long, value_name = "TEXT", group = "act", allow_hyphen_values = true)]
    #[serde(default)]
    pub fill: Option<String>,
    /// Select this option of the matching `<select>`, by the label it shows or its value.
    #[arg(long, value_name = "OPTION", group = "act", allow_hyphen_values = true)]
    #[serde(default)]
    pub select: Option<String>,
    /// Hover over the match.
    #[arg(long, group = "act")]
    #[serde(default)]
    pub hover: bool,
    /// After the action, capture what is in view.
    #[arg(long, requires = "act")]
    #[serde(default)]
    pub capture: bool,
}

impl FindArgs {
    /// Whether the arguments ask for an action on the match.
    pub fn acts(&self) -> bool {
        self.click || self.hover || self.fill.is_some() || self.select.is_some()
    }
}

/// What to do with the one element the filter matches.
enum Act {
    Click,
    Fill(String),
    Select(String),
    Hover,
}

impl Act {
    /// The action the arguments ask for. Clap holds the CLI to one of them; the MCP
    /// tool deserializes the arguments and is held to it here.
    fn of(args: &FindArgs) -> Result<Option<Self>> {
        let mut acts = [
            args.click.then_some(Self::Click),
            args.fill.clone().map(Self::Fill),
            args.select.clone().map(Self::Select),
            args.hover.then_some(Self::Hover),
        ]
        .into_iter()
        .flatten();
        let act = acts.next();
        if acts.next().is_some() {
            return Err(invalid(
                "one find does one of click, fill, select and hover",
            ));
        }
        if args.capture && act.is_none() {
            return Err(invalid(
                "capture shows the page after an action; add click, fill, select or hover",
            ));
        }
        Ok(act)
    }

    /// Whether `el` is of a kind the action can succeed on. What is not cannot be the
    /// element meant, so a button that reads like a field does not make it ambiguous.
    fn takes(&self, el: &InteractiveElement) -> bool {
        let input_type = el.semantics.input_type.as_deref();
        match self {
            Self::Click | Self::Hover => true,
            Self::Select(_) => el.tag == "select",
            Self::Fill(_) => {
                !matches!(el.tag.as_str(), "a" | "button" | "select" | "summary")
                    && !matches!(
                        input_type,
                        Some(
                            "button" | "submit" | "reset" | "image" | "checkbox" | "radio" | "file"
                        )
                    )
            }
        }
    }

    fn on(self, index: u32) -> Action {
        match self {
            Self::Click => Action::Click {
                target: Target::Element(index),
                modifiers: Default::default(),
            },
            Self::Fill(text) => Action::Type {
                target: TextTarget::Element(index),
                text,
                clear: true,
            },
            Self::Select(option) => Action::Select { index, option },
            Self::Hover => Action::Hover {
                target: Target::Element(index),
            },
        }
    }
}

fn invalid(detail: impl Into<String>) -> anyhow::Error {
    webpilot::WebPilotError::InvalidArgument {
        detail: detail.into(),
    }
    .into()
}

pub async fn run<T: Transport>(transport: &mut T, args: FindArgs) -> Result<CommandOutput> {
    let act = Act::of(&args)?;
    let named: [(&str, &Option<String>); 5] = [
        ("role", &args.role),
        ("text", &args.text),
        ("label", &args.label),
        ("placeholder", &args.placeholder),
        ("tag", &args.tag),
    ];
    if named.iter().all(|(_, f)| f.is_none()) {
        return Err(invalid(
            "at least one filter required: role, text, label, placeholder or tag",
        ));
    }
    // An empty filter, such as one built from a variable that held nothing, would
    // match everything.
    if let Some((name, _)) = named
        .iter()
        .find(|(_, value)| value.as_deref().is_some_and(|s| s.trim().is_empty()))
    {
        return Err(invalid(format!("{name} was given an empty value")));
    }

    let result = transport
        .send(Command::Capture {
            include: vec![CaptureField::Dom],
            opts: CaptureOpts {
                full_page: true,
                ..CaptureOpts::default()
            },
            url: None,
            accept_dialogs: false,
            timeout_ms: None,
        })
        .await?;

    let snapshot = match result {
        ResponseData::Capture { dom: Some(s), .. } => s,
        ResponseData::Capture { dom: None, .. } => {
            return Err(webpilot::WebPilotError::NoPage.into());
        }
        ResponseData::Error { error } => return Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    };

    let filter = ElementFilter {
        role: args.role,
        text: args.text,
        label: args.label,
        placeholder: args.placeholder,
        tag: args.tag,
    };

    let matches: Vec<&InteractiveElement> = snapshot
        .elements
        .iter()
        .filter(|el| el.matches(&filter) && act.as_ref().is_none_or(|act| act.takes(el)))
        .collect();

    if matches.is_empty() {
        return Err(webpilot::WebPilotError::NoMatch {
            filter: render_filter(&filter, act.as_ref()),
        }
        .into());
    }

    // `find` renders only what it matched, which is what lets it reach an
    // element the capture's own listing left out — but a filter broad enough to
    // match most of the page turns that into the unbounded response the listing
    // cap exists to prevent. Bound it by the same knob and report the true total,
    // so a filter that needs narrowing says so instead of arriving as a wall of
    // rows.
    let total = matches.len();
    let listed = &matches[..total.min(webpilot::settings::get().capture.max_elements)];

    let mut human_lines: Vec<String> = listed.iter().map(|el| el.to_row()).collect();
    let summary = if listed.len() < total {
        format!(
            "({total} matches, {} shown — narrow the filter)",
            listed.len()
        )
    } else {
        format!("({total} match{})", if total == 1 { "" } else { "es" })
    };
    let mut items = serde_json::json!({
        "matches": listed,
        "snapshot_id": snapshot.snapshot_id,
        "tab_id": snapshot.tab_id,
        "count": total,
        "matches_truncated": listed.len() < total,
    });
    if let Some(id) = &snapshot.snapshot_id {
        let tab = snapshot
            .tab_id
            .as_deref()
            .map(|tab| format!(" in tab {}", line_safe(tab)))
            .unwrap_or_default();
        human_lines.push(format!("Snapshot: {}{tab}", line_safe(id)));
    }

    if let Some(act) = act {
        // Acting on the first of several would be a guess that nothing reports.
        if matches.len() > 1 {
            let listed: Vec<String> = matches.iter().take(5).map(|el| el.to_row()).collect();
            return Err(invalid(format!(
                "{} elements match the filter; narrow it or act on one by index: {}{}",
                matches.len(),
                listed.join(", "),
                if matches.len() > 5 { ", …" } else { "" }
            )));
        }
        let action = act.on(matches[0].index);
        let effect = Effect::of(
            transport,
            Command::Action {
                action,
                snapshot_id: snapshot.snapshot_id.clone(),
                capture: args.capture,
                accept_dialogs: false,
                timeout_ms: None,
            },
        )
        .await?;
        // The same facts a direct `action` reports: a click found by its text still
        // has to say that it left the page or opened a tab.
        let fields = effect.fields();
        human_lines.insert(
            0,
            format!("{}. The match, as it was before:", effect.success_line()),
        );
        human_lines.extend(effect.lines());
        if let Some(after) = effect.dom {
            return Ok(CommandOutput::dom(after, fields));
        }
        items
            .as_object_mut()
            .expect("find's result is an object")
            .extend(fields);
    }

    Ok(CommandOutput::List {
        items,
        human_lines,
        summary,
    })
}

/// What was looked for, as the error names it when nothing matches.
fn render_filter(filter: &ElementFilter, act: Option<&Act>) -> String {
    let kind = match act {
        Some(Act::Fill(_)) => Some("a field"),
        Some(Act::Select(_)) => Some("a <select>"),
        Some(Act::Click | Act::Hover) | None => None,
    };
    let named = [
        ("role", &filter.role),
        ("text", &filter.text),
        ("label", &filter.label),
        ("placeholder", &filter.placeholder),
        ("tag", &filter.tag),
    ];
    let filters = named
        .into_iter()
        .filter_map(|(name, value)| Some(format!("{name}={:?}", value.as_ref()?)));
    kind.map(str::to_owned)
        .into_iter()
        .chain(filters)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_find_does_one_thing() {
        // The MCP tool's arguments pass no clap group.
        let args = |args: serde_json::Value| serde_json::from_value::<FindArgs>(args).unwrap();
        assert!(Act::of(&args(json!({ "click": true, "fill": "x" }))).is_err());
        assert!(Act::of(&args(json!({ "text": "x", "capture": true }))).is_err());
        assert!(matches!(
            Act::of(&args(json!({ "select": "Team" }))),
            Ok(Some(Act::Select(_)))
        ));
    }

    #[test]
    fn an_action_passes_over_what_cannot_take_it() {
        let el = |tag: &str, input_type: Option<&str>| -> InteractiveElement {
            serde_json::from_value(
                json!({ "index": 1, "tag": tag, "text": "", "input_type": input_type }),
            )
            .unwrap()
        };
        let fill = Act::Fill(String::new());
        assert!(fill.takes(&el("input", Some("email"))) && fill.takes(&el("div", None)));
        assert!(!fill.takes(&el("button", None)) && !fill.takes(&el("input", Some("checkbox"))));
        assert!(!Act::Select(String::new()).takes(&el("input", Some("text"))));
    }

    #[test]
    fn find_args_deserialize_strictly() {
        // Defaults fill absent fields; an unknown field is an error, never a
        // filter that silently matches everything.
        let ok: FindArgs =
            serde_json::from_value(json!({ "label": "Email", "fill": "x" })).unwrap();
        assert_eq!(ok.label.as_deref(), Some("Email"));
        assert_eq!(ok.fill.as_deref(), Some("x"));
        assert!(!ok.click);
        let bad = serde_json::from_value::<FindArgs>(json!({ "lable": "Email" }));
        assert!(bad.is_err(), "unknown filter field must be rejected");
    }
}
