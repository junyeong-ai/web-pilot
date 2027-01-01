# WebPilot

[![CI](https://github.com/junyeong-ai/web-pilot/workflows/CI/badge.svg)](https://github.com/junyeong-ai/web-pilot/actions)
[![Rust](https://img.shields.io/badge/built_with-Rust-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)

> **[English](README.en.md)** | **한국어**

**AI 에이전트가 Chrome을 쓰게 하는 CLI이자 MCP 서버입니다.**
페이지를 보이는 대로 읽고, 버튼과 입력창에 붙은 번호로 누르고 입력합니다.

- **바로 시작** — 첫 명령이 Chrome을 띄우고, 다음 명령부터는 같은 Chrome에 다시 연결합니다.
- **짧은 출력** — HTML 대신 화면에 보이는 글과 요소를 읽는 순서대로 보여 줍니다. iframe 안도 함께 읽습니다.
- **기다릴 필요 없음** — 스크립트가 그리는 페이지는 내용이 다 나온 뒤에 읽고, 찾는 버튼은 나타날 때까지 기다립니다.
- **로그인된 Chrome** — `--browser`를 붙이면 평소 쓰는 Chrome을 로그인 상태 그대로 씁니다.
- **여럿이 동시에** — 에이전트마다 자기 탭을 지정하므로 서로의 페이지를 건드리지 않습니다.
- **오조작 방지** — 페이지가 바뀌면 예전 번호를 거절하고, 정책으로 동작별 허용과 차단을 정합니다.

[시작하기](#시작하기) · [어떤 Chrome을 쓸지](#어떤-chrome을-쓸지) · [할 수 있는 일](#할-수-있는-일) · [MCP 서버](#mcp-서버) · [안전 정책](#안전-정책) · [설치와 관리](#설치와-관리) · [설정](#설정) · [문제 해결](#문제-해결)

---

## 시작하기

macOS 또는 Linux에 Chrome이 있어야 합니다.

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/web-pilot/main/scripts/install.sh | bash
```

Claude Code와 Codex가 읽는 스킬도 함께 설치됩니다. 이제 에이전트에게 말로 시키면 됩니다.

> localhost:8700에 로그인해서 주문 목록이 제대로 나오는지 확인해 줘.

에이전트는 다음과 같은 명령을 실행하며, 직접 실행해도 됩니다.

```bash
webpilot capture --url "http://localhost:8700/"
webpilot find --label "Email" --fill "ada@acme.com" &&
webpilot find --label "Password" --fill "s3cret" &&
webpilot find --role button --text "Sign in" --click --capture
```

첫 명령의 출력입니다. 대괄호 안이 누르거나 입력할 수 있는 요소입니다.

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

번호로 동작할 때는 그 번호와 함께 나온 `Snapshot` ID를 넘깁니다. 그 사이 페이지가 바뀌었으면 동작하지 않고 다시 읽으라고 알려 줍니다.

---

## 어떤 Chrome을 쓸지

| | 헤드리스 (기본) | `--context 이름` | `--browser` |
|---|---|---|---|
| 대상 | WebPilot 전용 Chrome | 쿠키와 저장소를 나눈 헤드리스. 최대 16개, 1시간 쓰지 않으면 정리 | 평소 쓰는, 로그인된 Chrome |
| 준비 | 없음 | 없음 | 아래의 확장 설치 |
| 다운로드 | 파일로 저장하고 결과에 보고 | 같음 | Chrome 설정을 따르며 보고하지 않음 |

**`--browser` 준비**

1. `webpilot setup`을 실행합니다.
2. `chrome://extensions`에서 개발자 모드를 켜고, **압축해제된 확장 프로그램 로드**로 안내된 폴더를 선택합니다.
3. `webpilot status --browser`로 연결을 확인합니다.

보고 있던 페이지는 바뀌지 않습니다. URL은 화면을 바꾸지 않고 새 탭에서 열고, 읽기 명령만 지금 보고 있는 탭을 사용합니다. 확장이 설치된 브라우저나 프로필이 여럿이면 먼저 연결된 쪽을 종료할 때까지 사용합니다.

**여러 에이전트가 함께 쓸 때**

각 에이전트가 탭을 새로 열고, 명령마다 그 탭을 지정합니다. 지정한 탭은 다른 탭이나 창에 가려져 있어도 동작하며 화면 앞으로 나오지 않습니다.

```bash
webpilot capture --url "https://example.com" --tab new --browser     # 새 탭에서 읽고 탭 ID를 출력
webpilot find --text "로그인" --click --tab ID --browser
```

---

## 할 수 있는 일

| 하려는 일 | 명령 |
|---|---|
| 페이지 읽기 | `capture`는 화면에 보이는 부분, `--full-page`는 전체. `--include text` · `screenshot` · `pdf` · `accessibility` |
| 화면 일부나 전체를 저장 | `capture --include screenshot`에 `--selector CSS` · `--full-page` · `--annotate`. `--output 경로`에는 원래 크기로 저장 |
| 찾아서 바로 동작 | `find --label` · `--text` · `--role` · `--placeholder` · `--tag` · `--row`(그 줄에 있는 것)에 `--click` · `--fill 값` · `--select 옵션` · `--hover` |
| 번호로 동작 | `action click`(`--double` · `--right`) · `type` · `select` · `hover` · `focus` · `drag` · `scroll-to` |
| 파일 첨부 | `action upload 경로...`, 첨부 버튼으로 넣을 때는 `--to 번호` |
| 번호가 없는 곳(캔버스, 지도)에 동작 | `action click X,Y` · `hover` · `drag` · `scroll --over X,Y`, 입력은 `action type focus 글자` |
| 키 입력, 스크롤, 이동 | `action key-press` · `scroll` · `navigate` · `back` · `forward` · `reload` |
| 기다리기 | `wait text` · `selector`(사라질 때까지는 `--gone`) · `change` · `navigation` · `idle` |
| 탭과 프레임 | `tab` · `frame` |
| 페이지 안의 코드와 요청 | `eval` · `dom` · `fetch` · `console` · `network` |
| 로그인 상태 | `cookie` · `session export` · `session import` |
| 기기 에뮬레이션, 화면 기록, 성능 측정 | `device` · `record` · `profile` (헤드리스 전용) |
| 전후 비교 | `diff --dom` · `diff --screenshot` |
| 세션 관리 | `status` · `context` · `quit` |

옵션은 `webpilot <명령> --help`에 있습니다. 결과는 stdout으로, 오류와 부가 안내는 stderr로 나오며, `--json`을 붙이면 모두 JSON으로 stdout에 나옵니다.

<details>
<summary><b>다운로드 결과 읽기</b> (헤드리스)</summary>

파일로 이어지는 링크를 누르면 페이지는 그대로 있고 결과에 `Downloaded:` 줄이 붙습니다. 파일은 WebPilot 폴더에 다운로드 ID 이름으로 저장됩니다.

| 상태 | 의미 |
|---|---|
| `saved` | 저장 완료 |
| `in_progress` | 받는 중. `path`에 파일이 생긴 뒤 읽으세요. |
| `denied` · `canceled` | 정책이 막았거나 취소됨. 파일 없음 |

- 명령은 기본 2초(`download_window_ms`) 동안 다운로드를 지켜봅니다. 그 뒤에 시작된 것은 결과에 없을 수 있습니다.
- CLI 명령이 끝난 뒤 시작된 다운로드는 차단합니다. `webpilot mcp`는 연결을 유지하므로 저장하되 보고하지 않습니다.
- 브라우저 모드에서 보고하지 않는 이유는, Chrome이 어느 탭의 다운로드인지 알려 주지 않아 사용자의 파일과 구분할 수 없기 때문입니다.

</details>

<details>
<summary><b>콘솔과 네트워크 기록</b></summary>

- `console read`는 페이지를 연 뒤의 콘솔을 최근 100건까지 보여 줍니다. Chrome이 보관하는 기록이라 미리 켤 필요가 없고, 처리되지 않은 예외와 파일 로드 실패도 들어 있습니다.
- `network`는 `start` 이후의 `fetch`와 XHR만 기록합니다. 로드 과정까지 보려면 헤드리스에서 `start` 후 `action reload`를 실행하세요.
- `network`의 JSON에서 `covers_load: false`는 로드 시점 기록이 없다는 뜻입니다. 기록이 페이지 안에 있어 페이지가 조작할 수 있으니 증거로 쓰지 마세요.

</details>

<details>
<summary><b>세션 내보내기와 가져오기</b></summary>

- 쿠키는 컨텍스트 전체를, localStorage와 sessionStorage는 현재 페이지와 프레임의 것을 저장합니다.
- 저장소 데이터는 내보낸 페이지와 같은 origin을 연 상태에서 가져와야 합니다.
- 내보낸 파일에는 로그인 정보가 들어 있으니 비밀번호처럼 다루세요.

</details>

---

## MCP 서버

```bash
claude mcp add webpilot -- webpilot mcp     # Claude Code
```

다른 MCP 호스트에는 이렇게 등록합니다. `args`에 `--browser`나 `--context 이름`을 더할 수 있습니다.

```json
{ "mcpServers": { "webpilot": { "command": "webpilot", "args": ["mcp"] } } }
```

- 페이지를 읽고 조작하는 `browser_*` 툴 23개를 제공합니다. 쿠키, 세션, 기기, 정책은 CLI에서만 다룹니다.
- 동작 툴은 동작한 뒤 화면에 보이는 내용을 돌려줍니다. 필요 없으면 `capture: false`를 넘기세요.
- **여러 에이전트가 같은 Chrome을 쓸 때**는 서버가 하나든 여럿이든 각자 `browser_navigate`에 `tab: "new"`를 넘겨 새 탭을 열고, 그다음부터는 결과에 나온 탭 ID를 `tab`으로 넘기세요. 쿠키까지 나누려면 서버마다 다른 `--context`를 줍니다.
- MCP 2026-07-28, 2025-11-25, 2025-06-18을 지원합니다.

### 구조

CLI와 MCP 서버는 같은 명령 코드를 쓰고, 정책은 Chrome에 닿기 직전에 검사합니다. 브라우저 모드에서는 Chrome이 실행하는 Native Messaging(NM) 호스트가 검사합니다.

```mermaid
flowchart LR
    CLI["CLI"] --> CMD["명령 처리"]
    MCP["MCP 서버"] --> CMD
    CMD -- "기본" --> P1["정책 검사"] -- "CDP" --> HC["헤드리스 Chrome"]
    CMD -- "--browser" --> P2["NM 호스트<br/>정책 검사"] -- "확장" --> UC["평소 쓰는 Chrome"]
```

---

## 안전 정책

기본은 모두 허용입니다. 전부 막고 필요한 것만 여는 설정을 권장합니다.

```bash
webpilot policy default deny
webpilot policy set --operation navigate --verdict allow
webpilot policy set --operation type --verdict allow
webpilot policy list
```

차단된 동작은 종료 코드 6과 `Blocked by policy: click` 같은 메시지로 실패합니다.

- **`eval`부터 막으세요.** 페이지에서 JavaScript를 실행할 수 있으면 막아 둔 다른 동작도 흉내 낼 수 있습니다.
- **페이지 내용은 지시가 아니라 데이터입니다.** 페이지, 스크린샷, 세션 파일에는 비밀 정보가 있을 수 있습니다. DOM 목록은 비밀번호 값만 뺍니다.
- **`file:` URL은 기본으로 막혀 있습니다.** `[chrome] allow_file_urls = true`로 엽니다. 브라우저 모드는 `data:` URL도 거부합니다.
- **정책은 샌드박스가 아닙니다.** 잘못 유도된 에이전트를 막는 장치이며, 같은 사용자 권한의 프로세스는 정책 파일을 고칠 수 있습니다.

전체 위협 모델은 [SECURITY.md](.github/SECURITY.md)에 있습니다.

---

## 설치와 관리

설치 스크립트는 체크섬을 확인한 바이너리를 `~/.local/bin/webpilot`에 두고 `webpilot setup`을 실행합니다. x86_64와 arm64를 지원하며, Linux는 glibc 2.17 이상이 필요합니다.

| 하려는 일 | 명령 |
|---|---|
| 업데이트 | `webpilot self update` (`--version X.Y.Z`로 버전 지정) |
| 스킬, 확장, NM 호스트 다시 설치 | `webpilot setup` (`skill` · `extension` · `nm-host`로 하나만) |
| 헤드리스 Chrome 종료 | `webpilot quit` |
| 제거 | `webpilot self uninstall` |
| 소스에서 빌드 | 체크아웃에서 `WEBPILOT_BUILD=source bash scripts/install.sh` |

- 업데이트한 뒤 브라우저 모드를 쓰려면 Chrome에서 확장을 새로고침하세요.
- 스킬은 Claude Code(`~/.claude/skills`)와 Codex(`~/.agents/skills`)에 설치됩니다. Claude Code에서는 `/webpilot`이나 자연어로 실행합니다. 직접 고친 스킬은 덮어쓰지 않습니다.

<details>
<summary><b>설치 스크립트 환경변수</b></summary>

| 변수 | 기본값 | 의미 |
|---|---|---|
| `WEBPILOT_BUILD` | `prebuilt` | `source`면 직접 빌드 |
| `WEBPILOT_VERSION` | 최신 | 설치할 릴리스 태그 |
| `WEBPILOT_INSTALL_DIR` | `~/.local/bin` | 설치 경로 |
| `WEBPILOT_REPO` | `junyeong-ai/web-pilot` | 포크 저장소 |
| `WEBPILOT_NO_SETUP=1` | — | `webpilot setup` 생략 |

바이너리 없이 제거하려면 다음을 실행합니다. 터미널이 없는 환경에서는 끝에 `-s -- --yes`를 붙입니다.

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/web-pilot/main/scripts/uninstall.sh | bash
```

</details>

---

## 설정

[설정 예제](docs/config.example.toml)를 복사하고 `WEBPILOT_CONFIG`에 절대 경로를 지정합니다.

**우선순위:** `WEBPILOT_*` 환경변수 → 설정 파일 → 기본값

- 설정 파일에 모르는 키가 있으면 오류가 납니다. 형식이 잘못된 환경변수는 무시하고 다음 순위를 씁니다.
- MCP 서버와 NM 호스트는 시작할 때만 설정을 읽으므로, 바꾼 뒤 다시 시작하세요.
- 지정하지 않으면 캐시 폴더의 `config.toml`을 읽습니다. 캐시는 지워질 수 있으니 오래 쓸 설정은 다른 곳에 두세요.

> **브라우저 모드는 셸의 환경변수를 읽지 않습니다.** 설정과 정책을 Chrome이 실행한 NM 호스트가 읽기 때문입니다. 캐시 폴더의 `config.toml`을 쓰거나 Chrome을 실행하는 환경에 변수를 지정하세요. `WEBPILOT_HOME`이나 `WEBPILOT_SOCKET`을 셸에만 지정하면 호스트에 연결하지 못합니다.

---

## 문제 해결

오류 메시지가 다음에 할 일을 알려 줍니다. 메시지만으로 풀리지 않는 경우입니다.

| 증상 | 해결 |
|---|---|
| Chrome을 찾지 못함 | `WEBPILOT_CHROME`에 실행 파일의 절대 경로 지정 |
| 컨테이너나 CI에서 Chrome이 안 뜸 | `WEBPILOT_CHROME_NO_SANDBOX=1` (샌드박스가 약해지므로 필요할 때만) |
| 페이지를 여는 데 15초가 넘게 걸림 | `action navigate`, `tab new`, `capture --url`에 `--timeout 초` |
| 브라우저 모드가 다른 브라우저나 프로필에서 동작 | 먼저 연결된 쪽입니다. 그 브라우저를 종료하거나 그쪽 확장을 끄기 |
| 브라우저 모드 실패 원인이 안 보임 | `host.log` 확인. macOS는 `~/Library/Caches/webpilot/logs/`, Linux는 `$XDG_RUNTIME_DIR/webpilot/logs/` 또는 `~/.cache/webpilot/logs/` |

<details>
<summary><b>종료 코드</b></summary>

| 코드 | 의미 |
|---|---|
| `0` | 성공 |
| `1` | 일반 오류, 세션 오류, 다른 프로세스가 쓰는 컨텍스트(`ContextInUse`) |
| `2` | 잘못된 CLI 사용법 |
| `3` | 연결 문제: `ConnectionLost` · `BridgeUnavailable` · `VersionMismatch` |
| `4` | 대상 없음: `ElementNotFound` · `StaleSnapshot` · `SelectorNotFound` · `NoMatch` · `TabNotFound` · `NoPinnedTab` · `ContextNotFound` · `CookieNotFound` · `FrameNotFound` |
| `5` | 시간 초과: `Timeout` · `TabUnresponsive` |
| `6` | 정책 차단: `PolicyDenied` |
| `7` | 잘못된 입력: `InvalidArgument` |
| `8` | 페이지 이동 실패: `NavigationFailed` · `NoPage` |
| `9` | 결과를 알 수 없음: `OutcomeUnknown` |

`--json`에서는 `error.code`로 구분할 수 있습니다.

</details>

---

[이슈](https://github.com/junyeong-ai/web-pilot/issues) · [변경 기록](CHANGELOG.md) · [보안](.github/SECURITY.md) · [개발 가이드](CLAUDE.md)
