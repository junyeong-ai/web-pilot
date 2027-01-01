use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::Value;
use webpilot::protocol::{Command, ResponseData};
use webpilot::types::{ConsoleEntry, ConsoleLevel, ConsoleSource, line_safe, line_safe_clip};

use crate::output::CommandOutput;
use crate::transport::{Transport, lift_error};

/// The most entries one read shows, the newest ones.
const SHOWN: usize = 100;
/// The most calls Chrome keeps of a page.
const CHROME_KEEPS: usize = 1000;
/// The most characters of a message that are shown.
const MESSAGE: usize = 2000;
/// The frames of a stack that are shown.
const FRAMES: usize = 3;

#[derive(Args)]
pub struct ConsoleArgs {
    #[command(subcommand)]
    pub command: ConsoleCommand,
}

#[derive(Subcommand)]
pub enum ConsoleCommand {
    /// Print the newest messages since the page loaded: what it logged, the exceptions
    /// and rejections it left unhandled, and what Chrome says of it, such as a file that
    /// did not load.
    Read {
        /// Only this level: log, error, warn, info or debug.
        #[arg(long)]
        level: Option<ConsoleLevel>,
        /// Only from this time on (ms epoch), as an earlier read printed it.
        #[arg(long)]
        since: Option<u64>,
    },
    /// Forget the messages so far.
    Clear,
}

pub async fn run<T: Transport>(transport: &mut T, args: ConsoleArgs) -> Result<CommandOutput> {
    let (level, command) = match args.command {
        ConsoleCommand::Read { level, since } => (level, Command::ConsoleRead { since }),
        ConsoleCommand::Clear => (None, Command::ConsoleClear),
    };
    match transport.send(command).await? {
        ResponseData::ConsoleEvents { events } => {
            let mut entries = entries(&events);
            entries.retain(|entry| level.is_none_or(|level| entry.level == level));
            let older = entries.len().saturating_sub(SHOWN);
            entries.drain(..older);
            let truncated = older > 0 || events.len() >= CHROME_KEEPS;
            let mut human = if entries.is_empty() {
                "(no console messages)".to_owned()
            } else {
                entries.iter().map(row).collect::<Vec<_>>().join("\n")
            };
            if truncated {
                crate::output::push_note(&mut human, "--- older messages are left out ---");
            }
            Ok(CommandOutput::Data {
                json: serde_json::json!({ "entries": entries, "truncated": truncated }),
                human,
            })
        }
        ResponseData::CommandResult { success, error, .. } => {
            lift_error(success, error, CommandOutput::Ok("OK".into()))
        }
        ResponseData::Error { error } => Err(error.into()),
        _ => anyhow::bail!("Unexpected response shape"),
    }
}

/// An entry as an agent reads it, after the time that `--since` takes.
fn row(entry: &ConsoleEntry) -> String {
    let label = match entry.source {
        ConsoleSource::Console => entry.level.to_string(),
        source => source.to_string(),
    };
    let place = match &entry.location {
        Some(location) => format!(" ({})", line_safe_clip(location, 200)),
        None => String::new(),
    };
    format!(
        "[{}] [{label}] {}{place}",
        entry.timestamp,
        line_safe(&entry.message)
    )
}

/// What the events say, oldest first.
fn entries(events: &[Value]) -> Vec<ConsoleEntry> {
    // A rejection that was handled late is taken back.
    let revoked: Vec<&Value> = events
        .iter()
        .filter(|event| event["method"] == "Runtime.exceptionRevoked")
        .map(|event| &event["params"]["exceptionId"])
        .collect();
    let mut entries: Vec<ConsoleEntry> = events
        .iter()
        .filter(|event| !revoked.contains(&&event["params"]["exceptionDetails"]["exceptionId"]))
        .filter_map(entry)
        .collect();
    entries.sort_by_key(|entry| entry.timestamp);
    entries
}

