# WebPilot

One Rust binary, `webpilot`, drives Chrome for AI agents: headless over CDP, or the user's own Chrome
through a Native Messaging (NM) host and `extension/`. Each command has one handler, generic over
`Transport`; both modes and the MCP server (`webpilot mcp`) go through it.

## Check a change

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked --no-fail-fast
RUSTDOCFLAGS='-D warnings -D rustdoc::broken-intra-doc-links' cargo doc --workspace --no-deps --locked
npm ci && npm run lint      # Node version in .node-version
shellcheck scripts/*.sh
# after a dependency or workflow change:
cargo deny check
npm audit
GH_TOKEN="$(gh auth token)" zizmor .
```

- `cargo test` skips the suites that drive a real Chrome. Run the one for the surface you changed
  (`e2e_headless`, `e2e_browser`, `e2e_mcp`); `extension/content/` runs in both modes, so it needs the
  first two. `npx @puppeteer/browsers install chrome@stable` unpacks a Chrome for Testing into `chrome/`.
  `WEBPILOT_CHROME="<path to it>" cargo test -p webpilot-cli --locked --test e2e_headless -- --ignored`
- `webpilot` on PATH is the installed release, and the `webpilot` skill a session loads is the installed
  copy in `~/.claude/skills`: neither shows your change. Run `target/debug/webpilot`.
- Run it with `WEBPILOT_HOME` and `WEBPILOT_DATA_HOME` set to a scratch directory. Without them it shares
  the user's live Chrome session and policy store: `quit` closes their tabs, `policy` rewrites their deny
  rules. `setup`, `self update` and `self uninstall` change the user's installation whatever those
  variables say, so run them only when the task is that installation.
- Pushing a `v*` tag publishes the release that `webpilot self update` installs. A release commit moves the
  version in `Cargo.toml`, `Cargo.lock` and `extension/manifest.json` together.

## What no check catches

- **Descriptions of behaviour.** A change to a flag, output line, error, exit code, setting or default
  updates every text that states it: `README.md`, `README.en.md`, `.claude/skills/webpilot/SKILL.md`,
  `INSTRUCTIONS` and the tool schemas in `mcp.rs`, clap help, `docs/config.example.toml`,
  `.github/SECURITY.md`; and adds a `CHANGELOG.md` entry under `[Unreleased]`.
- **The other mode.** `extension/background/{action,capture,query,state,browser}.js` mirror the same-named
  files in `transport/local/`. `browser_parity.rs` compares command names, not behaviour: a fix in one half
  belongs in the other, or the commit says why not.
- **A new `Command`.** The compiler and `browser_parity.rs` name the arms it needs, except `observes()` in
  `router.js`, which counts an unlisted command as one that shows the agent the document it started in.
- **A new headless-only command** has no `Command`, so nothing gates it: call `policy::enforce_key` in its
  handler, and in `run_headless_mode` so that a denied one does not launch Chrome.
- **An error code written in JS** that is not a `WebPilotError` variant arrives as `Other`, exit 1.
- **A setting or path** read past `webpilot::settings` or `webpilot::dirs` ignores `config.toml` and
  `WEBPILOT_HOME`.
- **`extension/vendor/semantics.js`** is generated: change `scripts/build-semantics.mjs` or the
  dependencies, then `npm run build`.

## Invariants

- **State is re-established per command.** A CLI command is a short process, `webpilot mcp` and the NM host
  live for a session, and Chrome outlives them all. So what a command depends on (bound tab and frame,
  download behaviour, device emulation, monitor hooks) is read from the browser and the persisted record on
  every command, in `LocalTransport::send` and the host's request path. Set once at startup or cached in the
  process, it reverts or goes stale in one of the two lifetimes; `e2e_mcp.rs` covers the long one.
- **An effect is never sent twice.** When its reply is lost it may have run: it returns `OutcomeUnknown`, and
  reconnect code does not replay it. A failure after the effect, such as the `--capture` snapshot, is
  reported beside the success (`capture_error`), never as a failed command. `replaySafe` in `content.js`
  lists only bridge messages that are safe to send twice.
- **An effect never lands on a page the agent did not choose.** In browser mode only a read resolves its tab
  with `resolveTabForRead()`, which borrows the tab the user is viewing; a handler that changes the page uses
  `resolveActiveTab()`. Every URL load goes through `navigateBoundTab()`, which leaves the user's page alone.
  A pinned tab or frame that vanished is a typed error, never a fallback the agent is not told about.
- **The page is hostile.** It can read and forge anything in the MAIN world, so state the agent relies on
  stays in the bridge's isolated world, and what is read back from MAIN (monitor buffers, dialog records) is
  checked for shape and never taken as proof. A page-controlled string is clipped with `clip()` when
  extracted and passes `line_safe` when rendered; otherwise a title can forge a footer line.
- **A service-worker listener that outlives a request** is registered at the top level of
  `service-worker.js`. Registered after startup, it does not wake a suspended worker, so the event is lost.

## Settled decisions

The threat model is `.github/SECURITY.md`; the CDP session model, page-side monitors and BiDi are
`docs/cdp-flat-session-migration.md`. Also settled:

- Headless CDP stays on a loopback TCP port that a same-user process can reach. Chrome's pipe transport
  cannot serve separate CLI processes re-attaching to one Chrome, and a broker daemon adds more failure modes
  than it removes.
- Browser mode neither gates nor reports downloads. `chrome.downloads` names no initiating tab, so a report
  would credit the user's own downloads to the agent and leak their paths, and it can only cancel a transfer
  after it has started.
- Browser mode uses no URL-matched MAIN-world content script, which would reach every tab the user browses,
  and no session-long debugger attach, which keeps Chrome's debugging banner up.
- Agents that share a browser name their tab on each command (`--tab`, the MCP `tab` argument) instead of holding a
  session of their own. A named session is state to create, expire and clean up, and the tab ID already is that
  state. Separate cookies are a headless `--context`.
- The browser that connected first serves `--browser` until it quits. Were the last one served, a browser the user
  opens would take over the commands of a running task.
- The `row` text of a listing is shown, not checked: an action in a row that holds a clock or a price would always
  be refused as stale.
- The MCP server speaks JSON-RPC without a protocol crate and exposes page interaction only. Cookies,
  sessions, device and policy stay CLI-only.
