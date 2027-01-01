use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Args;
use webpilot::capture::{CaptureField, CaptureOpts};
use webpilot::protocol::{Command, ResponseData};
use webpilot::snapshot::{DomSnapshot, ElementFilter, InteractiveElement};
use webpilot::types::line_safe;
use webpilot::wait::WaitCondition;
use webpilot::{Action, Target, TextTarget, WebPilotError};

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
    /// Substring of the text of the row it stands in, such as an order in a table or a
    /// product in a grid.
    #[arg(long, allow_hyphen_values = true)]
    #[serde(default)]
    pub row: Option<String>,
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
        if el.spatial.behind_dialog {
            return false;
        }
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

    fn on(&self, index: u32) -> Action {
        match self {
            Self::Click => Action::Click {
                double: false,
                right: false,
                target: Target::Element(index),
                modifiers: Default::default(),
            },
            Self::Fill(text) => Action::Type {
                target: TextTarget::Element(index),
                text: text.clone(),
                clear: true,
            },
            Self::Select(option) => Action::Select {
                index,
                option: option.clone(),
            },
            Self::Hover => Action::Hover {
                target: Target::Element(index),
            },
        }
    }
}

fn is_stale(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(WebPilotError::StaleSnapshot { .. })
    )
}

fn invalid(detail: impl Into<String>) -> anyhow::Error {
    WebPilotError::InvalidArgument {
        detail: detail.into(),
    }
    .into()
}

