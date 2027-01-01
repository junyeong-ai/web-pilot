use std::time::Duration;

use anyhow::Result;
use clap::{Args, Subcommand};
use webpilot::protocol::{Command, ResponseData};

use webpilot::types::line_safe_clip;

use super::{seconds, whole_ms};
use crate::output::CommandOutput;
use crate::transport::{Transport, lift_error};

#[derive(Args)]
pub struct TabArgs {
    #[command(subcommand)]
    pub command: Option<TabCommand>,
}

#[derive(Subcommand)]
pub enum TabCommand {
    /// Pin a tab: later commands act on it. In your own Chrome, also bring it into view.
    Switch { tab_id: String },
    /// Open a tab, load the URL in it, and pin it.
    New {
        url: String,
        /// How long the page may take to load [default: `[timeouts] navigation_ms`].
        #[arg(long, value_name = "SECONDS", value_parser = seconds)]
        timeout: Option<Duration>,
    },
    /// Close a tab.
    Close { tab_id: String },
    /// Pin the one tab whose URL contains the pattern; several matches are an error.
    Find {
        /// Text the URL contains; `*` matches any run of characters.
        #[arg(long)]
        url: String,
    },
}

pub async fn run<T: Transport>(transport: &mut T, args: TabArgs) -> Result<CommandOutput> {
    match args.command {
        None => list_tabs(transport).await,
        Some(TabCommand::Switch { tab_id }) => switch_tab(transport, tab_id).await,
        Some(TabCommand::New { url, timeout }) => new_tab(transport, url, timeout).await,
        Some(TabCommand::Close { tab_id }) => close_tab(transport, tab_id).await,
        Some(TabCommand::Find { url }) => find_tab(transport, &url).await,
    }
}

async fn list_tabs<T: Transport>(transport: &mut T) -> Result<CommandOutput> {
    let result = transport.send(Command::TabList).await?;
    match result {
        ResponseData::Tabs { tabs } => {
            let human_lines: Vec<String> = tabs
                .iter()
                .map(|t| {
                    let marks: Vec<&str> = [(t.pinned, "pinned"), (t.viewed, "viewed")]
                        .into_iter()
                        .filter_map(|(on, mark)| on.then_some(mark))
                        .collect();
                    let suffix = if marks.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", marks.join(", "))
                    };
                    format!(
                        "[{}] {} — {}{suffix}",
                        t.id,
                        line_safe_clip(&t.title, 200),
                        line_safe_clip(&t.url, 200)
                    )
                })
                .collect();
            Ok(CommandOutput::List {
                items: serde_json::to_value(&tabs)?,
                human_lines,
                summary: String::new(),
            })
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}

async fn switch_tab<T: Transport>(transport: &mut T, tab_id: String) -> Result<CommandOutput> {
    let result = transport
        .send(Command::TabSwitch {
            tab_id: tab_id.clone(),
        })
        .await?;
    expect_action(result)?;
    Ok(CommandOutput::Ok(format!("Switched to tab {tab_id}")))
}

async fn new_tab<T: Transport>(
    transport: &mut T,
    url: String,
    timeout: Option<Duration>,
) -> Result<CommandOutput> {
    let result = transport
        .send(Command::TabNew {
            url,
            timeout_ms: timeout.map(whole_ms),
        })
        .await?;
    // Report the tab's real landed URL/title from the response — the transport
    // settles the new tab and resolves any redirect, so we render what it
    // actually opened, never a blind echo of the requested URL.
    let (opened, downloads) = match result {
        ResponseData::Action {
            success,
            error,
            new_tab,
            downloads,
            tab_id: _,
            dom: _,
            url_changed: _,
            capture_error: _,
            asks_for_file: _,
            page_was_loading: _,
            dialogs: _,
        } => {
            lift_error(success, error, ())?;
            // `tab new` always settles and returns the opened tab; a success with
            // no `new_tab` is a protocol violation, not an occasion to echo the
            // requested URL — that would report the requested address as the landed
            // one, masking a redirect (or the missing tab) behind a plausible lie.
            let opened = new_tab
                .ok_or_else(|| anyhow::anyhow!("tab new reported success but returned no tab"))?;
            (opened, downloads)
        }
        ResponseData::Error { error } => return Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    };
    let mut json = serde_json::json!({"success": true, "id": opened.id, "url": opened.url});
    let mut human = format!(
        "New tab {} opened: {}",
        opened.id,
        line_safe_clip(&opened.url, 200)
    );
    if !downloads.is_empty() {
        json["downloads"] = serde_json::to_value(&downloads).expect("Download serializes");
        for d in &downloads {
            human.push('\n');
            human.push_str(&d.to_line());
        }
    }
    Ok(CommandOutput::Data { json, human })
}

async fn close_tab<T: Transport>(transport: &mut T, tab_id: String) -> Result<CommandOutput> {
    let result = transport
        .send(Command::TabClose {
            tab_id: tab_id.clone(),
        })
        .await?;
    expect_action(result)?;
    Ok(CommandOutput::Ok(format!("Tab {tab_id} closed")))
}

async fn find_tab<T: Transport>(transport: &mut T, pattern: &str) -> Result<CommandOutput> {
    // An empty or all-`*` pattern matches every tab — reject it rather than
    // silently switch to the first one. Same `*`-glob as `frame url`, shared so
    // the two URL selectors can't drift.
    if webpilot::url_glob::is_blank(pattern) {
        return Err(webpilot::WebPilotError::InvalidArgument {
            detail: "tab find --url pattern must contain a non-wildcard character".into(),
        }
        .into());
    }
    let result = transport.send(Command::TabList).await?;
    match result {
        ResponseData::Tabs { tabs } => {
            // A pattern matching MORE than one tab is ambiguous: switching to
            // whichever listed first would silently retarget the agent — the
            // same contract `frame url` enforces. Fail loud with the match list
            // so the agent refines the pattern or picks an id directly.
            let hits: Vec<_> = tabs
                .iter()
                .filter(|t| webpilot::url_glob::matches(pattern, &t.url))
                .collect();
            match hits.as_slice() {
                [] => Err(webpilot::WebPilotError::TabNotFound {
                    tab_id: pattern.to_string(),
                }
                .into()),
                [tab] => switch_tab(transport, tab.id.clone()).await,
                many => {
                    let urls = many
                        .iter()
                        .map(|t| webpilot::types::line_safe_clip(&t.url, 200))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Err(webpilot::WebPilotError::InvalidArgument {
                        detail: format!(
                            "{} tabs match \"{pattern}\" — refine it or use `tab switch <id>` to pick one: {urls}",
                            many.len()
                        ),
                    }
                    .into())
                }
            }
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}

fn expect_action(data: ResponseData) -> Result<()> {
    match data {
        ResponseData::Action { success, error, .. } => lift_error(success, error, ()),
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}
