use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use clap::Args;
use serde_json::json;
use webpilot::Action;
use webpilot::protocol::{Command, ResponseData};

use webpilot::snapshot::DomSnapshot;
use webpilot::types::{Dialog, Download, TabInfo, line_safe, line_safe_clip};

use super::{seconds, whole_ms};
use crate::output::CommandOutput;
use crate::transport::{Transport, lift_error};

#[derive(Args)]
pub struct ActionArgs {
    #[command(subcommand)]
    pub action: Action,

    /// Snapshot the element index came from. Required with an index, refused
    /// without one.
    #[arg(long, global = true)]
    pub snapshot_id: Option<String>,

    /// Then capture what is in view, as `capture` does.
    #[arg(long, global = true)]
    pub capture: bool,

    /// Answer OK to the confirm, prompt and "leave site?" dialogs this action
    /// raises. Without it they are dismissed unless `[chrome] accept_dialogs`.
    #[arg(long, global = true)]
    pub accept_dialogs: bool,

    /// How long a page this action loads may take [default: `[timeouts] navigation_ms`].
    #[arg(long, global = true, value_name = "SECONDS", value_parser = seconds)]
    pub timeout: Option<Duration>,
}

pub async fn run<T: Transport>(transport: &mut T, mut args: ActionArgs) -> Result<CommandOutput> {
    args.action.validate(args.snapshot_id.as_deref())?;
    if let Action::Upload { paths, .. } = &mut args.action {
        for path in paths {
            *path = readable_file(path)?;
        }
    }
    let effect = Effect::of(
        transport,
        Command::Action {
            action: args.action,
            snapshot_id: args.snapshot_id,
            capture: args.capture,
            accept_dialogs: args.accept_dialogs,
            timeout_ms: args.timeout.map(whole_ms),
        },
    )
    .await?;
    let fields = effect.fields();
    let mut lines = vec![effect.success_line()];
    lines.extend(effect.lines());
    if let Some(snapshot) = effect.dom {
        return Ok(CommandOutput::dom(snapshot, fields));
    }
    let mut json = fields;
    json.insert("success".into(), true.into());
    Ok(CommandOutput::Data {
        json: json.into(),
        human: lines.join("\n"),
    })
}

/// The file an upload names, as Chrome, which runs elsewhere, can find it. One that
/// cannot be read is refused here, where the reason is still known.
fn readable_file(path: &Path) -> Result<PathBuf> {
    let invalid = |what: &str, e: std::io::Error| webpilot::WebPilotError::InvalidArgument {
        detail: format!("upload path {what}: {} ({e})", path.display()),
    };
    let resolved = std::fs::canonicalize(path).map_err(|e| invalid("not found", e))?;
    let file = std::fs::File::open(&resolved).map_err(|e| invalid("not readable", e))?;
    if !file
        .metadata()
        .map_err(|e| invalid("not readable", e))?
        .is_file()
    {
        return Err(webpilot::WebPilotError::InvalidArgument {
            detail: format!("upload path is not a regular file: {}", resolved.display()),
        }
        .into());
    }
    Ok(resolved)
}

pub(crate) const PAGE_WAS_LOADING: &str = "The page was still loading, and its controls may not answer until it has: see whether this did anything";

/// What an action did, beyond having succeeded.
pub(super) struct Effect {
    tab_id: Option<String>,
    pub dom: Option<DomSnapshot>,
    url_changed: Option<String>,
    new_tab: Option<TabInfo>,
    capture_error: Option<String>,
    asks_for_file: bool,
    page_was_loading: bool,
    downloads: Vec<Download>,
    dialogs: Vec<Dialog>,
}

impl Effect {
    /// Run a `Command::Action` and read its reply.
    pub async fn of<T: Transport>(transport: &mut T, action: Command) -> Result<Self> {
        match transport.send(action).await? {
            ResponseData::Action {
                success,
                tab_id,
                error,
                dom,
                url_changed,
                new_tab,
                capture_error,
                asks_for_file,
                page_was_loading,
                downloads,
                dialogs,
            } => lift_error(
                success,
                error,
                Self {
                    tab_id,
                    dom,
                    url_changed,
                    new_tab,
                    capture_error,
                    asks_for_file,
                    page_was_loading,
                    downloads,
                    dialogs,
                },
            ),
            ResponseData::Error { error } => Err(error.into()),
            _ => anyhow::bail!("Unexpected response shape"),
        }
    }

    /// That the action succeeded, and where.
    pub fn success_line(&self) -> String {
        match &self.tab_id {
            Some(tab) => format!("OK in tab {}", line_safe(tab)),
            None => "OK".to_owned(),
        }
    }

    /// The JSON fields of everything that happened, the snapshot aside.
    pub fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut fields = serde_json::Map::new();
        let mut put = |key: &str, value| fields.insert(key.to_owned(), value);
        if let Some(tab) = &self.tab_id {
            put("tab_id", json!(tab));
        }
        if let Some(url) = &self.url_changed {
            put("url_changed", json!(url));
        }
        if let Some(tab) = &self.new_tab {
            put("new_tab", json!(tab));
        }
        if let Some(error) = &self.capture_error {
            put("capture_error", json!(error));
        }
        if self.asks_for_file {
            put("asks_for_file", json!(true));
        }
        if self.page_was_loading {
            put("page_was_loading", json!(true));
        }
        if !self.downloads.is_empty() {
            put("downloads", json!(self.downloads));
        }
        if !self.dialogs.is_empty() {
            put("dialogs", json!(self.dialogs));
        }
        fields
    }

    /// The same as lines of text.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(url) = &self.url_changed {
            lines.push(format!("URL changed: {}", line_safe_clip(url, 200)));
        }
        if let Some(tab) = &self.new_tab {
            lines.push(tab.opened_line());
        }
        if let Some(error) = &self.capture_error {
            lines.push(format!(
                "Capture failed (the action itself succeeded): {error} — capture the page again instead of repeating the action"
            ));
        }
        if self.asks_for_file {
            lines.push(
                "The page asked for a file and got none: upload it to the control that asks".into(),
            );
        }
        if self.page_was_loading {
            lines.push(PAGE_WAS_LOADING.into());
        }
        lines.extend(self.downloads.iter().map(Download::to_line));
        lines.extend(self.dialogs.iter().map(Dialog::to_line));
        lines
    }
}