pub async fn run<T: Transport>(transport: &mut T, args: FindArgs) -> Result<CommandOutput> {
    let act = Act::of(&args)?;
    let named: [(&str, &Option<String>); 6] = [
        ("role", &args.role),
        ("text", &args.text),
        ("label", &args.label),
        ("placeholder", &args.placeholder),
        ("tag", &args.tag),
        ("row", &args.row),
    ];
    if named.iter().all(|(_, f)| f.is_none()) {
        return Err(invalid(
            "at least one filter required: role, text, label, placeholder, tag or row",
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

    let filter = ElementFilter {
        role: args.role,
        text: args.text,
        label: args.label,
        placeholder: args.placeholder,
        tag: args.tag,
        row: args.row,
    };
    let mut looked_again = false;
    let (snapshot, matches, effect) = loop {
        let (snapshot, matches) = look(transport, &filter, act.as_ref()).await?;
        let Some(act) = &act else {
            break (snapshot, matches, None);
        };
        // Acting on the first of several would be a guess that nothing reports.
        if matches.len() > 1 {
            let listed: Vec<String> = matches
                .iter()
                .take(5)
                .map(InteractiveElement::to_row)
                .collect();
            return Err(invalid(format!(
                "{} elements match the filter; narrow it or act on one by index: {}{}",
                matches.len(),
                listed.join(", "),
                if matches.len() > 5 { ", …" } else { "" }
            )));
        }
        let action = Command::Action {
            action: act.on(matches[0].index),
            snapshot_id: snapshot.snapshot_id.clone(),
            capture: args.capture,
            accept_dialogs: false,
            timeout_ms: None,
        };
        match Effect::of(transport, action).await {
            // The page drew the match anew before it was acted on, as one that was still
            // loading does.
            Err(error) if !looked_again && is_stale(&error) => looked_again = true,
            effect => break (snapshot, matches, Some(effect?)),
        }
    };

    // `find` renders only what it matched, which is what lets it reach an
    // element the capture's own listing left out — but a filter broad enough to
    // match most of the page turns that into the unbounded response the listing
    // cap exists to prevent. Bound it by the same knob and report the true total,
    // so a filter that needs narrowing says so instead of arriving as a wall of
    // rows.
    let total = matches.len();
    let listed = &matches[..total.min(webpilot::settings::get().capture.max_elements)];

    let mut human_lines: Vec<String> = listed.iter().map(InteractiveElement::to_row).collect();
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

    if let Some(effect) = effect {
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

/// How long the page is left to change before it is looked at again all the same: a
/// field comes without any text.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// The page and what of it `filter` matches, looked for until something does: an earlier
/// step, or the page itself, may still be bringing it.
async fn look<T: Transport>(
    transport: &mut T,
    filter: &ElementFilter,
    act: Option<&Act>,
) -> Result<(DomSnapshot, Vec<InteractiveElement>)> {
    let deadline = Instant::now() + webpilot::settings::timeouts().settle;
    loop {
        let capture = Command::Capture {
            include: vec![CaptureField::Dom],
            opts: CaptureOpts {
                full_page: true,
                rows: filter.row.is_some(),
                ..CaptureOpts::default()
            },
            url: None,
            accept_dialogs: false,
            timeout_ms: None,
        };
        let snapshot = match transport.send(capture).await? {
            ResponseData::Capture { dom: Some(s), .. } => s,
            ResponseData::Capture { dom: None, .. } => {
                return Err(WebPilotError::NoPage.into());
            }
            ResponseData::Error { error } => return Err(error.into()),
            _ => anyhow::bail!("Unexpected response shape"),
        };
        let found: Vec<InteractiveElement> = snapshot
            .elements
            .iter()
            .filter(|el| el.matches(filter) && act.is_none_or(|act| act.takes(el)))
            .cloned()
            .collect();
        if !found.is_empty() {
            return Ok((snapshot, found));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(WebPilotError::NoMatch {
                filter: render_filter(filter, act),
                hint: near_miss(&snapshot, filter, act),
            }
            .into());
        }
        let change = Command::Wait {
            condition: WaitCondition::Change,
            timeout_ms: left.min(LOOK_AGAIN).as_millis() as u64,
            request_id: None,
        };
        match transport.send(change).await {
            Ok(ResponseData::Error { error }) => return Err(error.into()),
            Ok(ResponseData::Wait {
                error: Some(error), ..
            }) if !matches!(error, WebPilotError::Timeout { .. }) => return Err(error.into()),
            Ok(_) => {}
            Err(e) => match crate::into_webpilot_error(e) {
                WebPilotError::Timeout { .. } => {}
                e => return Err(e.into()),
            },
        }
    }
}

/// What kept an element that fits otherwise from matching.
fn near_miss(snapshot: &DomSnapshot, filter: &ElementFilter, act: Option<&Act>) -> Option<String> {
    let anywhere = ElementFilter {
        row: None,
        ..filter.clone()
    };
    let close = |el: &&InteractiveElement| el.matches(&anywhere);
    let close: Vec<_> = snapshot.elements.iter().filter(close).collect();
    let in_row = |el: &&&InteractiveElement| el.matches(filter);
    if act.is_some()
        && close
            .iter()
            .filter(in_row)
            .any(|el| el.spatial.behind_dialog)
    {
        return Some("One is behind the open dialog, which has to close first".into());
    }
    (filter.row.is_some() && !close.is_empty()).then(|| {
        format!(
            "{} match when the row is left out, none in a row that reads so",
            close.len()
        )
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
        ("row", &filter.row),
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
    fn what_is_not_found_says_what_came_close() {
        let elements = json!([
            { "index": 1, "tag": "button", "text": "Refund", "row": "#1042 Refund" },
            { "index": 2, "tag": "button", "text": "Close", "behind_dialog": true },
        ]);
        let snapshot = DomSnapshot {
            elements: serde_json::from_value(elements).unwrap(),
            ..DomSnapshot::default()
        };
        let hint = |text: &str, row: Option<&str>| {
            let filter = ElementFilter {
                text: Some(text.into()),
                row: row.map(str::to_owned),
                ..ElementFilter::default()
            };
            near_miss(&snapshot, &filter, Some(&Act::Click)).unwrap_or_default()
        };
        assert!(hint("Refund", Some("#1099")).contains("when the row is left out"));
        assert!(hint("Close", None).contains("behind the open dialog"));
        assert_eq!(hint("Cancel", None), "");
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
