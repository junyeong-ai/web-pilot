//! Browser-mode end-to-end: drive the real `webpilot --browser` pipeline —
//! CLI → Unix socket → NM host → extension service worker → bridge.js —
//! against a real Chrome with the extension loaded, asserting on exit codes
//! and output. The same fixture page as the headless suite, so the two modes
//! are held to the same behavior.
//!
//! Opt-in: pass `-- --ignored`. Requires a **Chrome for Testing**
//! binary (`WEBPILOT_CHROME`, or the agent-browser layout that `find_chrome`
//! prefers): branded Chrome silently ignores `--load-extension` (removed in
//! 137), which this harness detects by the missing extension target and
//! reports precisely instead of timing out.
//!
//! Isolation — nothing global is touched:
//! - Chrome runs in a temp `--user-data-dir`, and the NM host manifest lives in
//!   `<user-data-dir>/NativeMessagingHosts/` (Chrome resolves user-level NM
//!   manifests against the active user data dir — verified on macOS + Linux).
//! - Chrome is launched with `WEBPILOT_HOME` pointing at a temp dir. The NM
//!   host it spawns inherits that environment, so the IPC socket, policies,
//!   and artifacts all land in the same isolated home the CLI probes.

mod common;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use common::{HOLD_FOREVER, code, spawn_server, stdout, wait_for};

const BIN: &str = env!("CARGO_BIN_EXE_webpilot");

struct BrowserFixture {
    observation: common::Observation,
    home: PathBuf,
    user_data_dir: PathBuf,
    chrome: Child,
}

impl Drop for BrowserFixture {
    fn drop(&mut self) {
        let _ = self.chrome.kill();
        let _ = self.chrome.wait();
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.user_data_dir);
    }
}

impl BrowserFixture {
    /// Run `webpilot --browser <args>` against the isolated home.
    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.arg("--browser")
            .args(args)
            .arg("--json")
            .env("WEBPILOT_HOME", &self.home);
        self.observation.apply(&mut cmd, args);
        let output = cmd.output().expect("spawn webpilot");
        self.observation.remember(&output);
        output
    }
}

/// The Chrome for Testing binary for this run. Branded Chrome is useless here
/// (it ignores `--load-extension`), so only explicit/CfT sources qualify.
fn chrome_binary() -> PathBuf {
    if let Ok(p) = std::env::var("WEBPILOT_CHROME") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").expect("HOME");
    let browsers = PathBuf::from(home).join(".agent-browser/browsers");
    let mut versions: Vec<_> = std::fs::read_dir(&browsers)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    // Natural version order, matching production `find_chrome`: lexicographic
    // ranks "99" above "120".
    versions.sort_by_key(|p| {
        p.file_name()
            .map(|n| {
                n.to_string_lossy()
                    .split('.')
                    .map(|c| c.parse::<u64>().unwrap_or(0))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    for dir in versions.into_iter().rev() {
        for rel in [
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-linux64/chrome",
        ] {
            let p = dir.join(rel);
            if p.exists() {
                return p;
            }
        }
    }
    panic!(
        "no Chrome for Testing found: set WEBPILOT_CHROME to a CfT binary \
         (branded Chrome cannot load the extension — `--load-extension` was removed)"
    );
}

/// Minimal HTTP GET against the DevTools endpoint (no client dependency).
/// HTTP/1.1 with `Connection: close` — the DevTools server silently drops
/// HTTP/1.0 requests (measured), and honors close so EOF delimits the body.
/// Every I/O step is bounded: this runs inside `wait_for` probes, and a probe
/// that can block forever would defeat the deadline that calls it (measured:
/// the server occasionally accepts and never responds during warmup).
fn http_get(port: u16, path: &str) -> String {
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return String::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return String::new();
    }
    let mut raw = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) => break, // timeout/reset: parse whatever arrived
        }
    }
    let raw = String::from_utf8_lossy(&raw);
    raw.split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default()
}

fn spawn_chrome(chrome: &Path, home: &Path, user_data_dir: &Path, extension_dir: &Path) -> Child {
    let mut cmd = Command::new(chrome);
    // The window the headless suite gets from the `[chrome] viewport_*`
    // defaults: the shared fixture places fixed-position controls for it, and
    // Chrome's own default window differs across versions (156: 756x356).
    cmd.args([
        "--headless=new",
        "--window-size=1280,720",
        &format!("--user-data-dir={}", user_data_dir.display()),
        &format!("--load-extension={}", extension_dir.display()),
        "--remote-debugging-port=0",
        "--no-first-run",
    ]);
    // Mirror the binary's WEBPILOT_CHROME_NO_SANDBOX opt-in: this harness spawns
    // Chrome directly (not via the CLI), so it must add --no-sandbox itself to
    // run in an unprivileged CI container.
    if matches!(
        std::env::var("WEBPILOT_CHROME_NO_SANDBOX")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    ) {
        cmd.arg("--no-sandbox");
    }
    cmd.arg("about:blank")
        .env("WEBPILOT_HOME", home)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn chrome")
}

/// Bring up Chrome with the extension and the NM manifest registered.
///
/// Two launches by design. The manifest must exist BEFORE the service worker's
/// startup `connectNative` — a manifest written later relies on the SW's retry
/// timers, which MV3 may have suspended by then. The manifest needs the
/// extension id; the manifest's pinned `key` makes that a stable constant, but
/// this harness reads it from Chrome's own DevTools target list on a throwaway
/// first launch — an independent cross-check that the id Chrome assigns matches
/// what the binary derives (`assets::expected_extension_id`) — then the real
/// launch connects on startup, deterministically.
fn launch(home: &Path, user_data_dir: &Path, extension_dir: &Path) -> Child {
    let chrome = chrome_binary();

    let mut discovery = spawn_chrome(&chrome, home, user_data_dir, extension_dir);
    let port_file = user_data_dir.join("DevToolsActivePort");
    let port: u16 = wait_for(Duration::from_secs(30), "DevToolsActivePort", || {
        std::fs::read_to_string(&port_file)
            .ok()
            .and_then(|s| s.lines().next().and_then(|l| l.parse().ok()))
    });
    let extension_id = wait_for(Duration::from_secs(15), "extension target", || {
        let targets: serde_json::Value =
            serde_json::from_str(&http_get(port, "/json")).unwrap_or(serde_json::Value::Null);
        targets.as_array().and_then(|ts| {
            ts.iter().find_map(|t| {
                let url = t["url"].as_str()?;
                url.strip_prefix("chrome-extension://")?
                    .split_once("/background/service-worker.js")
                    .map(|(id, _)| id.trim_end_matches('/').to_string())
            })
        })
    });
    let _ = discovery.kill();
    let _ = discovery.wait();
    let _ = std::fs::remove_file(&port_file);

    let nm_dir = user_data_dir.join("NativeMessagingHosts");
    std::fs::create_dir_all(&nm_dir).expect("nm dir");
    let manifest = serde_json::json!({
        "name": "com.webpilot.host",
        "description": "WebPilot e2e",
        "path": BIN,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{extension_id}/")],
    });
    std::fs::write(
        nm_dir.join("com.webpilot.host.json"),
        serde_json::to_string_pretty(&manifest).expect("static manifest"),
    )
    .expect("write nm manifest");

    spawn_chrome(&chrome, home, user_data_dir, extension_dir)
}

