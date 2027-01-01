use std::time::Duration;

use anyhow::Result;
use clap::Args;
use webpilot::protocol::{Command, ResponseData};

use super::{seconds, whole_ms};
use crate::output::CommandOutput;
use crate::transport::{Transport, lift_error};

#[derive(Args)]
pub struct EvalArgs {
    /// JavaScript to evaluate in the page; an object or array prints as JSON.
    // Free-text JS legitimately starts with `-` (a negative literal, unary
    // minus, prefix decrement) — accept it as the value, not a flag.
    #[arg(allow_hyphen_values = true)]
    pub code: String,

    /// How long the code may run [default: `[timeouts] cdp_send_ms`].
    #[arg(long, value_name = "SECONDS", value_parser = seconds)]
    pub timeout: Option<Duration>,
}

pub async fn run<T: Transport>(transport: &mut T, args: EvalArgs) -> Result<CommandOutput> {
    let result = transport
        .send(Command::Eval {
            code: args.code,
            timeout_ms: args.timeout.map(whole_ms),
        })
        .await?;

    match result {
        ResponseData::Eval {
            success,
            tab_id,
            result,
            error,
        } => {
            lift_error(success, error, ())?;
            let stdout = result.unwrap_or_else(|| "undefined".into());
            Ok(CommandOutput::Content {
                stdout: stdout.clone(),
                json: serde_json::json!({"success": true, "tab_id": tab_id, "result": stdout}),
                note: None,
            })
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}
