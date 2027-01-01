# WebPilot

[![CI](https://github.com/junyeong-ai/web-pilot/workflows/CI/badge.svg)](https://github.com/junyeong-ai/web-pilot/actions)
[![Rust](https://img.shields.io/badge/built_with-Rust-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)

> **English** | **[한국어](README.md)**

**A CLI and MCP server that lets AI agents use Chrome.**
It reads a page as it looks, then presses and types by the number on each button and field.

- **Starts at once** — the first command launches Chrome, and later commands reconnect to it.
- **Short output** — you get the text and controls in view, in reading order, not the HTML. iframes are read too.
- **No waiting to script** — a page that scripts draw is read once it is complete, and a button is looked for until it is there.
- **Your logged-in Chrome** — add `--browser` to use the Chrome you already use, with its logins.
- **Several at a time** — each agent names its own tab, so none touches another's page.
- **Guarded actions** — numbers from an outdated page are refused, and a policy allows or denies each kind of action.

[Get started](#get-started) · [Which Chrome](#which-chrome) · [What it can do](#what-it-can-do) · [MCP server](#mcp-server) · [Safety policy](#safety-policy) · [Install and manage](#install-and-manage) · [Settings](#settings) · [Troubleshooting](#troubleshooting)

---

## Get started

You need Chrome on macOS or Linux.

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/web-pilot/main/scripts/install.sh | bash
```

This also installs the skill that Claude Code and Codex read. Now tell your agent what you want.

> Sign in to localhost:8700 and check that the order list shows up.

The agent runs commands like these, and so can you.

```bash
webpilot capture --url "http://localhost:8700/"
webpilot find --label "Email" --fill "ada@acme.com" &&
webpilot find --label "Password" --fill "s3cret" &&
webpilot find --role button --text "Sign in" --click --capture
```

The first one prints the page. What stands in brackets can be pressed or filled.

```
Page: http://localhost:8700/ "Acme Tasks" in tab TAB
Snapshot: ID
View: the whole page

[1 link "Acme Tasks" href="/"]
# Sign in
[2 textbox "Email" type=email placeholder="you@acme.com"]
[3 input "Password" type=password]
Forgot it? [4 link "Reset your password" href="/reset"]
[5 button "Sign in"]
```

To act on a number, pass the `Snapshot` ID it came with. If the page has changed since, nothing is pressed and the error says to read it again.

---

## Which Chrome

| | Headless (default) | `--context NAME` | `--browser` |
|---|---|---|---|
| Target | WebPilot's own Chrome | Headless with separate cookies and storage. Up to 16; one unused for an hour is removed | The logged-in Chrome you use |
| Preparation | None | None | The extension, below |
| Downloads | Saved to a file and reported | The same | Follow your Chrome settings and are not reported |

**Set up `--browser`**

1. Run `webpilot setup`.
2. In `chrome://extensions`, turn on Developer mode, choose **Load unpacked**, and select the folder it printed.
3. Check the connection with `webpilot status --browser`.

The page you are on stays as it is: a URL opens in a new tab behind it, and only a command that reads uses the tab you are viewing. When several browsers or profiles have the extension, the one that connected first is used until it quits.

**When several agents share it**

Each agent opens a tab and names it in every command. The tab works behind other tabs and windows and does not come to the front.

```bash
webpilot capture --url "https://example.com" --tab new --browser     # reads it in a new tab and prints the tab ID
webpilot find --text "Sign in" --click --tab ID --browser
```

---

## What it can do

| To do this | Use |
|---|---|
| Read a page | `capture` for what is in view, `--full-page` for all of it. `--include text` · `screenshot` · `pdf` · `accessibility` |
| Save part or all of the screen | `capture --include screenshot` with `--selector CSS` · `--full-page` · `--annotate`. `--output PATH` keeps its full size |
| Find and act | `find --label` · `--text` · `--role` · `--placeholder` · `--tag` · `--row` (what stands in that row) with `--click` · `--fill VALUE` · `--select OPTION` · `--hover` |
| Act by number | `action click` (`--double` · `--right`) · `type` · `select` · `hover` · `focus` · `drag` · `scroll-to` |
| Attach files | `action upload PATH...`, with `--to NUMBER` through the page's own button |
| Act where there is no number (a canvas, a map) | `action click X,Y` · `hover` · `drag` · `scroll --over X,Y`, and `action type focus TEXT` |
| Press keys, scroll, navigate | `action key-press` · `scroll` · `navigate` · `back` · `forward` · `reload` |
| Wait | `wait text` · `selector` (`--gone` until it goes) · `change` · `navigation` · `idle` |
| Tabs and frames | `tab` · `frame` |
| Code and requests in the page | `eval` · `dom` · `fetch` · `console` · `network` |
| Work with a login | `cookie` · `session export` · `session import` |
| Emulate, record, profile | `device` · `record` · `profile` (headless only) |
| Compare | `diff --dom` · `diff --screenshot` |
| Manage the session | `status` · `context` · `quit` |

`webpilot <command> --help` lists every option. Results go to stdout, errors and side notes to stderr; with `--json`, all of it goes to stdout as JSON.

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
<summary><b>Console and network logs</b></summary>

- `console read` shows the last 100 messages since the page loaded. Chrome keeps them, so there is nothing to turn on first, and uncaught exceptions and files that did not load are among them.
- `network` records `fetch` and XHR, and only after `start`. To see a page load, run `start` and then `action reload` in headless mode.
- In the JSON of `network`, `covers_load: false` means the load was not recorded. The log lives inside the page, so the page can change it. Do not treat it as proof.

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
- Action tools return what is in view after the action. Pass `capture: false` to skip that.
- **When several agents use the same Chrome**, through one server or several, each opens its own tab with `browser_navigate` and `tab: "new"`, and passes the ID it gets as `tab` from then on. To separate cookies too, give each server its own `--context`.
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

An error says what to do next. These are the cases it cannot settle.

| Symptom | Fix |
|---|---|
| Chrome is not found | Set `WEBPILOT_CHROME` to the absolute path of the executable |
| Chrome does not start in a container or CI | `WEBPILOT_CHROME_NO_SANDBOX=1` (weakens the sandbox, so only when needed) |
| A page takes more than 15 seconds to load | `--timeout SECONDS` on `action navigate`, `tab new` or `capture --url` |
| Browser mode acts in another browser or profile | That one connected first. Quit it, or turn its extension off |
| Browser mode fails without a reason | Read `host.log`, in `~/Library/Caches/webpilot/logs/` on macOS and `$XDG_RUNTIME_DIR/webpilot/logs/` or `~/.cache/webpilot/logs/` on Linux |

<details>
<summary><b>Exit codes</b></summary>

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | General or session error, or a context another process holds (`ContextInUse`) |
| `2` | Wrong CLI usage |
| `3` | Connection: `ConnectionLost` · `BridgeUnavailable` · `VersionMismatch` |
| `4` | Not found: `ElementNotFound` · `StaleSnapshot` · `SelectorNotFound` · `NoMatch` · `TabNotFound` · `NoPinnedTab` · `ContextNotFound` · `CookieNotFound` · `FrameNotFound` |
| `5` | Timed out: `Timeout` · `TabUnresponsive` |
| `6` | Denied by policy: `PolicyDenied` |
| `7` | Invalid input: `InvalidArgument` |
| `8` | Navigation failed: `NavigationFailed` · `NoPage` |
| `9` | Outcome unknown: `OutcomeUnknown` |

With `--json`, branch on `error.code`.

</details>

---

[Issues](https://github.com/junyeong-ai/web-pilot/issues) · [Changelog](CHANGELOG.md) · [Security](.github/SECURITY.md) · [Developer guide](CLAUDE.md)
