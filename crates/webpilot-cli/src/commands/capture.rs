use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Args;
use webpilot::capture::{CaptureField, CaptureOpts};
use webpilot::protocol::{Command, ResponseData};
use webpilot::snapshot::DomSnapshot;

use super::{seconds, whole_ms};
use crate::output::CommandOutput;
use crate::transport::Transport;

#[derive(Args)]
pub struct CaptureArgs {
    /// What to extract, one or more, as in `dom,screenshot`.
    #[arg(long, value_enum, num_args = 1.., value_delimiter = ',', default_values_t = vec![CaptureField::Dom])]
    pub include: Vec<CaptureField>,

    /// Navigate to this URL, then capture the page it loads.
    #[arg(long)]
    pub url: Option<String>,

    /// With --url: answer OK to the "leave site?" dialog the current page raises
    /// on being left. Without it the page is kept unless `[chrome] accept_dialogs`.
    #[arg(long, requires = "url")]
    pub accept_dialogs: bool,

    /// With --url: how long the page may take to load [default: `[timeouts] navigation_ms`].
    #[arg(long, requires = "url", value_name = "SECONDS", value_parser = seconds)]
    pub timeout: Option<Duration>,

    /// Save the screenshot, in full size, the PDF or the accessibility tree here,
    /// replacing a file that is there. Takes a capture that includes exactly one of them.
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    #[command(flatten)]
    pub opts: CaptureOpts,
}

/// Where `--output` puts the one file the capture saves, checked before the capture
/// loads a page.
fn output_path(output: &Path, include: &[CaptureField]) -> Result<PathBuf> {
    let invalid = |detail: String| webpilot::WebPilotError::InvalidArgument { detail };
    let files = [
        CaptureField::Screenshot,
        CaptureField::Pdf,
        CaptureField::Accessibility,
    ];
    if files.iter().filter(|file| include.contains(file)).count() != 1 {
        return Err(invalid(
            "--output names one file: include exactly one of screenshot, pdf, accessibility".into(),
        )
        .into());
    }
    let path = std::path::absolute(output)?;
    if path.is_dir() || !path.parent().is_some_and(Path::is_dir) {
        return Err(invalid(format!(
            "--output {} is not a file path in an existing directory",
            path.display()
        ))
        .into());
    }
    Ok(path)
}

/// Move a saved file to where `--output` wants it, which may be another filesystem.
fn place(saved: String, output: Option<&Path>) -> Result<String> {
    let Some(output) = output else {
        return Ok(saved);
    };
    std::fs::copy(&saved, output)
        .with_context(|| format!("Cannot save to {}; it is at {saved}", output.display()))?;
    let _ = std::fs::remove_file(&saved);
    Ok(output.to_string_lossy().into_owned())
}