#[test]
#[ignore = "requires Chrome for Testing; run with --ignored"]
fn browser_behavioral_flow() {
    let base = spawn_server();
    // PID + nanos: a recycled PID must never resurrect a crashed run's profile
    // (a stale DevToolsActivePort would mis-route the discovery probe).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let stamp = format!("{}-{nanos}", std::process::id());
    let home = std::env::temp_dir().join(format!("webpilot-e2e-browser-{stamp}"));
    let user_data_dir = std::env::temp_dir().join(format!("webpilot-e2e-profile-{stamp}"));
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&user_data_dir).expect("user data dir");
    let extension_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extension");

    let chrome = launch(
        &home,
        &user_data_dir,
        &extension_dir.canonicalize().expect("ext dir"),
    );
    let fx = BrowserFixture {
        observation: Default::default(),
        home,
        user_data_dir,
        chrome,
    };

    // 0. The whole chain comes up: SW retry → host spawn → socket → status.
    wait_for(Duration::from_secs(30), "host connection", || {
        let out = fx.run(&["status"]);
        let v: serde_json::Value = serde_json::from_str(&stdout(&out)).ok()?;
        (v["connected"] == true).then_some(())
    });

    // 1. Open the fixture and capture: same assertions as headless step 1.
    let tab = fx.run(&["tab", "new", &base]);
    assert_eq!(code(&tab), 0, "tab new failed: {}", stdout(&tab));
    // The child iframe registers in webNavigation a beat after the main frame
    // settles, so a capture right after `tab new` may not count it yet —
    // re-capture until it appears, bounded. (Headless reads the CDP frame tree,
    // populated synchronously, so it has no such lag.)
    let mut cap = fx.run(&["capture", "--include", "dom"]);
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&stdout(&cap)).expect("capture json");
    for _ in 0..15 {
        if snapshot["subframes"] == 2 {
            break;
        }
        cap = fx.run(&["capture", "--include", "dom"]);
        snapshot = serde_json::from_str(&stdout(&cap)).expect("capture json");
    }
    assert_eq!(code(&cap), 0, "capture failed: {}", stdout(&cap));
    let elements = snapshot["elements"].as_array().expect("elements array");
    assert!(
        elements.iter().any(|e| e["tag"] == "button"),
        "button must be indexed: {}",
        stdout(&cap)
    );
    assert!(
        elements.iter().any(|e| e["tag"] == "input"),
        "input must be indexed: {}",
        stdout(&cap)
    );
    assert_eq!(
        snapshot["subframes"],
        2,
        "from the main frame, subframes counts every nested http iframe — the /frame iframe and the /nested iframe inside it: {}",
        stdout(&cap)
    );
    // `--include text` must include open-shadow-root text in browser mode too
    // (headless parity): the shadow root carries "shadowonlyprose", which plain
    // `innerText` drops at the shadow boundary.
    let text_cap = fx.run(&["capture", "--include", "text"]);
    assert_eq!(
        code(&text_cap),
        0,
        "text capture failed: {}",
        stdout(&text_cap)
    );
    let text_json: serde_json::Value =
        serde_json::from_str(&stdout(&text_cap)).expect("text capture json");
    assert!(
        text_json["text_content"]
            .as_str()
            .is_some_and(|t| t.contains("shadowonlyprose")),
        "capture --include text must include open-shadow-root text in browser mode too: {}",
        stdout(&text_cap)
    );
    // Browser parity: `wait --until text` is case-insensitive and shadow-piercing,
    // like find/text-capture. "go" matches the "Go" button; "SHADOWONLYPROSE"
    // matches the shadow-only prose.
    assert_eq!(
        code(&fx.run(&["wait", "--timeout", "3", "text", "go"])),
        0,
        "browser wait text must be case-insensitive: {}",
        stdout(&fx.run(&["wait", "--timeout", "3", "text", "go"]))
    );
    assert_eq!(
        code(&fx.run(&["wait", "--timeout", "3", "text", "SHADOWONLYPROSE"])),
        0,
        "browser wait text must pierce open shadow roots: {}",
        stdout(&fx.run(&["wait", "--timeout", "3", "text", "SHADOWONLYPROSE"]))
    );

    // Browser parity: `console read` / `network read` before the corresponding
    // `start` is a typed not-active error (exit 7), not an empty success — runs
    // before any `console start`/`network start` below.
    assert_eq!(
        code(&fx.run(&["console", "read"])),
        7,
        "browser console read before start must be a typed not-active error (exit 7): {}",
        stdout(&fx.run(&["console", "read"]))
    );
    assert_eq!(
        code(&fx.run(&["network", "read"])),
        7,
        "browser network read before start must be a typed not-active error (exit 7): {}",
        stdout(&fx.run(&["network", "read"]))
    );

    let button_index = elements
        .iter()
        .find(|e| e["tag"] == "button")
        .and_then(|e| e["index"].as_u64())
        .expect("button index")
        .to_string();

    // 2. Click by captured index; the handler sets the title.
    let click = fx.run(&["action", "click", &button_index]);
    assert_eq!(code(&click), 0, "click failed: {}", stdout(&click));
    let title = fx.run(&["eval", "document.title"]);
    assert!(
        stdout(&title).contains("clicked"),
        "click should have run the handler: {}",
        stdout(&title)
    );

    // 2a-key. An unknown key must return the typed InvalidArgument (exit 7), like
    //     headless — not ConnectionLost. The worker's error must be the wrapped
    //     `{success:false, error}` Action shape; a bare error object would parse as
    //     a malformed Action and mislabel exit 3.
    let badkey = fx.run(&["action", "key-press", "NotARealKey123"]);
    assert_eq!(
        code(&badkey),
        7,
        "an unknown key-press must be InvalidArgument (7), not ConnectionLost: {}",
        stdout(&badkey)
    );

    // 2b. Hover rides the CDP input path in this mode too (bridge resolves the
    //     element centre, the worker moves the real cursor) — exercising the
    //     coordinate handoff end-to-end, same as headless `do_hover`.
    let hover = fx.run(&["action", "hover", &button_index]);
    assert_eq!(code(&hover), 0, "hover failed: {}", stdout(&hover));

    // 2c. Upload sets a file on the input the index addressed — snapshot
    //     identity handed to CDP as an object reference (the objectId resolved
    //     in the content-script's ISOLATED world), parity with headless. Prove
    //     the file landed on #file; uploading onto a non-file element is a typed
    //     InvalidArgument (exit 7) caught at the bridge before any CDP sink.
    let cap_up = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&cap_up), 0);
    let up_snapshot: serde_json::Value =
        serde_json::from_str(&stdout(&cap_up)).expect("capture json");
    let index_by_id = |id: &str| -> String {
        up_snapshot["elements"]
            .as_array()
            .expect("elements")
            .iter()
            .find(|e| e["id"] == id)
            .and_then(|e| e["index"].as_u64())
            .unwrap_or_else(|| panic!("element #{id} not captured: {}", stdout(&cap_up)))
            .to_string()
    };
    let file_index = index_by_id("file");
    let upload_src = fx.home.join("upload-src.txt");
    std::fs::write(&upload_src, b"payload").expect("write upload fixture");
    let src = upload_src.to_str().unwrap();
    let up = fx.run(&["action", "upload", &file_index, src]);
    assert_eq!(code(&up), 0, "upload failed: {}", stdout(&up));
    let fcount = fx.run(&["eval", "document.getElementById('file').files.length"]);
    let fc: serde_json::Value = serde_json::from_str(&stdout(&fcount)).expect("eval json");
    assert_eq!(
        fc["result"].as_str(),
        Some("1"),
        "upload must place exactly one file on #file: {}",
        stdout(&fcount)
    );
    let bad = fx.run(&["action", "upload", &button_index, src]);
    assert_eq!(
        code(&bad),
        7,
        "upload onto a non-file element must be InvalidArgument: {}",
        stdout(&bad)
    );

    // 2d. The object handoff reaches a file input inside an OPEN SHADOW ROOT —
    //     the snapshot pierces shadow and the ISOLATED-world objectId crosses
    //     the boundary a document-root selector cannot. Parity with headless.
    let shadow_index = index_by_id("shadowfile");
    let up_shadow = fx.run(&["action", "upload", &shadow_index, src]);
    assert_eq!(
        code(&up_shadow),
        0,
        "shadow-root upload failed: {}",
        stdout(&up_shadow)
    );
    let scount = fx.run(&[
        "eval",
        "document.getElementById('shadowhost').shadowRoot.getElementById('shadowfile').files.length",
    ]);
    let sc: serde_json::Value = serde_json::from_str(&stdout(&scount)).expect("eval json");
    assert_eq!(
        sc["result"].as_str(),
        Some("1"),
        "object-handoff upload must reach a shadow-root file input: {}",
        stdout(&scount)
    );

    // 2e. `fetch` runs as a debugger-routed MAIN-world eval (no contextId,
    //     CSP-exempt) and returns the response body — a same-origin GET against
    //     the fixture server comes back with the page markup, parity with the
    //     headless suite.
    let fetched = fx.run(&["fetch", &base]);
    assert_eq!(code(&fetched), 0, "fetch failed: {}", stdout(&fetched));
    assert!(
        stdout(&fetched).contains("shadowhost") || stdout(&fetched).contains("<button"),
        "fetch must return the page body: {}",
        stdout(&fetched)
    );

    // 2e-bin. A binary (non-UTF8) response fails loud, not a lossy-decoded
    //     string under a success status — headless parity. `/binary` serves raw
    //     non-UTF8 bytes; the error names the cause.
    let bin = fx.run(&["fetch", &format!("{base}/binary")]);
    assert_eq!(
        code(&bin),
        1,
        "fetch of a binary body must fail loud (exit 1), not succeed with mojibake: {}",
        stdout(&bin)
    );
    assert!(
        stdout(&bin).contains("not valid UTF-8"),
        "the binary-fetch error must name the cause (not valid UTF-8): {}",
        stdout(&bin)
    );

    // 2e-dlg. A click whose handler fires confirm()/prompt() must not raise a
    //     native modal on the tab (the override covers EVERY frame), and the
    //     accept-with-default semantics match headless: confirm answers true,
    //     prompt returns its default stringified.
    let cap_dlg = fx.run(&["capture", "--include", "dom"]);
    let dlg_index = serde_json::from_str::<serde_json::Value>(&stdout(&cap_dlg))
        .expect("capture json")["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "dlg")
        .and_then(|e| e["index"].as_u64())
        .expect("dlg indexed")
        .to_string();
    assert_eq!(
        code(&fx.run(&["action", "click", &dlg_index])),
        0,
        "clicking the dialog button failed"
    );
    assert!(
        stdout(&fx.run(&[
            "eval",
            "window.__dlg && window.__dlg[0] === false && window.__dlg[1] === null ? 'parity' : JSON.stringify(window.__dlg)",
        ]))
        .contains("parity"),
        "confirm must answer true and prompt must return its default (headless parity)"
    );

    // 2e-mkif. A dialog from a frame the click handler CREATED must be
    //     intercepted too: the per-action override covers only frames that
    //     existed when the action started, so the pinned tab's onCommitted
    //     hook injects the override into each newly committed document.
    //     `#mkif` spawns an iframe whose script alerts at +400ms — without
    //     the hook the native modal wedges the tab and the capture below
    //     times out instead of succeeding.
    let cap_mkif = fx.run(&["capture", "--include", "dom"]);
    let mkif_index = serde_json::from_str::<serde_json::Value>(&stdout(&cap_mkif))
        .expect("capture json")["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "mkif")
        .and_then(|e| e["index"].as_u64())
        .expect("mkif indexed")
        .to_string();
    assert_eq!(
        code(&fx.run(&["action", "click", &mkif_index])),
        0,
        "clicking the iframe-spawning button failed"
    );
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(
        code(&fx.run(&["capture", "--include", "dom"])),
        0,
        "a late alert from a handler-created iframe must be intercepted, never wedge the tab"
    );

    // 2f. A click that triggers a SAME-TAB navigation (here `location.href` to a
    //     deliberately-slow `/slow`) must be detected and waited out: the action
    //     registers a commit watch before dispatching, settles on the new
    //     document, and `--capture` snapshots the destination — not the dying
    //     pre-click page. Without the watch the immediate URL check would miss
    //     the still-in-flight navigation and capture the stale page.
    let recap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&recap), 0);
    let slow_snapshot: serde_json::Value =
        serde_json::from_str(&stdout(&recap)).expect("capture json");
    let slow_index = slow_snapshot["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "slownav")
        .and_then(|e| e["index"].as_u64())
        .expect("slownav index")
        .to_string();
    let navd = fx.run(&["action", "click", &slow_index, "--capture"]);
    assert_eq!(code(&navd), 0, "slow-nav click failed: {}", stdout(&navd));
    let navd_json: serde_json::Value = serde_json::from_str(&stdout(&navd)).expect("action json");
    assert!(
        navd_json["url_changed"]
            .as_str()
            .is_some_and(|u| u.ends_with("/slow")),
        "a click-triggered same-tab navigation must report url_changed=/slow: {}",
        stdout(&navd)
    );
    assert_eq!(
        navd_json["page_title"].as_str(),
        Some("slow-final"),
        "--capture must snapshot the settled destination, not the dying page: {}",
        stdout(&navd)
    );
    let back_to_base = fx.run(&["action", "navigate", &base]);
    assert_eq!(
        code(&back_to_base),
        0,
        "re-navigate failed: {}",
        stdout(&back_to_base)
    );

    // 2b. `action navigate` must work even when the bound tab is a non-http page
    //     (a fresh about:blank, a chrome:// tab) — navigate is how an agent
    //     REACHES an http page, so requiring one to start from is the bug. Drive
    //     the bound tab to about:blank out-of-band (so this doesn't depend on
    //     about:blank settling through the navigation pipeline), then navigate to
    //     base: it must succeed (0), not NoPage (8), and land on base. (Headless
    //     navigates its bound about:blank directly; this holds browser mode to it.)
    let _ = fx.run(&["eval", "window.location.href = 'about:blank'"]);
    std::thread::sleep(Duration::from_millis(600));
    let from_blank = fx.run(&["action", "navigate", &base]);
    assert_eq!(
        code(&from_blank),
        0,
        "navigate from a non-http bound tab must succeed, not NoPage: {}",
        stdout(&from_blank)
    );
    let landed = fx.run(&["eval", "location.href"]);
    let lj: serde_json::Value = serde_json::from_str(&stdout(&landed)).expect("eval json");
    // `eval` returns the JS string value JSON-encoded, so `location.href` comes
    // back quoted (`"http://…"`); assert base is present rather than the prefix.
    assert!(
        lj["result"]
            .as_str()
            .is_some_and(|u| u.contains(base.as_str())),
        "after navigating off a non-http tab the agent must be on base: {}",
        stdout(&landed)
    );

    // 2c. A `wait selector` whose document NAVIGATES mid-poll must survive
    //     (headless parity): the in-flight bridge send dies with the content
    //     script, and the worker re-arms against the new document with the
    //     remaining budget — /slowredir self-navigates to /redirtarget
    //     (#navgoal) ~800ms in, after the wait below is already polling.
    assert_eq!(
        code(&fx.run(&["action", "navigate", &format!("{base}/slowredir")])),
        0,
        "navigate to /slowredir failed"
    );
    let surv = fx.run(&["wait", "--timeout", "10", "selector", "#navgoal"]);
    assert_eq!(
        code(&surv),
        0,
        "browser wait selector must survive a mid-poll document navigation and \
         satisfy against the NEW document: {}",
        stdout(&surv)
    );
    // ...and a timed-out wait names WHAT was waited for (self-contained error).
    let wto = fx.run(&["wait", "--timeout", "1", "selector", "#never_appears"]);
    assert_eq!(
        code(&wto),
        5,
        "a never-matching selector must time out (5): {}",
        stdout(&wto)
    );
    assert!(
        stdout(&wto).contains("wait selector") && stdout(&wto).contains("#never_appears"),
        "the browser wait timeout must name the condition it waited for: {}",
        stdout(&wto)
    );
    assert_eq!(
        code(&fx.run(&["action", "navigate", &base])),
        0,
        "re-home after the wait-survival test failed"
    );

    // 2d. `click --ctrl/--shift` carries the modifier flags to the page's own
    //     handlers (headless parity — the wire path differs: router →
    //     dispatchActionToPage → the shared bridge).
    let _ = fx.run(&[
        "eval",
        "document.body.insertAdjacentHTML('beforeend', '<button id=modbtn onmousedown=\"this.dataset.mods=[event.ctrlKey,event.shiftKey,event.altKey,event.metaKey].join()\">mod</button>'); 'ok'",
    ]);
    let mod_cap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&mod_cap), 0, "modbtn capture failed");
    let mod_snap: serde_json::Value =
        serde_json::from_str(&stdout(&mod_cap)).expect("modbtn capture json");
    let modbtn = mod_snap["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "modbtn")
        .and_then(|e| e["index"].as_u64())
        .expect("modbtn index")
        .to_string();
    assert_eq!(
        code(&fx.run(&["action", "click", &modbtn, "--ctrl", "--shift"])),
        0,
        "browser modifier click failed"
    );
    fx.run(&["action", "key-press", "Escape"]);
    let mods_read = fx.run(&["eval", "document.getElementById('modbtn').dataset.mods"]);
    let mj: serde_json::Value = serde_json::from_str(&stdout(&mods_read)).expect("eval json");
    assert_eq!(
        mj["result"].as_str(),
        Some("\"true,true,false,false\""),
        "the page's pointer handler must see ctrl+shift in browser mode too: {}",
        stdout(&mods_read)
    );

    // 3. Stale-snapshot guard (the bridge is shared, so the typed error must
    //    hold in this mode too).
    let recap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&recap), 0);
    let _ = fx.run(&["eval", "document.getElementById('go').remove()"]);
    let stale = fx.run(&["action", "click", &button_index]);
    assert_eq!(
        code(&stale),
        4,
        "stale click must exit 4: {}",
        stdout(&stale)
    );
    assert!(
        stdout(&stale).contains("StaleSnapshot"),
        "{}",
        stdout(&stale)
    );

    // 4. Policy is enforced at the NM host — the browser-mode privileged sink.
    //    The host and the CLI share the isolated WEBPILOT_HOME (the host
    //    inherits it from Chrome), so they read the same store.
    let recap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&recap), 0);
    let set = fx.run(&["policy", "set", "--operation", "click", "--verdict", "deny"]);
    assert_eq!(code(&set), 0, "policy set failed: {}", stdout(&set));
    let denied = fx.run(&["action", "click", "1"]);
    assert_eq!(
        code(&denied),
        6,
        "denied click must exit 6: {}",
        stdout(&denied)
    );
    assert!(
        stdout(&denied).contains("PolicyDenied"),
        "{}",
        stdout(&denied)
    );
    let clear = fx.run(&["policy", "clear"]);
    assert_eq!(code(&clear), 0);

    // 4b. State-keeping commands (the state.js module): a console monitor
    //     records entries the agent produces, and a cookie set is readable
    //     back — covering the monitor-injection and cookie paths end to end.
    let started = fx.run(&["console", "start"]);
    assert_eq!(
        code(&started),
        0,
        "console start failed: {}",
        stdout(&started)
    );
    let logged = fx.run(&["eval", "console.log('e2e-browser-console-marker')"]);
    assert_eq!(code(&logged), 0);
    let logs = fx.run(&["console", "read"]);
    assert!(
        stdout(&logs).contains("e2e-browser-console-marker"),
        "console monitor must record entries: {}",
        stdout(&logs)
    );
    // Browser mode injects the recorder at navigation settle — it drives the
    // user's own Chrome, where a document-start MAIN-world injection is either a
    // registered content script reaching every tab they browse or a debugger
    // attach that leaves Chrome's banner up for the session. So it cannot cover a
    // document's load window, and every read must SAY that rather than letting an
    // empty buffer read as a quiet page. This is the mode difference stated as a
    // value, so it cannot drift into silence.
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stdout(&logs)).expect("console read json")["covers_load"],
        serde_json::Value::Bool(false),
        "browser mode injects at settle, so a read must not claim it covered the load: {}",
        stdout(&logs)
    );

    // 4b-error. The exception and rejection sources reach the agent through
    //           browser mode's OWN read projection, which drops any entry whose
    //           `source` is not one it knows — a value missing from that list
    //           would make every such entry vanish silently, and the
    //           `console.log` marker above would not notice. Scheduled rather
    //           than thrown inline: an `eval` exception is returned to the
    //           caller, never dispatched as the page's own uncaught error.
    let _ = fx.run(&["console", "clear"]);
    let scheduled = fx.run(&[
        "eval",
        "setTimeout(function () { null.browserExceptionMarker; }, 0); \
         setTimeout(function () { Promise.reject(new Error('browser-rejection-marker')); }, 0); \
         'scheduled'",
    ]);
    assert_eq!(
        code(&scheduled),
        0,
        "scheduling the page error failed: {}",
        stdout(&scheduled)
    );
    let reported = wait_for(
        Duration::from_secs(10),
        "the page's uncaught error and rejection to reach the console buffer",
        || {
            let read = fx.run(&["console", "read"]);
            let parsed: serde_json::Value = serde_json::from_str(&stdout(&read)).ok()?;
            let entries = parsed["entries"].as_array()?;
            let carries = |source: &str| entries.iter().any(|e| e["source"] == source);
            (carries("exception") && carries("rejection")).then(|| stdout(&read))
        },
    );
    assert!(
        reported.contains("browserExceptionMarker"),
        "the exception must carry the browser's own text: {reported}"
    );
    assert!(
        reported.contains("browser-rejection-marker"),
        "the rejection must carry its reason: {reported}"
    );

    // 4b-shape. A buffer whose entries this build cannot read must not leave
    //           through browser mode's own projection as the empty list either —
    //           that is the shape a quiet page gives, and the projection drops
    //           unreadable entries one at a time on its way to the CLI. Headless
    //           mirror in e2e_headless.
    let _ = fx.run(&["console", "clear"]);
    let _ = fx.run(&["eval", "window.__webpilot_console_shape = 0; 'aged'"]);
    let stale = fx.run(&["console", "read"]);
    assert_eq!(
        code(&stale),
        7,
        "a document whose recorder writes another shape must be a typed error in \
         browser mode too, not an empty success: {}",
        stdout(&stale)
    );
    assert!(
        stdout(&stale).contains("not written by this build's recorder"),
        "the error must name the cause: {}",
        stdout(&stale)
    );
    let _ = fx.run(&["action", "reload"]);
    let _ = fx.run(&["console", "clear"]);

    // 4b-clip. A runaway log is clipped (headless parity): a 10000-char arg comes
    //          back capped with a marker, never stored/shipped whole.
    let _ = fx.run(&["console", "clear"]);
    let _ = fx.run(&["eval", "console.log('Z'.repeat(10000)); 'x'"]);
    let clip_read = fx.run(&["console", "read"]);
    let cr: serde_json::Value =
        serde_json::from_str(&stdout(&clip_read)).expect("browser clip read json");
    let clipped = cr["entries"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|e| e["message"].as_str().is_some_and(|m| m.starts_with('Z')))
        })
        .and_then(|e| e["message"].as_str())
        .expect("clipped entry");
    assert!(
        clipped.chars().count() < 5000 && clipped.contains("chars]"),
        "a 10000-char log must be clipped with a marker in browser mode too: len={}",
        clipped.chars().count()
    );

    // 4b-safe. A throwing Array.prototype.push must not break the page's own
    //          console.log (headless parity): the hook wraps recording in
    //          try/catch and calls the original unconditionally.
    let safe = fx.run(&[
        "eval",
        "const op = Array.prototype.push; Array.prototype.push = function(){ throw new Error('x'); }; \
         let ok = false; try { console.log('safe-probe'); ok = true; } catch (e) {} \
         Array.prototype.push = op; ok",
    ]);
    let sj: serde_json::Value =
        serde_json::from_str(&stdout(&safe)).expect("browser safe eval json");
    assert_eq!(
        sj["result"].as_str(),
        Some("true"),
        "a throwing push must not break the page's console.log in browser mode: {}",
        stdout(&safe)
    );
    let _ = fx.run(&["console", "clear"]);

    // 4b-net. A tampered/malformed entry in the page-reachable MAIN-world network
    //         buffer must NOT break `network read`: the optional `status`/`error`
    //         are type-checked and a bad entry is DROPPED (matching headless's
    //         per-entry `.ok()`), never surfaced as a misleading ConnectionLost.
    //         Inject a string-`status` entry beside a valid one; the read succeeds
    //         and carries only the good one.
    let nstart = fx.run(&["network", "start"]);
    assert_eq!(
        code(&nstart),
        0,
        "network start failed: {}",
        stdout(&nstart)
    );
    let _ = fx.run(&[
        "eval",
        "window.__webpilot_network.push(\
           {type:'fetch',url:'http://x/badstatus',method:'GET',status:'200',duration_ms:1,timestamp:Date.now()},\
           {type:'fetch',url:'http://x/goodstatus',method:'GET',status:200,duration_ms:1,timestamp:Date.now()}); 'ok'",
    ]);
    let nread = fx.run(&["network", "read"]);
    assert_eq!(
        code(&nread),
        0,
        "a malformed network buffer entry must be dropped, not surface as ConnectionLost: {}",
        stdout(&nread)
    );
    assert!(
        stdout(&nread).contains("/goodstatus") && !stdout(&nread).contains("/badstatus"),
        "network read must keep the valid entry and drop the string-status one: {}",
        stdout(&nread)
    );

    // …and a recorder from another build is named rather than emptied, the same
    // way the console read names it — one mechanism, both buffers, both modes.
    let _ = fx.run(&["eval", "window.__webpilot_network_shape = 0; 'aged'"]);
    let stale_net = fx.run(&["network", "read"]);
    assert_eq!(
        code(&stale_net),
        7,
        "a network buffer from another build's recorder must be a typed error in \
         browser mode too: {}",
        stdout(&stale_net)
    );
    assert!(
        stdout(&stale_net).contains("not written by this build's recorder"),
        "the error must name the cause: {}",
        stdout(&stale_net)
    );
    let _ = fx.run(&["action", "reload"]);
    let _ = fx.run(&["network", "clear"]);

    // 4c. The eval gate covers monitor RE-injection in browser mode too: a deny
    //     landing after `console start` must stop the service worker re-arming the
    //     MAIN-world hooks on the next document (the host attaches the verdict;
    //     `rearmMonitors` honours it), matching headless `ensure_monitor_hooks`.
    //     Confirm a log IS captured while allowed first, so the deny case can't
    //     pass on a timing miss. `navigate` awaits `rearmMonitors`, so once it
    //     returns the armed hook is in place; drive the log via `eval` (not a
    //     page startup timer) so the check can't race the re-arm — browser mode
    //     injects at settle, so a log a page fires during its own startup is not
    //     captured here (extension.md), and timing it against a fixed sleep is
    //     flaky. Headless mirror in e2e_headless.
    let _ = fx.run(&["console", "clear"]);
    assert_eq!(code(&fx.run(&["action", "navigate", &base])), 0);
    let _ = fx.run(&["eval", "console.log('postnav-monitor-marker')"]);
    assert!(
        stdout(&fx.run(&["console", "read"])).contains("postnav-monitor-marker"),
        "an armed monitor must capture a log on the document navigated to"
    );
    let _ = fx.run(&["console", "clear"]);
    // Arm the network monitor too, so the suppressed-read signal below is
    // pinned for BOTH monitors (headless parity).
    assert_eq!(
        code(&fx.run(&["network", "start"])),
        0,
        "network start (deny setup) failed"
    );
    let bdeny = fx.run(&["policy", "set", "--operation", "eval", "--verdict", "deny"]);
    assert_eq!(code(&bdeny), 0, "policy set eval deny: {}", stdout(&bdeny));
    let _ = fx.run(&["action", "navigate", &base]);
    assert_eq!(
        code(&fx.run(&["action", "navigate", &format!("{base}/log")])),
        0,
        "navigate is allowed (only eval was denied)"
    );
    std::thread::sleep(std::time::Duration::from_millis(700));
    // The suppression is EXPLICIT (headless parity): the armed flag survived
    // but this document carries no hook, so the read is a typed
    // InvalidArgument naming it — never an empty success.
    let suppressed_read = fx.run(&["console", "read"]);
    assert_eq!(
        code(&suppressed_read),
        7,
        "console read on an eval-deny-suppressed monitor must be InvalidArgument (7) in browser mode too: {}",
        stdout(&suppressed_read)
    );
    assert!(
        stdout(&suppressed_read).contains("not installed"),
        "the suppressed-monitor error must name the cause: {}",
        stdout(&suppressed_read)
    );
    // The network monitor's read path carries the same explicit signal.
    let suppressed_net = fx.run(&["network", "read"]);
    assert_eq!(
        code(&suppressed_net),
        7,
        "network read on an eval-deny-suppressed monitor must be InvalidArgument (7) in browser mode too: {}",
        stdout(&suppressed_net)
    );
    assert!(
        stdout(&suppressed_net).contains("not installed"),
        "the suppressed network-monitor error must name the cause: {}",
        stdout(&suppressed_net)
    );
    let _ = fx.run(&["network", "clear"]);
    let _ = fx.run(&["policy", "clear"]);
    let _ = fx.run(&["action", "navigate", &base]);

    let cset = fx.run(&["cookie", "set", &base, "wp_e2e", "v1"]);
    assert_eq!(code(&cset), 0, "cookie set failed: {}", stdout(&cset));
    let clist = fx.run(&["cookie", "list", &base]);
    assert!(
        stdout(&clist).contains("wp_e2e"),
        "cookie list must show the set cookie: {}",
        stdout(&clist)
    );

    // 4d. Browser-mode parity for the cookie attributes: `cookie set` carries
    //     SameSite and an expiry through chrome.cookies.set, and cookie list
    //     reports them back — the same round-trip the headless path covers. A
    //     `--expires` makes a persistent cookie (carries an expiration).
    let cset_attr = fx.run(&[
        "cookie",
        "set",
        &base,
        "wp_attr",
        "v2",
        "--same-site",
        "lax",
        "--expires",
        "1900000000",
    ]);
    assert_eq!(
        code(&cset_attr),
        0,
        "cookie set with attributes failed: {}",
        stdout(&cset_attr)
    );
    let clist_attr = fx.run(&["cookie", "list", &base]);
    let caj: serde_json::Value =
        serde_json::from_str(&stdout(&clist_attr)).expect("cookie list json");
    let attr = caj
        .as_array()
        .expect("cookie list is a JSON array")
        .iter()
        .find(|c| c["name"] == "wp_attr")
        .expect("the attribute cookie is present");
    assert_eq!(
        attr["same_site"].as_str(),
        Some("lax"),
        "browser cookie set --same-site must round-trip: {}",
        stdout(&clist_attr)
    );
    assert!(
        attr["expiration"].is_number(),
        "browser cookie set --expires must be persistent (carry an expiration): {}",
        stdout(&clist_attr)
    );

    // 4d-none. Browser-mode parity: a SameSite=None cookie without Secure is
    //     refused by Chrome — `chrome.cookies.set` resolves null — so the set
    //     must be InvalidArgument (exit 7), not a false success, and the refused
    //     cookie must be absent from the list, matching headless.
    let none_no_secure = fx.run(&["cookie", "set", &base, "nsec", "v", "--same-site", "none"]);
    assert_eq!(
        code(&none_no_secure),
        7,
        "browser cookie set --same-site none without --secure must fail InvalidArgument (7): {}",
        stdout(&none_no_secure)
    );
    assert!(
        !stdout(&fx.run(&["cookie", "list", &base])).contains("nsec"),
        "a cookie Chrome refused must not appear in the browser cookie list: {}",
        stdout(&fx.run(&["cookie", "list", &base]))
    );
    // Browser-mode parity: `cookie get` of an absent cookie is a typed not-found
    // (exit 4), not a 0-item success — the shared handler enforces it in both
    // modes, so the IPC path must surface it too.
    assert_eq!(
        code(&fx.run(&["cookie", "get", &base, "no_such_cookie"])),
        4,
        "browser cookie get of an absent cookie must be a typed not-found (exit 4): {}",
        stdout(&fx.run(&["cookie", "get", &base, "no_such_cookie"]))
    );

    // 4e. Browser-mode parity for the session-import guard: a non-object JSON is
    //     a typed InvalidArgument (exit 7), not a false success reporting an
    //     import that applied nothing.
    let bad_session = fx.home.join("bad-session.json");
    std::fs::write(&bad_session, b"[]").expect("write bad session fixture");
    let bs = fx.run(&["session", "import", bad_session.to_str().unwrap()]);
    assert_eq!(
        code(&bs),
        7,
        "a non-object session file must be InvalidArgument in browser mode too: {}",
        stdout(&bs)
    );

    // 4e-storage. A present-but-non-object storage field (`local_storage: 1`) is
    //     forwarded to the bridge validator and rejected (InvalidArgument), the
    //     way headless forwards any present field — not silently skipped as a
    //     no-op success. The pin is an http page here, so the bridge runs.
    let bad_storage = fx.home.join("bad-storage.json");
    std::fs::write(
        &bad_storage,
        br#"{"version":1,"cookies":[],"local_storage":1}"#,
    )
    .expect("write bad storage fixture");
    let bst = fx.run(&["session", "import", bad_storage.to_str().unwrap()]);
    assert_eq!(
        code(&bst),
        7,
        "a non-object storage field must be InvalidArgument in browser mode too, not silent success: {}",
        stdout(&bst)
    );

    // 4e-proto. A localStorage key literally named `__proto__` round-trips
    //     intact (headless parity): export used to drop it (plain-object
    //     prototype setter), and the browser import carries it via JSON.parse +
    //     structured clone — confirm the clone preserves the own `__proto__`
    //     property all the way into the page's localStorage. Runs on the
    //     current http page (same origin → import allowed).
    let _ = fx.run(&[
        "eval",
        "localStorage.clear(); localStorage.setItem('__proto__','protoval'); 'set'",
    ]);
    let proto_session = fx.home.join("proto-session.json");
    let pe = fx.run(&[
        "session",
        "export",
        "--output",
        proto_session.to_str().unwrap(),
    ]);
    assert_eq!(
        code(&pe),
        0,
        "browser proto-key export failed: {}",
        stdout(&pe)
    );
    assert!(
        std::fs::read_to_string(&proto_session)
            .unwrap()
            .contains("__proto__"),
        "browser export must carry a __proto__ localStorage key, not drop it"
    );
    let _ = fx.run(&["eval", "localStorage.clear(); 'c'"]);
    let pi = fx.run(&["session", "import", proto_session.to_str().unwrap()]);
    assert_eq!(
        code(&pi),
        0,
        "browser proto-key import failed: {}",
        stdout(&pi)
    );
    let pr = fx.run(&["eval", "localStorage.getItem('__proto__')==='protoval'"]);
    let prj: serde_json::Value = serde_json::from_str(&stdout(&pr)).expect("proto eval json");
    assert_eq!(
        prj["result"].as_str(),
        Some("true"),
        "a __proto__ localStorage key must survive the browser session round-trip: {}",
        stdout(&pr)
    );
    let _ = fx.run(&["eval", "localStorage.clear(); 'c'"]);

    // 4e-chips. A PARTITIONED cookie round-trips with its partition key
    //     (headless parity): the key is part of the cookie's IDENTITY, so an
    //     export that dropped it — or a bare `getAll({})` that never even SAW
    //     the partitioned cookie — would re-import an unpartitioned twin under
    //     a clean success. 127.0.0.1 is a trustworthy origin, so
    //     Secure+Partitioned is settable over plain http.
    let _ = fx.run(&[
        "eval",
        "document.cookie = 'wp_part=pv; Secure; Path=/; Partitioned; SameSite=None'; 'set'",
    ]);
    let part_session = fx.home.join("partitioned-session.json");
    let pexp = fx.run(&[
        "session",
        "export",
        "--output",
        part_session.to_str().unwrap(),
    ]);
    assert_eq!(
        code(&pexp),
        0,
        "browser session export (partitioned) failed: {}",
        stdout(&pexp)
    );
    let pfile = std::fs::read_to_string(&part_session).expect("read exported session");
    assert!(
        pfile.contains("wp_part") && pfile.contains("partition_key"),
        "the browser export must carry the partitioned cookie WITH its partition_key: {pfile}"
    );
    let pim = fx.run(&["session", "import", part_session.to_str().unwrap()]);
    assert_eq!(
        code(&pim),
        0,
        "re-importing a partitioned cookie must restore it into its partition, not refuse: {}",
        stdout(&pim)
    );
    // ...and the partitioned cookie is first-class in the COOKIE family too
    // (headless parity): a bare getAll({url}) never even SAW it — `cookie
    // list` reported it absent and `cookie delete` a false CookieNotFound —
    // and a partition-less remove() would leave it alive behind "Deleted 1".
    // The survival check below catches both lies.
    let plist = fx.run(&["cookie", "list", &base]);
    assert!(
        stdout(&plist).contains("wp_part") && stdout(&plist).contains("partition_key"),
        "browser cookie list must show the partitioned cookie WITH its partition: {}",
        stdout(&plist)
    );
    let pdel = fx.run(&["cookie", "delete", &base, "wp_part"]);
    assert_eq!(
        code(&pdel),
        0,
        "browser partitioned cookie delete failed: {}",
        stdout(&pdel)
    );
    assert!(
        stdout(&pdel).contains("Deleted 1"),
        "browser partitioned delete must report its true count: {}",
        stdout(&pdel)
    );
    assert!(
        !stdout(&fx.run(&["cookie", "list", &base])).contains("wp_part"),
        "the partitioned cookie must actually be GONE after delete — survival here \
         means the partition key was dropped on the remove path: {}",
        stdout(&fx.run(&["cookie", "list", &base]))
    );

    // 4f. A malformed cookie URL with a valid scheme prefix but no host
    //     (`http://`) is a typed InvalidArgument (exit 7) — matching headless,
    //     which rejects it at the CDP sink — not the generic chrome.cookies.set
    //     exception (Other, exit 1) a prefix-only scheme check used to let pass.
    let bad_cookie_url = fx.run(&["cookie", "set", "http://", "k", "v"]);
    assert_eq!(
        code(&bad_cookie_url),
        7,
        "a malformed cookie URL must be InvalidArgument in browser mode too, not Other: {}",
        stdout(&bad_cookie_url)
    );
    // The same guard covers the whole cookie family — list and delete used to
    // let the raw chrome.cookies throw read as Other (exit 1), diverging from
    // both `cookie set` and headless CDP's InvalidArgument.
    assert_eq!(
        code(&fx.run(&["cookie", "list", "http://"])),
        7,
        "a malformed cookie LIST URL must be InvalidArgument: {}",
        stdout(&fx.run(&["cookie", "list", "http://"]))
    );
    assert_eq!(
        code(&fx.run(&["cookie", "delete", "http://", "k"])),
        7,
        "a malformed cookie DELETE URL must be InvalidArgument: {}",
        stdout(&fx.run(&["cookie", "delete", "http://", "k"]))
    );

    // 5. Tab binding: commands act on the pinned tab, and the pin says how it was
    //    chosen. `tab close` on the pinned tab releases it: an effect then needs
    //    a tab first (NoPinnedTab), a read borrows the tab the user is viewing,
    //    and loading a URL leaves that borrowed tab alone and opens one of its
    //    own. A pinned tab that closes any other way is a typed TabNotFound —
    //    never a silent retarget to whatever tab is focused. `tab new` re-pins.
    let pin_state = || {
        let status = fx.run(&["status"]);
        assert_eq!(code(&status), 0, "status failed: {}", stdout(&status));
        let json: serde_json::Value = serde_json::from_str(&stdout(&status)).expect("status json");
        json["pin"].as_str().unwrap_or_default().to_string()
    };
    let tabs_now = || {
        let tabs = fx.run(&["tab"]);
        assert_eq!(code(&tabs), 0, "tab list failed: {}", stdout(&tabs));
        let json: serde_json::Value = serde_json::from_str(&stdout(&tabs)).expect("tabs json");
        json.as_array().expect("tabs array").clone()
    };
    let tab_id = |t: &serde_json::Value| {
        t["id"]
            .as_str()
            .map(str::to_string)
            .or_else(|| t["id"].as_u64().map(|n| n.to_string()))
            .expect("tab id")
    };
    let pinned_tab = || tabs_now().into_iter().find(|t| t["pinned"] == true);

    // The tab left in view loads while an `eval` deny suppresses the monitor
    // re-arm, so a console read after borrowing it passes only if the armed
    // monitor follows the pin.
    let deny = fx.run(&["policy", "set", "--operation", "eval", "--verdict", "deny"]);
    assert_eq!(code(&deny), 0, "policy set eval deny: {}", stdout(&deny));
    let unhooked = fx.run(&["tab", "new", &format!("{base}/second")]);
    assert_eq!(code(&unhooked), 0, "tab new failed: {}", stdout(&unhooked));
    let user_tab = tab_id(&pinned_tab().expect("the opened tab is pinned"));
    let shown = fx.run(&["tab", "switch", &user_tab]);
    assert_eq!(code(&shown), 0, "tab switch failed: {}", stdout(&shown));
    let opened = fx.run(&["tab", "new", &format!("{base}/frame")]);
    assert_eq!(code(&opened), 0, "tab new failed: {}", stdout(&opened));
    assert_eq!(
        code(&fx.run(&["policy", "clear"])),
        0,
        "policy clear failed"
    );
    assert_eq!(pin_state(), "own", "a tab the agent opened is its own");
    let own = tab_id(&pinned_tab().expect("the opened tab is pinned"));
    let closed = fx.run(&["tab", "close", &own]);
    assert_eq!(code(&closed), 0, "tab close failed: {}", stdout(&closed));
    assert_eq!(
        pin_state(),
        "unpinned",
        "closing the pinned tab releases it"
    );
    let in_view = tabs_now()
        .into_iter()
        .find(|t| t["viewed"] == true)
        .expect("a tab is in view");
    assert_eq!(
        tab_id(&in_view),
        user_tab,
        "only `tab switch` changes the tab the user is viewing: {in_view}"
    );

    let unpinned_effect = fx.run(&["action", "key-press", "Escape"]);
    assert_eq!(
        code(&unpinned_effect),
        4,
        "an effect with nothing pinned must be refused, not run on the viewed tab: {}",
        stdout(&unpinned_effect)
    );
    assert!(
        stdout(&unpinned_effect).contains("NoPinnedTab"),
        "{}",
        stdout(&unpinned_effect)
    );

    let borrowed_read = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(
        code(&borrowed_read),
        0,
        "a read with nothing pinned borrows the viewed tab: {}",
        stdout(&borrowed_read)
    );
    assert_eq!(pin_state(), "borrowed");
    let followed = fx.run(&["console", "read"]);
    assert_eq!(
        code(&followed),
        0,
        "the armed console monitor must follow the pin onto the borrowed tab: {}",
        stdout(&followed)
    );
    let borrowed = pinned_tab().expect("the borrowed tab is pinned");
    let borrowed_id = tab_id(&borrowed);
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind a free port")
        .local_addr()
        .expect("local addr")
        .port();
    let tab_count = tabs_now().len();
    let refused = fx.run(&[
        "action",
        "navigate",
        &format!("http://127.0.0.1:{dead_port}/"),
    ]);
    assert_eq!(
        code(&refused),
        8,
        "a refused load from a borrowed pin must be NavigationFailed: {}",
        stdout(&refused)
    );
    assert_eq!(
        tabs_now().len(),
        tab_count,
        "the tab the failed navigation opened must be closed"
    );
    assert_eq!(
        pin_state(),
        "borrowed",
        "a failed navigation restores the borrowed pin"
    );
    let nav = fx.run(&["action", "navigate", &format!("{base}/frame")]);
    assert_eq!(code(&nav), 0, "navigate failed: {}", stdout(&nav));
    let nav_json: serde_json::Value = serde_json::from_str(&stdout(&nav)).expect("navigate json");
    assert!(
        nav_json["new_tab"]["id"].is_string(),
        "a navigation off a borrowed tab must report the tab it opened: {}",
        stdout(&nav)
    );
    let kept = tabs_now()
        .into_iter()
        .find(|t| tab_id(t) == borrowed_id)
        .expect("the borrowed tab must stay open");
    assert_eq!(
        kept["url"], borrowed["url"],
        "a navigation must not replace the borrowed tab's page"
    );
    assert_eq!(kept["pinned"], false, "the pin moves to the opened tab");
    assert_eq!(pin_state(), "own");

    // The page closes its own tab (a one-entry history allows it): the pin was
    // not released, so commands report the vanished tab until one is chosen.
    assert_eq!(
        code(&fx.run(&[
            "eval",
            "setTimeout(function(){window.close()},200); 'scheduled'"
        ])),
        0,
        "scheduling the self-close failed"
    );
    let vanished = (0..100).any(|_| pin_state() == "closed");
    assert!(vanished, "the pinned tab never closed itself");
    let orphaned = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(
        code(&orphaned),
        4,
        "a command against a vanished pin must be typed TabNotFound, not retargeted: {}",
        stdout(&orphaned)
    );
    assert!(
        stdout(&orphaned).contains("TabNotFound"),
        "{}",
        stdout(&orphaned)
    );
    let repin = fx.run(&["tab", "new", &base]);
    assert_eq!(code(&repin), 0, "re-pin failed: {}", stdout(&repin));
    let recap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(
        code(&recap),
        0,
        "capture after re-pin failed: {}",
        stdout(&recap)
    );

    // 6. Navigation settles via the predicate, not sleeps: a capture issued
    //    immediately after navigate must see the new document. And history
    //    nav is honest — `back` with no earlier entry is a typed
    //    NavigationFailed (exit 8), never a success that did nothing.
    let nav = fx.run(&["action", "navigate", &format!("{base}/frame")]);
    assert_eq!(code(&nav), 0, "navigate failed: {}", stdout(&nav));
    let cap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(
        code(&cap),
        0,
        "capture after navigate failed: {}",
        stdout(&cap)
    );
    assert!(
        stdout(&cap).contains("inner link"),
        "the navigated-to document must be captured immediately: {}",
        stdout(&cap)
    );
    let back = fx.run(&["action", "back"]);
    assert_eq!(code(&back), 0, "real back failed: {}", stdout(&back));
    let fresh = fx.run(&["tab", "new", &base]);
    assert_eq!(code(&fresh), 0);
    let no_history = fx.run(&["action", "back"]);
    assert_eq!(
        code(&no_history),
        8,
        "back with no history must be a typed NavigationFailed: {}",
        stdout(&no_history)
    );

    // 7. Frame-scoped eval: after switching into the iframe, eval runs THERE
    //    (headless parity) — not silently in the main frame.
    let cap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&cap), 0);
    let sw = fx.run(&["frame", "url", "/frame"]);
    assert_eq!(code(&sw), 0, "frame switch failed: {}", stdout(&sw));
    let href = fx.run(&["eval", "location.href"]);
    assert_eq!(code(&href), 0, "frame eval failed: {}", stdout(&href));
    assert!(
        stdout(&href).contains("/frame"),
        "eval must run in the switched frame: {}",
        stdout(&href)
    );
    // The subframe count is scoped to the ACTIVE frame (headless parity): switched
    // into /frame, it must report the one http iframe nested inside it (/nested),
    // not 0. Poll for the nested frame to register in webNavigation.
    let mut sf_cap = fx.run(&["capture", "--include", "dom"]);
    let mut sf_snap: serde_json::Value =
        serde_json::from_str(&stdout(&sf_cap)).expect("frame capture json");
    for _ in 0..15 {
        if sf_snap["subframes"] == 1 {
            break;
        }
        sf_cap = fx.run(&["capture", "--include", "dom"]);
        sf_snap = serde_json::from_str(&stdout(&sf_cap)).expect("frame capture json");
    }
    assert_eq!(
        sf_snap["subframes"],
        1,
        "a switched frame's capture must count its OWN nested http iframes: {}",
        stdout(&sf_cap)
    );
    // The accessibility tree must follow the active frame (headless parity): while
    // switched into the iframe it must describe the iframe's own controls, scoping
    // getFullAXTree to the active frame's CDP id rather than returning the root.
    let ax_cap = fx.run(&["capture", "--include", "accessibility"]);
    assert_eq!(
        code(&ax_cap),
        0,
        "accessibility capture inside an iframe failed: {}",
        stdout(&ax_cap)
    );
    let ax_json: serde_json::Value =
        serde_json::from_str(&stdout(&ax_cap)).expect("ax capture json");
    let ax_path = ax_json["accessibility_path"]
        .as_str()
        .expect("accessibility_path");
    let ax_tree = std::fs::read_to_string(ax_path).expect("read ax tree");
    assert!(
        ax_tree.contains("inner link"),
        "AX tree while switched into the iframe must be scoped to it (carry its own 'inner link'), not the root document"
    );
    // `--include pdf` while scoped to a frame must fail loud (headless parity):
    // `Page.printToPDF` is top-level only, so it would silently render the TOP
    // page, not the iframe the agent switched into. Reject as InvalidArgument so
    // the agent switches back to main rather than receiving the wrong page.
    let pdf_in_frame = fx.run(&["capture", "--include", "pdf"]);
    assert_eq!(
        code(&pdf_in_frame),
        7,
        "capture --include pdf while an iframe is active must be InvalidArgument (7) in browser mode too: {}",
        stdout(&pdf_in_frame)
    );
    // `--include screenshot` DEGRADES while an iframe is active (headless
    // parity): the shot is top-level only, but it is often an add-on to a
    // frame-scoped DOM request — so the capture succeeds, the refusal rides in
    // `screenshot_error`, no image is produced, and the frame DOM still returns.
    let shot_in_frame = fx.run(&["capture", "--include", "dom", "screenshot"]);
    assert_eq!(
        code(&shot_in_frame),
        0,
        "dom+screenshot while an iframe is active must still return the DOM (browser): {}",
        stdout(&shot_in_frame)
    );
    let shot_json: serde_json::Value =
        serde_json::from_str(&stdout(&shot_in_frame)).expect("capture json");
    assert!(
        shot_json["screenshot_error"]
            .as_str()
            .is_some_and(|e| e.contains("main-frame only")),
        "the refused screenshot must surface in screenshot_error (browser): {}",
        stdout(&shot_in_frame)
    );
    assert!(
        shot_json["screenshot_path"].is_null(),
        "no top-page image may be produced while an iframe is active (browser): {}",
        stdout(&shot_in_frame)
    );
    assert!(
        shot_json["elements"].is_array(),
        "the frame-scoped DOM must still return alongside the refused screenshot (browser): {}",
        stdout(&shot_in_frame)
    );
    // ...but a screenshot-ONLY request refuses loud (headless parity).
    let shot_only = fx.run(&["capture", "--include", "screenshot"]);
    assert_eq!(
        code(&shot_only),
        7,
        "a screenshot-ONLY capture while an iframe is active must be InvalidArgument (7) (browser): {}",
        stdout(&shot_only)
    );
    // An ACTION's own --capture while switched into the iframe must scope the
    // subframe count to the active frame too — not just a standalone `capture`.
    // A click that stays in the frame (a same-document `#` fragment link) must
    // still report the nested /nested iframe (subframes: 1); a main-frame-only
    // gate would drop it to 0 and hide the nested iframe from the agent. Headless
    // `capture_action_snapshot` counts unconditionally; this holds browser to it.
    let link_cap = fx.run(&["capture", "--include", "dom"]);
    let link_snap: serde_json::Value =
        serde_json::from_str(&stdout(&link_cap)).expect("link capture json");
    let link_index = link_snap["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "link")
        .and_then(|e| e["index"].as_u64())
        .expect("inner fragment link indexed")
        .to_string();
    let act_cap = fx.run(&["action", "click", &link_index, "--capture"]);
    assert_eq!(
        code(&act_cap),
        0,
        "in-frame fragment click --capture failed: {}",
        stdout(&act_cap)
    );
    let act_snap: serde_json::Value =
        serde_json::from_str(&stdout(&act_cap)).expect("action capture json");
    assert_eq!(
        act_snap["subframes"],
        1,
        "an action's --capture while switched into the iframe must scope subframes to it (count /nested), not 0: {}",
        stdout(&act_cap)
    );
    // A click on a link that navigates ONLY the switched iframe (not the top URL)
    // must settle the ACTIVE frame's own navigation: the auto-capture lands on the
    // iframe's new document, never the pre-click page. The top URL never moves, so
    // the main-frame settle can't see it — `frame_navigates` + waitActiveFrameSettled
    // do. (Headless parity: the same fixture + assertion in e2e_headless.)
    let frame_cap = fx.run(&["capture", "--include", "dom"]);
    let frame_snap: serde_json::Value =
        serde_json::from_str(&stdout(&frame_cap)).expect("frame capture json");
    let framenav_index = frame_snap["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "framenav")
        .and_then(|e| e["index"].as_u64())
        .expect("framenav index")
        .to_string();
    let framenav_click = fx.run(&["action", "click", &framenav_index, "--capture"]);
    assert_eq!(
        code(&framenav_click),
        0,
        "iframe-internal nav click failed: {}",
        stdout(&framenav_click)
    );
    assert!(
        stdout(&framenav_click).contains("framed2btn"),
        "auto-capture after an iframe-internal navigation must show the new frame \
         document (framed2btn), not the pre-click page: {}",
        stdout(&framenav_click)
    );

    // A bridge op routed to an iframe that has since been removed from its parent
    // must read as FrameNotFound (exit 4 → recapture), not the BridgeUnavailable
    // (exit 3 → infra) a failed injection would yield — matching `capture` and
    // headless `bridge_context_id`. Still switched into the iframe, schedule its
    // same-origin parent to drop it, then probe with `dom get` and `wait`.
    let _ = fx.run(&[
        "eval",
        "setTimeout(function(){window.parent.document.querySelectorAll('iframe').forEach(function(f){f.remove()})},50)",
    ]);
    std::thread::sleep(Duration::from_millis(300));
    let gone_get = fx.run(&["dom", "get-text", "body"]);
    assert_eq!(
        code(&gone_get),
        4,
        "dom get on a vanished active frame must be FrameNotFound (exit 4), not BridgeUnavailable: {}",
        stdout(&gone_get)
    );
    assert!(
        stdout(&gone_get).contains("FrameNotFound"),
        "vanished-frame dom get must carry FrameNotFound: {}",
        stdout(&gone_get)
    );
    let gone_wait = fx.run(&["wait", "--timeout", "1", "selector", "body"]);
    assert_eq!(
        code(&gone_wait),
        4,
        "wait on a vanished active frame must be FrameNotFound (exit 4): {}",
        stdout(&gone_wait)
    );
    // A bridge ACTION on the vanished frame must ALSO be FrameNotFound (exit 4),
    // not BridgeUnavailable — the action dispatch prechecks the frame like
    // wait/dom/capture do (key_press is exempt: it targets browser focus).
    let gone_act = fx.run(&["action", "click", "1"]);
    assert_eq!(
        code(&gone_act),
        4,
        "action on a vanished active frame must be FrameNotFound (exit 4), not BridgeUnavailable: {}",
        stdout(&gone_act)
    );
    assert!(
        stdout(&gone_act).contains("FrameNotFound"),
        "vanished-frame action must carry FrameNotFound: {}",
        stdout(&gone_act)
    );
    // `session export` reads storage through the active frame's bridge — a
    // vanished frame must be FrameNotFound (exit 4), not BridgeUnavailable.
    let gone_export = fx.run(&["session", "export"]);
    assert_eq!(
        code(&gone_export),
        4,
        "session export on a vanished active frame must be FrameNotFound (exit 4): {}",
        stdout(&gone_export)
    );
    // Reset the frame scope for the steps below — the active iframe is gone.
    let _ = fx.run(&["frame", "main"]);

    // A `--url` capture navigates to a fresh document, which drops the frame
    // scope — so `--annotate` here must succeed on the new main frame, not
    // false-fail against the stale switched-frame id. It also leaves us back on
    // the main frame, which the rest of this step then re-confirms.
    //
    // `--annotate` is given WITHOUT `--include screenshot` on purpose: it must
    // force the DOM+screenshot pass itself, exactly as headless does. This is the
    // regression guard for the parity gap where browser mode drew the overlay but
    // returned no image because the screenshot branch keyed only on `include`.
    let reannotate = fx.run(&["capture", "--annotate", "--url", &base]);
    assert_eq!(
        code(&reannotate),
        0,
        "capture --annotate --url after a frame switch must reset to main and succeed: {}",
        stdout(&reannotate)
    );
    assert!(
        stdout(&reannotate).contains("screenshot_path"),
        "capture --annotate alone must still produce a screenshot (headless parity): {}",
        stdout(&reannotate)
    );
    let main = fx.run(&["frame", "main"]);
    assert_eq!(code(&main), 0);
    let href_main = fx.run(&["eval", "location.href"]);
    assert_eq!(
        code(&href_main),
        0,
        "main-frame eval failed: {}",
        stdout(&href_main)
    );
    let hmj: serde_json::Value = serde_json::from_str(&stdout(&href_main)).expect("eval json");
    assert!(
        !hmj["result"]
            .as_str()
            .unwrap_or_default()
            .contains("/frame"),
        "after frame main, eval must run in the main frame again: {}",
        stdout(&href_main)
    );

    // 6b. A tab that CLOSES while an IFRAME-scoped wait is polling must be the
    //     root-cause TabNotFound, not the FrameNotFound the dead-tab frame
    //     probe (getAllFrames → null) used to collapse into — a gone tab makes
    //     any frame answer moot, and FrameNotFound would send the agent
    //     recapturing frames on a tab that no longer exists. The tab closes
    //     ITSELF (window.close() scheduled before the wait; legal because the
    //     `tab new` tab has a one-entry history): a `tab close` from a second
    //     process would queue behind the in-flight wait in the worker's
    //     serialized command queue and never race it.
    assert_eq!(
        code(&fx.run(&["tab", "new", &base])),
        0,
        "tab new (iframe wait-vanish setup) failed"
    );
    let _ = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(
        code(&fx.run(&[
            "eval",
            "setTimeout(function(){window.close()},2500); 'scheduled'",
        ])),
        0,
        "scheduling the self-close failed"
    );
    assert_eq!(
        code(&fx.run(&["frame", "url", "/frame"])),
        0,
        "frame switch (iframe wait-vanish setup) failed"
    );
    let iw = fx.run(&["wait", "--timeout", "15", "selector", "#never_appears"]);
    assert_eq!(
        code(&iw),
        4,
        "a tab closing mid-wait while iframe-scoped must be TabNotFound (4), \
         not FrameNotFound: {}",
        stdout(&iw)
    );
    assert!(
        stdout(&iw).contains("Tab not found"),
        "the iframe-scoped wait error must name the gone TAB (root cause): {}",
        stdout(&iw)
    );
    assert_eq!(
        code(&fx.run(&["tab", "new", &base])),
        0,
        "re-pin after the iframe wait-vanish test failed"
    );
    let _ = fx.run(&["frame", "main"]);

    // 6b'. Each tab keeps its own frame scope: a tab switched away from and back
    //      to acts in the frame chosen there, and a switch to the pinned tab
    //      changes nothing.
    assert_eq!(code(&fx.run(&["frame", "url", "/frame"])), 0);
    let framed = tab_id(&pinned_tab().expect("a pinned tab"));
    assert_eq!(code(&fx.run(&["tab", "new", &base])), 0);
    assert_eq!(code(&fx.run(&["tab", "switch", &framed])), 0);
    assert_eq!(code(&fx.run(&["tab", "switch", &framed])), 0);
    assert!(
        stdout(&fx.run(&["eval", "location.pathname"])).contains("/frame"),
        "the tab returned to acts in its own frame"
    );
    let _ = fx.run(&["frame", "main"]);

    // 6b''. A cross-site iframe renders in a process of its own, yet it is
    //       entered like any frame, and a click, typed text and eval reach it.
    assert_eq!(
        code(&fx.run(&["action", "navigate", &format!("{base}/crossparent")])),
        0
    );
    let entered = fx.run(&["frame", "url", "/crosschild"]);
    assert_eq!(code(&entered), 0, "{}", stdout(&entered));
    let inner: serde_json::Value =
        serde_json::from_str(&stdout(&fx.run(&["capture", "--include", "dom"]))).unwrap();
    let index_of = |id: &str| {
        inner["elements"]
            .as_array()
            .and_then(|elements| elements.iter().find(|e| e["id"] == id))
            .and_then(|e| e["index"].as_u64())
            .unwrap_or_else(|| panic!("#{id} not captured: {inner}"))
            .to_string()
    };
    let (pay, card) = (index_of("pay"), index_of("card"));
    let paid = fx.run(&["action", "click", &pay]);
    assert_eq!(code(&paid), 0, "{}", stdout(&paid));
    assert_eq!(code(&fx.run(&["action", "type", &card, "4242"])), 0);
    let state = stdout(&fx.run(&[
        "eval",
        "[document.title, document.getElementById('card').value, location.hostname].join(' ')",
    ]));
    assert!(state.contains("paid:true 4242 localhost"), "{state}");

    // 6b'''. A script that never finishes holds the iframe, not the page around it
    //        nor the command queue, and a held frame is not a gone one.
    assert_eq!(code(&fx.run(&["eval", HOLD_FOREVER])), 0);
    assert_eq!(code(&fx.run(&["frame", "main"])), 0);
    let page = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&page), 0, "{}", stdout(&page));
    let page: serde_json::Value = serde_json::from_str(&stdout(&page)).unwrap();
    assert_eq!(page["subframes"], 1, "{page}");
    let top = page["elements"][0]["index"].to_string();
    let clicked = fx.run(&["action", "click", &top, "--accept-dialogs"]);
    assert_eq!(code(&clicked), 0, "{}", stdout(&clicked));
    let held = fx.run(&["frame", "url", "/crosschild"]);
    assert_eq!(code(&held), 5, "{}", stdout(&held));
    assert_eq!(code(&fx.run(&["action", "navigate", &base])), 0);

    // 6c. `tab new` honesty (headless parity): a URL that doesn't parse is a
    //     typed InvalidArgument (7), not a generic chrome.tabs.create throw
    //     (Other, exit 1); an unreachable URL lands on Chrome's error page and
    //     must be NavigationFailed (8), not a success pinned to it.
    let bad_new = fx.run(&["tab", "new", "http://"]);
    assert_eq!(
        code(&bad_new),
        7,
        "browser tab new with an unparseable URL must be InvalidArgument (7): {}",
        stdout(&bad_new)
    );
    let dead_new = fx.run(&["tab", "new", "http://127.0.0.1:1/"]);
    assert_eq!(
        code(&dead_new),
        8,
        "browser tab new to a refused port must be NavigationFailed (8): {}",
        stdout(&dead_new)
    );
    assert_eq!(
        code(&fx.run(&["tab", "new", &base])),
        0,
        "re-pin after the unreachable tab new failed"
    );

    // 7a-frag. A SAME-DOCUMENT top navigation (a `#fragment`) leaves the document
    //          and its frame tree intact, so a frame the agent switched into stays
    //          the active scope — headless returns early for this case without
    //          clearing the active frame, and browser must match (not reset to
    //          main). Switch into /frame, navigate the top to a fragment, and
    //          confirm eval still runs in the iframe. (A capture primes the frame's
    //          webNavigation registration, as the switch above relies on.)
    let _ = fx.run(&["capture", "--include", "dom"]);
    let fsw = fx.run(&["frame", "url", "/frame"]);
    assert_eq!(
        code(&fsw),
        0,
        "frame switch for fragment test failed: {}",
        stdout(&fsw)
    );
    let frag = fx.run(&["action", "navigate", &format!("{base}/#fragtest")]);
    assert_eq!(
        code(&frag),
        0,
        "same-document fragment navigate failed: {}",
        stdout(&frag)
    );
    let href_frag = fx.run(&["eval", "location.href"]);
    assert_eq!(
        code(&href_frag),
        0,
        "post-fragment eval failed: {}",
        stdout(&href_frag)
    );
    assert!(
        stdout(&href_frag).contains("/frame"),
        "a same-document (#fragment) top navigation must preserve the switched frame scope, not reset to main: {}",
        stdout(&href_frag)
    );
    let _ = fx.run(&["frame", "main"]);

    // 7b. A CSP-strict iframe (`script-src 'self'`, no unsafe-eval) keeps the
    //     full frame surface working: switching by NAME (a precompiled
    //     `window.name` read no CSP can refuse), eval inside the frame, and a
    //     `frame find` predicate all ride debugger-routed evaluation, which is
    //     not subject to page CSP — exactly like headless. This is the
    //     regression test for the retired scripting-injection eval path.
    let nav = fx.run(&["action", "navigate", &format!("{base}/csp")]);
    assert_eq!(code(&nav), 0, "csp navigate failed: {}", stdout(&nav));
    let sw = fx.run(&["frame", "switch", "cspframe"]);
    assert_eq!(
        code(&sw),
        0,
        "csp frame switch by name failed: {}",
        stdout(&sw)
    );
    // Parity with headless: the browser switch response must also carry the
    // matched frame's name (resolved from the live document).
    assert!(
        stdout(&sw).contains("cspframe"),
        "frame switch must report the matched frame's name: {}",
        stdout(&sw)
    );
    let title = fx.run(&["eval", "document.title"]);
    assert_eq!(code(&title), 0, "csp frame eval failed: {}", stdout(&title));
    assert!(
        stdout(&title).contains("cspframe"),
        "eval must run inside the CSP-strict frame: {}",
        stdout(&title)
    );
    let main = fx.run(&["frame", "main"]);
    assert_eq!(code(&main), 0);
    let found = fx.run(&["frame", "find", "document.title === 'cspframe'"]);
    assert_eq!(
        code(&found),
        0,
        "predicate find must work inside a CSP-strict frame: {}",
        stdout(&found)
    );
    let title = fx.run(&["eval", "document.title"]);
    assert!(
        stdout(&title).contains("cspframe"),
        "predicate match must scope eval to the found frame: {}",
        stdout(&title)
    );
    let main = fx.run(&["frame", "main"]);
    assert_eq!(code(&main), 0);

    // 7c. A STATEMENT-form predicate and a statement-form eval must work inside
    //     the CSP frame too — cdpEval's compile-then-evaluate, the parity bar the
    //     headless suite asserts against its shared eval_form.
    let found_stmt = fx.run(&[
        "frame",
        "find",
        "const t = document.title; t === 'cspframe'",
    ]);
    assert_eq!(
        code(&found_stmt),
        0,
        "statement-form predicate must find the CSP frame: {}",
        stdout(&found_stmt)
    );
    let stmt_eval = fx.run(&["eval", "const x = document.title; x"]);
    assert!(
        stdout(&stmt_eval).contains("cspframe"),
        "statement-form eval must return a value inside a CSP frame: {}",
        stdout(&stmt_eval)
    );
    let main = fx.run(&["frame", "main"]);
    assert_eq!(code(&main), 0);

    // 8. Both screenshot paths ride CDP, not `captureVisibleTab`: they capture
    //    the tab's own surface through the debugger, so they need neither the
    //    window to be OS-foreground nor an `<all_urls>` grant. The viewport
    //    shot is the common case; the full-page shot adds captureBeyondViewport.
    let shot = fx.run(&["capture", "--include", "screenshot"]);
    assert_eq!(
        code(&shot),
        0,
        "viewport screenshot failed: {}",
        stdout(&shot)
    );
    assert!(
        stdout(&shot).contains("screenshot_path"),
        "viewport screenshot must be persisted to a path: {}",
        stdout(&shot)
    );
    let full = fx.run(&["capture", "--include", "screenshot", "--full-page"]);
    assert_eq!(
        code(&full),
        0,
        "full-page screenshot failed: {}",
        stdout(&full)
    );
    assert!(
        stdout(&full).contains("screenshot_path"),
        "full-page screenshot must be persisted to a path: {}",
        stdout(&full)
    );
    // The saved dimensions ride the output (headless parity) — without them,
    // coordinate math on a downscaled image is silently wrong.
    let full_json: serde_json::Value = serde_json::from_str(&stdout(&full)).expect("full json");
    assert!(
        full_json["screenshot_width"].as_u64().is_some()
            && full_json["screenshot_height"].as_u64().is_some(),
        "a browser screenshot must report its saved dimensions: {}",
        stdout(&full)
    );

    // 9. A click-opened tab (`rel=noopener`, so correlation can't lean on
    //    `window.opener`) is reported as `new_tab` and the pin follows it —
    //    mirroring headless. This is the regression guard for the adoption
    //    race: the create event can be delivered during `settledActionUrl`, so
    //    the adoption is read AFTER settle (whose awaits yield the event loop),
    //    never by a single pre-settle check that would leave the pin on the
    //    opener. Last in the flow: it intentionally leaves an extra tab, and
    //    `drop(fx)` tears the session down.
    let pop_nav = fx.run(&["action", "navigate", &base]);
    assert_eq!(
        code(&pop_nav),
        0,
        "navigate to base failed: {}",
        stdout(&pop_nav)
    );
    let pop_cap = fx.run(&["capture", "--include", "dom"]);
    assert_eq!(code(&pop_cap), 0);
    let pop_snapshot: serde_json::Value =
        serde_json::from_str(&stdout(&pop_cap)).expect("capture json");
    let pop_index = pop_snapshot["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|e| e["id"] == "pop")
        .and_then(|e| e["index"].as_u64())
        .expect("pop index")
        .to_string();
    let in_view = || tabs_now().into_iter().find(|t| t["viewed"] == true);
    let seen_before = in_view().expect("a tab is in view")["id"].take();
    let popped = fx.run(&["action", "click", &pop_index]);
    assert_eq!(code(&popped), 0, "popup click failed: {}", stdout(&popped));
    assert_eq!(
        in_view().expect("a tab is in view")["id"],
        seen_before,
        "a tab that opens from one out of view must not take the view"
    );
    let popped_json: serde_json::Value =
        serde_json::from_str(&stdout(&popped)).expect("action json");
    assert!(
        popped_json["new_tab"]["id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "browser popup must be reported as new_tab: {}",
        stdout(&popped)
    );
    let pop_status = fx.run(&["status"]);
    let pop_status_json: serde_json::Value =
        serde_json::from_str(&stdout(&pop_status)).expect("status json");
    assert!(
        pop_status_json["tab_url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/second")),
        "the popup must be the pinned tab after adoption: {}",
        stdout(&pop_status)
    );

    // Armed monitors follow the working tab across a pin MOVE (here `tab new`),
    // not just a same-tab navigation — headless follows the pin the same way, so
    // browser must too or `console read` on the new tab silently misses its logs.
    // The /log page self-logs on load, so a read after `tab new /log` must see
    // it. Last step in the flow, so the extra tab it leaves is harmless.
    let cstart = fx.run(&["console", "start"]);
    assert_eq!(
        code(&cstart),
        0,
        "console start failed: {}",
        stdout(&cstart)
    );
    let mtab = fx.run(&["tab", "new", &format!("{base}/log")]);
    assert_eq!(
        code(&mtab),
        0,
        "tab new for monitor-follow failed: {}",
        stdout(&mtab)
    );
    // Chrome runs the timers of a tab out of view once a second.
    wait_for(
        Duration::from_secs(5),
        "an armed console monitor must follow the pin onto a new tab",
        || {
            stdout(&fx.run(&["console", "read"]))
                .contains("postnav-monitor-marker")
                .then_some(())
        },
    );

    // The armed intent is AGENT-level, not per-tab: closing the pinned tab must
    // not disarm a monitor the agent started and never stopped. Close the
    // pinned tab, re-pin, and the monitor must still be active — `console read`
    // succeeds (headless persists its armed flag the same way) instead of an
    // InvalidArgument claiming monitoring was never started.
    let tabs = fx.run(&["tab"]);
    let pinned = serde_json::from_str::<serde_json::Value>(&stdout(&tabs))
        .expect("tabs json")
        .as_array()
        .expect("tabs array")
        .iter()
        .find(|t| t["pinned"] == serde_json::Value::Bool(true))
        .and_then(|t| {
            t["id"]
                .as_str()
                .map(str::to_string)
                .or_else(|| t["id"].as_u64().map(|n| n.to_string()))
        })
        .expect("a pinned tab");
    assert_eq!(
        code(&fx.run(&["tab", "close", &pinned])),
        0,
        "closing the pinned tab failed"
    );
    assert_eq!(
        code(&fx.run(&["tab", "new", &base])),
        0,
        "re-pin after closing the monitored tab failed"
    );
    let survived = fx.run(&["console", "read"]);
    assert_eq!(
        code(&survived),
        0,
        "an armed monitor must survive the pinned tab closing (agent-level \
         intent, not per-tab): {}",
        stdout(&survived)
    );

    // Chrome keeps an extension out of data: pages, so browser mode refuses to
    // load one instead of reporting the page it stayed on as loaded.
    let data_url = "data:text/html,<title>data</title>";
    for args in [["action", "navigate", data_url], ["tab", "new", data_url]] {
        let refused = fx.run(&args);
        assert_eq!(code(&refused), 7, "{args:?}: {}", stdout(&refused));
    }
    assert!(stdout(&fx.run(&["eval", "location.protocol"])).contains("http:"));

    common::assert_tab_contract(|args| fx.run(args), &base);
    common::assert_pointer_contract(|args| fx.run(args), &base);
    common::assert_navigation_wait_contract(|args| fx.run(args), &base);
    common::assert_observation_contract(|args| fx.run(args), &base);
    drop(fx);
}
