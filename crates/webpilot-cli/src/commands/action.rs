use std::time::Duration;

use anyhow::Result;
use clap::Args;
use serde_json::json;
use webpilot::Action;
use webpilot::protocol::{Command, ResponseData};

use webpilot::types::{Dialog, DomSnapshot, Download, TabInfo, line_safe, line_safe_clip};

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

    /// Auto-capture DOM after the action.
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
    args.action.validate_snapshot(args.snapshot_id.as_deref())?;
    // Resolve an upload path against the CLI's working directory and confirm it
    // is a readable regular file BEFORE it crosses the wire. Otherwise a relative
    // path would be re-interpreted against Chrome's own cwd (browser mode runs a
    // separate Chrome), and a bad path would surface as a raw CDP error instead
    // of a typed InvalidArgument. `canonicalize` proves the path resolves; a
    // directory, a special file, or an unreadable file (mode 000) would still
    // pass it and then fail deep in `DOM.setFileInputFiles` as an untyped `Other`
    // (exit 1) — so confirm a regular, openable file here and fail as a typed
    // `InvalidArgument` (exit 7) naming the path.
    if let Action::Upload { path, .. } = &mut args.action {
        let resolved =
            std::fs::canonicalize(&path).map_err(|e| webpilot::WebPilotError::InvalidArgument {
                detail: format!("upload path not found: {} ({e})", path.display()),
            })?;
        if !std::fs::metadata(&resolved)
            .map_err(|e| webpilot::WebPilotError::InvalidArgument {
                detail: format!("upload path not readable: {} ({e})", resolved.display()),
            })?
            .is_file()
        {
            return Err(webpilot::WebPilotError::InvalidArgument {
                detail: format!("upload path is not a regular file: {}", resolved.display()),
            }
            .into());
        }
        std::fs::File::open(&resolved).map_err(|e| webpilot::WebPilotError::InvalidArgument {
            detail: format!("upload file not readable: {} ({e})", resolved.display()),
        })?;
        *path = resolved;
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
    let mut lines = vec![match &effect.tab_id {
        Some(tab) => format!("OK in tab {}", line_safe(tab)),
        None => "OK".to_owned(),
    }];
    lines.extend(effect.lines());
    if let Some(snapshot) = effect.dom {
        return Ok(snapshot_after(snapshot, fields));
    }
    let mut json = fields;
    json.insert("success".into(), true.into());
    Ok(CommandOutput::Data {
        json: json.into(),
        human: lines.join("\n"),
    })
}

/// What an action did, beyond having succeeded.
pub(super) struct Effect {
    tab_id: Option<String>,
    pub dom: Option<DomSnapshot>,
    url_changed: Option<String>,
    new_tab: Option<TabInfo>,
    capture_error: Option<String>,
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
                    downloads,
                    dialogs,
                },
            ),
            ResponseData::Error { error } => Err(error.into()),
            _ => anyhow::bail!("Unexpected response shape"),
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
        lines.extend(self.downloads.iter().map(Download::to_line));
        lines.extend(self.dialogs.iter().map(Dialog::to_line));
        lines
    }
}

/// The snapshot an action's `--capture` took, with what the action did beside it.
pub(super) fn snapshot_after(
    mut snapshot: DomSnapshot,
    fields: serde_json::Map<String, serde_json::Value>,
) -> CommandOutput {
    snapshot.omit_offscreen();
    CommandOutput::dom(snapshot, fields)
}
