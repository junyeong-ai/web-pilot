use std::time::Duration;

use anyhow::Result;
use clap::Args;
use webpilot::protocol::{Command, ResponseData};
use webpilot::wait::WaitCondition;

use super::{capture, seconds, whole_ms};
use crate::output::CommandOutput;
use crate::transport::{Transport, lift_error};

/// What a wait says that was over as it began. A spinner waited out before it came
/// reads as done otherwise.
pub(crate) const ALREADY: &str = "OK: already the case when the wait began";

#[derive(Args)]
pub struct WaitArgs {
    #[command(subcommand)]
    pub condition: WaitCondition,

    /// How long to wait.
    #[arg(long, global = true, value_name = "SECONDS", value_parser = seconds, default_value = "10")]
    pub timeout: Duration,

    /// Then capture what is in view, as `capture` does.
    #[arg(long, global = true)]
    pub capture: bool,
}

pub async fn run<T: Transport>(transport: &mut T, args: WaitArgs) -> Result<CommandOutput> {
    dispatch(transport, args, None).await
}

/// Send a wait. `request_id` lets an MCP client cancel it.
pub async fn dispatch<T: Transport>(
    transport: &mut T,
    args: WaitArgs,
    request_id: Option<String>,
) -> Result<CommandOutput> {
    let result = transport
        .send(Command::Wait {
            request_id,
            condition: args.condition,
            timeout_ms: whole_ms(args.timeout),
        })
        .await?;

    match result {
        ResponseData::Wait {
            success,
            already,
            error,
        } => {
            lift_error(success, error, ())?;
            if args.capture {
                let mut extra = serde_json::Map::new();
                extra.insert("wait_already".into(), already.into());
                return capture::in_view(transport, extra).await;
            }
            Ok(CommandOutput::Data {
                json: serde_json::json!({ "success": true, "already": already }),
                human: if already { ALREADY } else { "OK" }.into(),
            })
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}
