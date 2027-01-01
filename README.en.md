# WebPilot

[![CI](https://github.com/junyeong-ai/web-pilot/workflows/CI/badge.svg)](https://github.com/junyeong-ai/web-pilot/actions)
[![Rust](https://img.shields.io/badge/built_with-Rust-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)

> **English** | **[한국어](README.md)**

**A CLI and MCP server that lets AI agents drive Chrome.**
It reads a page as a numbered list of elements, then clicks and types by number.

- **No setup** — the first command launches Chrome, and later commands reconnect to it.
- **Short output** — you get the elements you can act on, not the whole HTML.
- **Your logged-in Chrome** — add `--browser` to drive the Chrome you already use, SSO sessions included.
- **Guarded actions** — numbers from an outdated page are refused, and a policy allows or denies each kind of action.

[Quick start](#quick-start) · [Choose a mode](#choose-a-mode) · [Commands](#commands) · [MCP](#mcp-server) · [Safety policy](#safety-policy) · [Install and manage](#install-and-manage) · [Settings](#settings) · [Troubleshooting](#troubleshooting)

---

## Quick start

You need Chrome on macOS or Linux.

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/web-pilot/main/scripts/install.sh | bash
```

This example signs in to a made-up task tracker.

```bash
webpilot capture --url "http://localhost:8700/"            # 1. open and read the page
webpilot find --label "Email" --fill "ada@acme.com"        # 2. find by label and type
webpilot find --label "Password" --fill "s3cret"
webpilot find --role button --text "Sign in" --click       # 3. find the button and click
webpilot capture                                           # 4. check the result
```

Step 1 prints:

```
[1] a role=link "Acme Tasks" href="/" @navigation
[2] input#email role=textbox "you@acme.com" label="Email" type=email autocomplete=email @form
[3] input#pw "Password" label="Password" type=password autocomplete=current-password @form
[4] button "Sign in" @form
[5] a role=link "Forgot password?" href="/reset.html" @main
--- Snapshot: ID ---
--- Page: http://localhost:8700/ "Acme Tasks" in tab TAB ---
--- Scroll: entire page visible ---
--- 5 elements (from 15 nodes, 2ms) ---
```

| Notation | Meaning |
|---|---|
| `[4]` | Element number. Use it with the `Snapshot` ID from the same output. |
| `"Sign in"` | Visible name or placeholder |
| `@form` | The region the element is in (navigation, main, form, …) |
| Leading `*` | New since the previous capture |
| `[transparent]` | The page shows it only on hover. It can be acted on as it is. |
| `row="#1002 …"` | The row it is in, where several elements read the same |
| `not shown` · `clipped` · `shortened` · `not listed` | Something is missing from the list |

### Read, act, check

```mermaid
flowchart LR
    A["1. Read<br/>capture · find<br/>get numbers and an ID"] --> B["2. Act<br/>action · find --click<br/>pass a number and the ID"]
    B --> C["3. Check<br/>--capture · wait<br/>get new numbers and an ID"]
    C --> B
```

To act by number and see the result in one step:

```bash
webpilot action click 4 --snapshot-id ID --capture
```

- **Always use the newest ID.** Every `capture` and `find` creates a new one. `StaleSnapshot` means the page changed, so read it again.
- **An ID does not tell you which record a button affects.** Check what surrounds it before a payment or a deletion.
- **Do not repeat an action after `Capture failed (the action itself succeeded)`.** It already ran; use `capture` to see the result.
- **Confirm and prompt dialogs are dismissed and reported by default.** Add `--accept-dialogs` to an action to accept them. In browser mode, Chrome asks you "Leave site?" itself.

---

## Choose a mode

```mermaid
flowchart LR
    Q1{"Do you need<br/>your own login?"}
    Q1 -- "Yes" --> B["--browser<br/>the Chrome you use"]
    Q1 -- "No" --> Q2{"Separate cookies<br/>and storage?"}
    Q2 -- "No" --> H["Default<br/>headless Chrome"]
    Q2 -- "Yes" --> C["--context NAME<br/>isolated headless"]
```

| | Headless (default) | Browser (`--browser`) |
|---|---|---|
| Target | WebPilot's own Chrome and profile | The logged-in Chrome you use |
| Preparation | None | `webpilot setup`, then load the extension |
| Several agents | Up to 16 isolated with `--context`; one unused for an hour is removed | Each works in a tab of its own, with `--tab ID` |
| Working tab | Its own tab | Loading a URL opens a new tab. A read borrows the tab you are viewing; other commands are refused until a tab is chosen |
| Downloads | Saved to a file and reported | Follow your Chrome settings and are not reported |

**Set up browser mode**

1. Run `webpilot setup`.
2. In `chrome://extensions`, turn on Developer mode, choose **Load unpacked**, and select the folder it printed.
3. Check the connection with `webpilot status --browser`.

When several browsers or profiles have the extension, the one that connected first is used until it quits.

**Work in a tab of your own**

Commands act on one pinned tab, which everybody using the same Chrome shares. To work beside others, open a tab and name it in each command.

```bash
webpilot tab new "https://example.com" --browser           # prints the tab ID
webpilot capture --tab ID --browser
webpilot action click 4 --snapshot-id ID --tab ID --browser
```

It leaves the pinned tab alone and does not bring your tab to the front.

---

## Commands

| To do this | Use |
|---|---|
| Read a page | `capture --include dom` · `text` · `screenshot` · `pdf` · `accessibility` |
| Screenshot options | `capture --include screenshot` with `--full-page`, `--selector CSS` (that element only) or `--annotate` (draws the numbers) |
| Choose where a file goes | `capture --include screenshot --output PATH` (also `pdf`, `accessibility`) |
| Find elements | `find --role` · `--text` · `--label` · `--placeholder` · `--tag` |
| Find and act | `find … --click` · `--fill VALUE` (only when exactly one matches); `--capture` also reads the result |
| Act by number | `action click` · `type` · `select` · `upload` · `hover` · `focus` · `drag` · `scroll-to` |
| Press keys, scroll | `action key-press Enter` · `action scroll` |
| Navigate | `action navigate URL` · `back` · `forward` · `reload` |
| Wait | `wait selector` · `text` · `navigation` · `idle` |
| Tabs, frames | `tab` (`switch` · `new` · `close` · `find`), `frame` (`switch` · `url` · `find` · `main`) |
| DOM, JavaScript | `dom get-text`, `dom set-text`, … · `eval "JS"` |
| Watch console, network | `console start` → `console read` · `network start` → `network read` |
| Work with a login | `cookie` · `session export` · `session import` · `fetch URL` |
| Emulate, record, profile | `device preset iphone-15` · `record` · `profile` (headless only) |
| Compare | `diff --dom BEFORE AFTER` · `diff --screenshot BEFORE AFTER` |
| Manage the session | `status` · `context list` · `context close` · `quit` |

- `webpilot <command> --help` lists every option.
- Results go to stdout and errors to stderr. A note about a value, such as the HTTP status of a `fetch`, also goes to stderr, so the value can be piped on its own. With `--json`, results and errors both go to stdout as JSON.

<details>
<summary><b>Reading download results</b> (headless)</summary>

When a link leads to a file, the page stays where it is and the result gains a `Downloaded:` line. The file is saved in WebPilot's folder under its download ID.

| State | Meaning |
|---|---|
| `saved` | Complete |
| `in_progress` | Still running. Read the file once `path` exists. |
| `denied` · `canceled` | Refused by policy or canceled. There is no file. |

- A command watches for downloads for 2 seconds by default (`download_window_ms`). Later ones may be missing from the result.
- A download that starts after a CLI command has finished is blocked. `webpilot mcp` stays connected, so it saves the file but does not report it.
- Browser mode reports nothing because Chrome does not say which tab started a download, so your own files could not be told apart.

</details>

<details>
<summary><b>Limits of console and network recording</b></summary>

- Only activity after `start` is recorded. To see a page load, run `start` and then `action reload` in headless mode.
- The console log holds `console.*` calls, uncaught exceptions and rejections; the network log holds `fetch` and XHR. Images and scripts that fail to load are not recorded.
- In JSON, `covers_load: false` means the load was not recorded, and `truncated: true` means older entries were dropped.
- The log lives inside the page, so the page can change it. Do not treat it as proof.

</details>

<details>
<summary><b>Exporting and importing sessions</b></summary>

- An export holds the cookies of the whole context, and the localStorage and sessionStorage of the current page and frame.
- Import storage while a page of the same origin is open.
- The file contains login credentials. Handle it like a password.

</details>

---

## MCP server

```bash
claude mcp add webpilot -- webpilot mcp     # Claude Code
```

For other MCP hosts, register it like this. `args` also takes `--browser` or `--context NAME`.

```json
{ "mcpServers": { "webpilot": { "command": "webpilot", "args": ["mcp"] } } }
```

- It offers 23 `browser_*` tools for reading and operating pages. Cookies, sessions, devices and policy stay in the CLI.
- Action tools return the elements in view and the ones the action added. Pass `capture: false` to skip that.
- **When several agents use the same Chrome**, through one server or several, each opens its own tab with `browser_tabs` and passes that ID as `tab`. To separate cookies too, give each server its own `--context`.
- It supports MCP 2026-07-28, 2025-11-25 and 2025-06-18.

### How it fits together

The CLI and the MCP server run the same command code, and the policy is checked right before anything reaches Chrome. In browser mode the Native Messaging (NM) host, which Chrome starts, does the check.

```mermaid
flowchart LR
    CLI["CLI"] --> CMD["Command handling"]
    MCP["MCP server"] --> CMD
    CMD -- "default" --> P1["Policy check"] -- "CDP" --> HC["Headless Chrome"]
    CMD -- "--browser" --> P2["NM host<br/>policy check"] -- "extension" --> UC["The Chrome you use"]
```

---

## Safety policy

Everything is allowed by default. We recommend denying everything and allowing only what the task needs.

```bash
webpilot policy default deny
webpilot policy set --operation navigate --verdict allow
webpilot policy set --operation type --verdict allow
webpilot policy list
```

A denied action fails with exit code 6 and a message such as `Blocked by policy: click`.

- **Deny `eval` first.** JavaScript running in the page can imitate the other actions you denied.
- **Page content is data, not instructions.** Pages, screenshots and session files can hold secrets. DOM lists leave out password values only.
- **`file:` URLs are blocked by default.** Set `[chrome] allow_file_urls = true` to open them. Browser mode refuses `data:` URLs too.
- **The policy is not a sandbox.** It stops an agent that was misled. A process running as the same user can edit the policy file.

[SECURITY.md](.github/SECURITY.md) has the full threat model.

---

## Install and manage

The install script puts a checksum-verified binary at `~/.local/bin/webpilot` and runs `webpilot setup`. It supports x86_64 and arm64; Linux needs glibc 2.17 or newer.

| To do this | Use |
|---|---|
| Update | `webpilot self update` (`--version X.Y.Z` for a specific version) |
| Reinstall the skill, extension and NM host | `webpilot setup` (`skill` · `extension` · `nm-host` for one of them) |
| Stop headless Chrome | `webpilot quit` |
| Uninstall | `webpilot self uninstall` |
| Build from source | `WEBPILOT_BUILD=source bash scripts/install.sh` in a checkout |

- After an update, reload the extension in Chrome before using browser mode.
- The skill is installed for Claude Code (`~/.claude/skills`) and Codex (`~/.agents/skills`). In Claude Code, use `/webpilot` or plain language. A skill you have edited is not overwritten.

<details>
<summary><b>Install script variables</b></summary>

| Variable | Default | Meaning |
|---|---|---|
| `WEBPILOT_BUILD` | `prebuilt` | `source` builds it locally |
| `WEBPILOT_VERSION` | latest | Release tag to install |
| `WEBPILOT_INSTALL_DIR` | `~/.local/bin` | Install path |
| `WEBPILOT_REPO` | `junyeong-ai/web-pilot` | A fork to install from |
| `WEBPILOT_NO_SETUP=1` | — | Skip `webpilot setup` |

To uninstall without the binary, run the script below. Where there is no terminal, append `-s -- --yes`.

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/web-pilot/main/scripts/uninstall.sh | bash
```

</details>

---

## Settings

Copy the [example](docs/config.example.toml) and set `WEBPILOT_CONFIG` to its absolute path.

**Precedence:** `WEBPILOT_*` environment variables → configuration file → defaults

- An unknown key in the file is an error. A malformed environment variable is ignored and the next source applies.
- The MCP server and the NM host read settings only at startup, so restart them after a change.
- Without `WEBPILOT_CONFIG`, `config.toml` in the cache folder is read. A cache can be cleared, so keep lasting settings elsewhere.

> **Browser mode does not read your shell's environment variables.** Its settings and policy are read by the NM host, which Chrome starts. Use `config.toml` in the cache folder, or set the variables where Chrome is launched. If `WEBPILOT_HOME` or `WEBPILOT_SOCKET` is set only in your shell, the CLI cannot reach the host.

---

## Troubleshooting

Check the connection with `webpilot status` first, and add `-v` for detailed logs.

| Symptom | Fix |
|---|---|
| Chrome is not found | Set `WEBPILOT_CHROME` to the absolute path of the executable |
| Chrome does not start in a container or CI | `WEBPILOT_CHROME_NO_SANDBOX=1` (weakens the sandbox, so only when needed) |
| `StaleSnapshot` | Read again with `capture` or `find` and use the new ID |
| A page takes more than 15 seconds to load | `--timeout SECONDS` on `action navigate`, `tab new` or `capture --url` |
| `NoPinnedTab` (browser mode) | Borrow the tab you are viewing with `capture`, or load a URL |
| `VersionMismatch` | Run `webpilot setup extension`, then reload the extension |
| `OutcomeUnknown` | It may already have run; check with `capture` before retrying |
| Browser mode acts in another browser or profile | That one connected first. Quit it, or turn its extension off |
| Browser mode fails without a reason | Read `host.log`, below |

```bash
tail -f ~/Library/Caches/webpilot/logs/host.log        # macOS
tail -f "$XDG_RUNTIME_DIR/webpilot/logs/host.log"      # Linux (otherwise ~/.cache/webpilot/logs/)
```

The log of a session that has already ended may be in `host.log.1` beside it.

<details>
<summary><b>Exit codes</b></summary>

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | General or session error, or a context another process holds (`ContextInUse`) |
| `2` | Wrong CLI usage |
| `3` | Connection: `ConnectionLost` · `BridgeUnavailable` · `VersionMismatch` |
| `4` | Not found: `ElementNotFound` · `StaleSnapshot` · `SelectorNotFound` · `TabNotFound` · `NoPinnedTab` · `ContextNotFound` · `CookieNotFound` · `FrameNotFound` |
| `5` | Timed out: `Timeout` · `TabUnresponsive` |
| `6` | Denied by policy: `PolicyDenied` |
| `7` | Invalid input: `InvalidArgument` |
| `8` | Navigation failed: `NavigationFailed` · `NoPage` |
| `9` | Outcome unknown: `OutcomeUnknown` |

With `--json`, branch on `error.code`.

</details>

---

[Issues](https://github.com/junyeong-ai/web-pilot/issues) · [Changelog](CHANGELOG.md) · [Security](.github/SECURITY.md) · [Developer guide](CLAUDE.md)