/// What is in view after something else has run, which `extra` tells of.
pub(super) async fn in_view<T: Transport>(
    transport: &mut T,
    extra: serde_json::Map<String, serde_json::Value>,
) -> Result<CommandOutput> {
    let capture = Command::Capture {
        include: vec![CaptureField::Dom],
        opts: CaptureOpts::default(),
        url: None,
        accept_dialogs: false,
        timeout_ms: None,
    };
    match transport.send(capture).await? {
        ResponseData::Capture {
            dom: Some(page), ..
        } => Ok(CommandOutput::dom(page, extra)),
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}

pub async fn run<T: Transport>(transport: &mut T, mut args: CaptureArgs) -> Result<CommandOutput> {
    if args.opts.annotate && !args.include.contains(&CaptureField::Screenshot) {
        args.include.push(CaptureField::Screenshot);
    }
    args.opts.full_size = args.output.is_some();
    args.opts
        .validate(&args.include)
        .map_err(|m| webpilot::WebPilotError::InvalidArgument {
            detail: m.to_owned(),
        })?;

    let output = args
        .output
        .as_deref()
        .map(|output| output_path(output, &args.include))
        .transpose()?;

    let result = transport
        .send(Command::Capture {
            include: args.include,
            opts: args.opts,
            url: args.url,
            accept_dialogs: args.accept_dialogs,
            timeout_ms: args.timeout.map(whole_ms),
        })
        .await?;

    // The CLI is the single file writer. Headless transports return paths
    // directly; browser mode returns bytes inline (`pdf_b64`, the
    // accessibility JSON) for the CLI to persist.
    match result {
        ResponseData::Capture {
            mut dom,
            text,
            accessibility_tree,
            tab_id,
            screenshot_path,
            screenshot_width,
            screenshot_height,
            screenshot_scale,
            screenshot_error,
            pdf_path,
            pdf_b64,
            page_url,
            page_title,
            still_loading,
            downloads,
            dialogs,
        } => {
            let ax_path = match accessibility_tree {
                Some(tree) => {
                    let path = webpilot::dirs::artifact_path("accessibility", "json");
                    std::fs::write(&path, tree).context("Cannot save accessibility tree")?;
                    Some(path.to_string_lossy().into_owned())
                }
                None => None,
            };
            if let Some(text) = text {
                let snapshot = dom.get_or_insert_with(|| DomSnapshot {
                    page_url: page_url.clone(),
                    page_title: page_title.clone(),
                    tab_id: tab_id.clone(),
                    ..DomSnapshot::default()
                });
                snapshot.set_text(&text);
            }

            // Browser-mode PDF arrives base64-encoded; decode and write it.
            let pdf_written = if let Some(b64) = pdf_b64 {
                let bytes = base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    b64.as_bytes(),
                )
                .context("Cannot decode PDF bytes")?;
                let path = webpilot::dirs::artifact_path("capture", "pdf");
                std::fs::write(&path, bytes).context("Cannot save PDF")?;
                Some(path.to_string_lossy().into_owned())
            } else {
                None
            };
            let place = |saved: Option<String>| {
                saved
                    .map(|saved| place(saved, output.as_deref()))
                    .transpose()
            };
            let screenshot_path = place(screenshot_path)?;
            let pdf_path = place(pdf_path.or(pdf_written))?;
            let ax_path = place(ax_path)?;

            let mut extra = serde_json::Map::new();
            if !downloads.is_empty() {
                extra.insert(
                    "downloads".into(),
                    serde_json::to_value(&downloads).expect("Download serializes"),
                );
            }
            if !dialogs.is_empty() {
                extra.insert(
                    "dialogs".into(),
                    serde_json::to_value(&dialogs).expect("Dialog serializes"),
                );
            }
            for (key, value) in [
                ("accessibility_path", ax_path.as_deref()),
                ("screenshot_path", screenshot_path.as_deref()),
                ("pdf_path", pdf_path.as_deref()),
                ("screenshot_error", screenshot_error.as_deref()),
            ] {
                if let Some(v) = value {
                    extra.insert(key.into(), serde_json::json!(v));
                }
            }
            // The saved image's dimensions — and the downscale ratio when the
            // capture exceeded the long-edge cap — so coordinate math on the
            // image is possible (`coord / scale` = page pixels). Withholding
            // them made a downscaled full-page shot silently unmappable.
            if let Some(w) = screenshot_width {
                extra.insert("screenshot_width".into(), serde_json::json!(w));
            }
            if let Some(h) = screenshot_height {
                extra.insert("screenshot_height".into(), serde_json::json!(h));
            }
            if let Some(s) = screenshot_scale {
                extra.insert("screenshot_scale".into(), serde_json::json!(s));
            }

            if let Some(mut snapshot) = dom {
                // Its own header says which page was captured.
                snapshot.still_loading = still_loading;
                Ok(CommandOutput::dom(snapshot, extra))
            } else {
                // A file alone must still say which page it shows, and in which tab, or a
                // redirected `--url` or a switched iframe goes unnoticed.
                let page = DomSnapshot {
                    page_url,
                    page_title,
                    tab_id,
                    still_loading,
                    ..DomSnapshot::default()
                };
                let mut human = page.header_lines();
                human.extend(crate::output::dom_extra_lines(&extra));
                extra.insert("page_url".into(), serde_json::json!(page.page_url));
                extra.insert("tab_id".into(), serde_json::json!(page.tab_id));
                if !page.page_title.is_empty() {
                    extra.insert("page_title".into(), serde_json::json!(page.page_title));
                }
                if still_loading {
                    extra.insert("still_loading".into(), true.into());
                }
                Ok(CommandOutput::Data {
                    json: serde_json::Value::Object(extra),
                    human: human.join("\n"),
                })
            }
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}
