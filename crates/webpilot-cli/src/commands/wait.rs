use std::time::Duration;

use anyhow::Result;
use clap::Args;
use webpilot::protocol::{Command, ResponseData};
use webpilot::wait::WaitCondition;

use super::{seconds, whole_ms};
use crate::output::CommandOutput;
use crate::transport::{Transport, lift_error};

#[derive(Args)]
pub struct WaitArgs {
    #[command(subcommand)]
    pub condition: WaitCondition,

    /// How long to wait.
    #[arg(long, global = true, value_name = "SECONDS", value_parser = seconds, default_value = "10")]
    pub timeout: Duration,
}

pub async fn run<T: Transport>(transport: &mut T, args: WaitArgs) -> Result<CommandOutput> {
    dispatch(transport, args.condition, whole_ms(args.timeout), None).await
}

/// Send a wait. `request_id` lets an MCP client cancel it.
pub async fn dispatch<T: Transport>(
    transport: &mut T,
    condition: WaitCondition,
    timeout_ms: u64,
    request_id: Option<String>,
) -> Result<CommandOutput> {
    let result = transport
        .send(Command::Wait {
            request_id,
            condition,
            timeout_ms,
        })
        .await?;

    match result {
        ResponseData::Wait { success, error } => {
            lift_error(success, error, ())?;
            Ok(CommandOutput::Ok("OK".into()))
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}