fn entry(event: &Value) -> Option<ConsoleEntry> {
    let params = &event["params"];
    let (source, level, message, place, time) = match event["method"].as_str()? {
        "Runtime.consoleAPICalled" => {
            let level = match params["type"].as_str()? {
                "error" | "assert" => ConsoleLevel::Error,
                "warning" => ConsoleLevel::Warn,
                "info" => ConsoleLevel::Info,
                "debug" => ConsoleLevel::Debug,
                "endGroup" | "clear" => return None,
                _ => ConsoleLevel::Log,
            };
            let words: Vec<String> = params["args"].as_array()?.iter().map(shown).collect();
            let place = &params["stackTrace"]["callFrames"][0];
            let time = &params["timestamp"];
            (ConsoleSource::Console, level, words.join(" "), place, time)
        }
        "Runtime.exceptionThrown" => {
            let details = &params["exceptionDetails"];
            let text = details["text"].as_str()?;
            // Chrome tells the two apart in these words alone.
            let source = if text.contains("(in promise)") {
                ConsoleSource::Rejection
            } else {
                ConsoleSource::Exception
            };
            let message = match details.get("exception") {
                Some(exception) => format!("{text} {}", shown(exception)),
                None => text.to_owned(),
            };
            let time = &params["timestamp"];
            (source, ConsoleLevel::Error, message, details, time)
        }
        "Log.entryAdded" => {
            let entry = &params["entry"];
            let level = match entry["level"].as_str()? {
                "error" => ConsoleLevel::Error,
                "warning" => ConsoleLevel::Warn,
                "verbose" => ConsoleLevel::Debug,
                _ => ConsoleLevel::Info,
            };
            let message = entry["text"].as_str()?.to_owned();
            (
                ConsoleSource::Browser,
                level,
                message,
                entry,
                &entry["timestamp"],
            )
        }
        _ => return None,
    };
    Some(ConsoleEntry {
        source,
        level,
        message: clipped(message),
        location: location(place),
        timestamp: time.as_f64()? as u64,
    })
}

/// A value as the console shows it, an error with the start of its stack.
fn shown(value: &Value) -> String {
    let text = match (value.get("value"), value["description"].as_str()) {
        (Some(Value::String(text)), _) => text,
        (_, Some(description)) => description,
        (Some(value), None) => return value.to_string(),
        (None, None) => value["type"].as_str().unwrap_or_default(),
    };
    let mut frames = 0;
    text.lines()
        .map(str::trim)
        .take_while(|line| {
            frames += usize::from(line.starts_with("at "));
            frames <= FRAMES
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The place in a script, or the address, that `place` names.
fn location(place: &Value) -> Option<String> {
    let url = place["url"].as_str().filter(|url| !url.is_empty())?;
    let number = |key: &str| place[key].as_u64().map(|n| n + 1);
    Some(match (number("lineNumber"), number("columnNumber")) {
        (Some(line), Some(column)) => format!("{url}:{line}:{column}"),
        _ => url.to_owned(),
    })
}

fn clipped(message: String) -> String {
    match message.char_indices().nth(MESSAGE) {
        Some((end, _)) => format!("{}…", &message[..end]),
        None => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn events_read_as_the_console_shows_them() {
        let call = |kind: &str, args: Value, timestamp: f64| {
            json!({"method": "Runtime.consoleAPICalled", "params": {
                "type": kind, "args": args, "timestamp": timestamp,
                "stackTrace": {"callFrames": [{"url": "app.js", "lineNumber": 4, "columnNumber": 1}]},
            }})
        };
        let rejected = |id: u32, text: &str| {
            json!({"method": "Runtime.exceptionThrown", "params": {"timestamp": 30.0, "exceptionDetails": {
                "exceptionId": id, "text": "Uncaught (in promise)",
                "exception": {"type": "object", "description": text},
            }}})
        };
        let events = [
            json!({"method": "Log.entryAdded", "params": {"entry": {
                "level": "error", "text": "Failed to load resource", "url": "http://x/a.png", "timestamp": 20.9,
            }}}),
            call(
                "warning",
                json!([{"type": "string", "value": "slow\n[1] [log] forged"}, {"type": "number", "value": 3, "description": "3"}, {"type": "undefined"}, {"type": "object", "subtype": "null", "value": null}]),
                10.0,
            ),
            call("endGroup", json!([]), 11.0),
            rejected(1, "Error: kept\n    at a\n    at b\n    at c\n    at d"),
            rejected(2, "Error: handled late"),
            json!({"method": "Runtime.exceptionRevoked", "params": {"exceptionId": 2}}),
        ];
        let rows: Vec<String> = entries(&events).iter().map(row).collect();
        assert_eq!(
            rows,
            [
                "[10] [warn] slow [1] [log] forged 3 undefined null (app.js:5:2)",
                "[20] [browser] Failed to load resource (http://x/a.png)",
                "[30] [rejection] Uncaught (in promise) Error: kept at a at b at c",
            ]
        );
    }
}
