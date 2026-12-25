//! Without `--json`, a result goes to stdout and an error to stderr, so a pipe
//! or a shell substitution receives the result and nothing else. Both commands
//! here end before any Chrome launch.

use std::process::Command;

#[test]
fn a_result_goes_to_stdout_and_an_error_to_stderr() {
    let home = std::env::temp_dir().join(format!("webpilot-streams-{}", std::process::id()));
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_webpilot"))
            .args(args)
            .env("WEBPILOT_HOME", &home)
            .env("WEBPILOT_DATA_HOME", home.join("data"))
            .output()
            .expect("spawn webpilot")
    };

    let result = run(&["policy", "list"]);
    assert!(result.status.success());
    assert!(!result.stdout.is_empty() && result.stderr.is_empty());

    let error = run(&["action", "click", "1"]);
    assert_eq!(error.status.code(), Some(7));
    assert!(error.stdout.is_empty() && !error.stderr.is_empty());

    let _ = std::fs::remove_dir_all(&home);
}
