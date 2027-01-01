# WebPilot

[![CI](https://github.com/junyeong-ai/web-pilot/workflows/CI/badge.svg)](https://github.com/junyeong-ai/web-pilot/actions)
[![Rust](https://img.shields.io/badge/built_with-Rust-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)

> **[English](README.en.md)** | **한국어**

**AI 에이전트가 Chrome을 조작하는 CLI이자 MCP 서버입니다.**
페이지를 번호가 붙은 요소 목록으로 읽고, 그 번호로 클릭하고 입력합니다.

- **바로 시작** — 첫 명령이 Chrome을 띄우고, 다음 명령부터는 같은 Chrome에 다시 연결합니다.
- **짧은 출력** — HTML 전체 대신 조작할 수 있는 요소만 보여 줍니다.
- **로그인된 Chrome** — `--browser`를 붙이면 평소 쓰는 Chrome을 SSO 로그인 상태 그대로 조작합니다.
- **오조작 방지** — 페이지가 바뀌면 예전 번호를 거절하고, 정책으로 동작별 허용과 차단을 정합니다.

[빠른 시작](#빠른-시작) · [모드 선택](#모드-선택) · [명령어](#명령어) · [MCP](#mcp-서버) · [안전 정책](#안전-정책) · [설치와 관리](#설치와-관리) · [설정](#설정) · [문제 해결](#문제-해결)

---

## 빠른 시작

macOS 또는 Linux에 Chrome이 있어야 합니다.

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/web-pilot/main/scripts/install.sh | bash
```

아래는 가상의 할 일 관리 앱에 로그인하는 예입니다.

```bash
webpilot capture --url "http://localhost:8700/"            # 1. 페이지를 열고 읽기
webpilot find --label "Email" --fill "ada@acme.com"        # 2. 라벨로 찾아 입력
webpilot find --label "Password" --fill "s3cret"
webpilot find --role button --text "Sign in" --click       # 3. 버튼을 찾아 클릭
webpilot capture                                           # 4. 결과 확인
```

1번 명령의 출력입니다.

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

| 표기 | 의미 |
|---|---|
| `[4]` | 요소 번호. 같은 출력의 `Snapshot` ID와 함께 씁니다. |
| `"Sign in"` | 화면에 보이는 이름 또는 플레이스홀더 |
| `@form` | 요소가 속한 영역(navigation, main, form 등) |
| 맨 앞의 `*` | 직전 캡처 이후 새로 생긴 요소 |
| `[transparent]` | 마우스를 올려야 보이는 요소. 그대로 누를 수 있습니다. |
| `row="#1002 …"` | 똑같이 읽히는 요소가 여럿일 때, 그 요소가 있는 행의 내용 |
| `not shown` · `clipped` · `shortened` · `not listed` | 목록에서 빠진 내용이 있다는 안내 |

### 읽고, 동작하고, 확인하기

```mermaid
flowchart LR
    A["1. 읽기<br/>capture · find<br/>번호와 ID를 얻음"] --> B["2. 동작<br/>action · find --click<br/>번호와 ID를 넘김"]
    B --> C["3. 확인<br/>--capture · wait<br/>새 번호와 ID를 얻음"]
    C --> B
```

번호로 동작하고 결과까지 한 번에 보려면 이렇게 씁니다.

```bash
webpilot action click 4 --snapshot-id ID --capture
```

- **ID는 항상 최신 것을 씁니다.** `capture`와 `find`는 실행할 때마다 새 ID를 만듭니다. `StaleSnapshot`이 나오면 페이지가 바뀐 것이니 다시 읽으세요.
- **ID가 업무 대상까지 보증하지는 않습니다.** 결제나 삭제 전에는 버튼 주변의 내용도 확인하세요.
- **`Capture failed (the action itself succeeded)`가 나오면 동작을 반복하지 마세요.** 동작은 이미 끝났으니 `capture`로 결과만 확인합니다.
- **확인 창과 입력 창은 기본적으로 취소하고 결과에 알립니다.** 승인하려면 그 동작에 `--accept-dialogs`를 붙입니다. 브라우저 모드의 "사이트에서 나가시겠습니까?"는 Chrome이 사용자에게 직접 묻습니다.

---

## 모드 선택

```mermaid
flowchart LR
    Q1{"내 로그인 상태가<br/>필요한가요?"}
    Q1 -- "예" --> B["--browser<br/>평소 쓰는 Chrome"]
    Q1 -- "아니요" --> Q2{"쿠키와 저장소를<br/>나눠야 하나요?"}
    Q2 -- "아니요" --> H["기본값<br/>헤드리스 Chrome"]
    Q2 -- "예" --> C["--context 이름<br/>격리된 헤드리스"]
```

| | 헤드리스 (기본) | 브라우저 (`--browser`) |
|---|---|---|
| 대상 | WebPilot 전용 Chrome과 프로필 | 평소 쓰는, 로그인된 Chrome |
| 준비 | 없음 | `webpilot setup` 후 확장 로드 |
| 여러 에이전트 | `--context`로 최대 16개까지 격리. 1시간 쓰지 않으면 정리 | `--tab ID`로 각자 자기 탭에서 작업 |
| 작업 탭 | 전용 탭 | URL을 열면 새 탭. 읽기 명령은 보고 있는 탭을 빌리고, 그 밖의 명령은 탭이 정해질 때까지 거절 |
| 다운로드 | 파일로 저장하고 결과에 보고 | Chrome 설정을 따르며 보고하지 않음 |

**브라우저 모드 준비**

1. `webpilot setup`을 실행합니다.
2. `chrome://extensions`에서 개발자 모드를 켜고, **압축해제된 확장 프로그램 로드**로 안내된 폴더를 선택합니다.
3. `webpilot status --browser`로 연결을 확인합니다.

확장이 설치된 브라우저나 프로필이 여럿이면, 먼저 연결된 쪽을 종료할 때까지 사용합니다.

**자기 탭에서 작업하기**

명령은 고정된 탭 하나에서 실행되고, 이 탭은 같은 Chrome을 쓰는 모두가 공유합니다. 다른 사람이나 에이전트와 함께 쓸 때는 탭을 새로 열고 명령마다 그 탭을 지정하세요.

```bash
webpilot tab new "https://example.com" --browser           # 탭 ID를 출력
webpilot capture --tab ID --browser
webpilot action click 4 --snapshot-id ID --tab ID --browser
```

고정된 탭은 그대로 두고, 지정한 탭을 화면 앞으로 가져오지도 않습니다.

---

## 명령어

| 하려는 일 | 명령 |
|---|---|
| 페이지 읽기 | `capture --include dom` · `text` · `screenshot` · `pdf` · `accessibility` |
| 스크린샷 옵션 | `capture --include screenshot`에 `--full-page`, `--selector CSS`(그 요소만) 또는 `--annotate`(번호 표시) |
| 저장할 파일 지정 | `capture --include screenshot --output 경로` (`pdf`, `accessibility`도 가능) |
| 요소 찾기 | `find --role` · `--text` · `--label` · `--placeholder` · `--tag` |
| 찾아서 바로 동작 | `find … --click` · `--fill 값` (정확히 하나만 일치할 때). `--capture`를 붙이면 결과까지 읽음 |
| 번호로 동작 | `action click` · `type` · `select` · `upload` · `hover` · `focus` · `drag` · `scroll-to` |
| 키 입력, 스크롤 | `action key-press Enter` · `action scroll` |
| 이동 | `action navigate URL` · `back` · `forward` · `reload` |
| 기다리기 | `wait selector` · `text` · `navigation` · `idle` |
| 탭, 프레임 | `tab` (`switch` · `new` · `close` · `find`), `frame` (`switch` · `url` · `find` · `main`) |
| DOM, JavaScript | `dom get-text` · `dom set-text` 등 · `eval "JS"` |
| 콘솔, 네트워크 관찰 | `console start` → `console read` · `network start` → `network read` |
| 로그인 상태 다루기 | `cookie` · `session export` · `session import` · `fetch URL` |
| 기기 에뮬레이션, 화면 기록, 성능 측정 | `device preset iphone-15` · `record` · `profile` (헤드리스 전용) |
| 전후 비교 | `diff --dom 이전 이후` · `diff --screenshot 이전 이후` |
| 세션 관리 | `status` · `context list` · `context close` · `quit` |

- 옵션은 `webpilot <명령> --help`에 있습니다.
- 결과는 stdout으로, 오류는 stderr로 나옵니다. `fetch`의 HTTP 상태처럼 값에 딸린 안내도 stderr로 나오므로 값만 파이프로 넘길 수 있습니다. `--json`을 붙이면 결과와 오류가 모두 JSON으로 stdout에 나옵니다.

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
<summary><b>콘솔과 네트워크 기록의 한계</b></summary>

- `start` 이후의 활동만 기록합니다. 로드 과정까지 보려면 헤드리스에서 `start` 후 `action reload`를 실행하세요.
- 콘솔은 `console.*` 호출과 처리되지 않은 예외·rejection을, 네트워크는 `fetch`와 XHR을 기록합니다. 이미지나 스크립트의 로드 실패는 기록하지 않습니다.
- JSON의 `covers_load: false`는 로드 시점 기록이 없다는 뜻이고, `truncated: true`는 오래된 항목이 지워졌다는 뜻입니다.
- 기록은 페이지 안에 있어 페이지가 조작할 수 있습니다. 증거로 쓰지 마세요.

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
- 동작 툴은 화면에 보이는 요소와 새로 생긴 요소를 함께 돌려줍니다. 필요 없으면 `capture: false`를 넘기세요.
- **여러 에이전트가 같은 Chrome을 쓸 때**는 서버가 하나든 여럿이든 각자 `browser_tabs`로 새 탭을 열고 그 ID를 `tab` 인자로 넘기세요. 쿠키까지 나누려면 서버마다 다른 `--context`를 줍니다.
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

먼저 `webpilot status`로 연결을 확인하고, `-v`로 자세한 로그를 봅니다.

| 증상 | 해결 |
|---|---|
| Chrome을 찾지 못함 | `WEBPILOT_CHROME`에 실행 파일의 절대 경로 지정 |
| 컨테이너나 CI에서 Chrome이 안 뜸 | `WEBPILOT_CHROME_NO_SANDBOX=1` (샌드박스가 약해지므로 필요할 때만) |
| `StaleSnapshot` | `capture`나 `find`로 다시 읽고 새 ID 사용 |
| 페이지를 여는 데 15초가 넘게 걸림 | `action navigate`, `tab new`, `capture --url`에 `--timeout 초` |
| `NoPinnedTab` (브라우저 모드) | `capture`로 보고 있는 탭을 빌리거나 URL 열기 |
| `VersionMismatch` | `webpilot setup extension` 실행 후 확장 새로고침 |
| `OutcomeUnknown` | 이미 실행됐을 수 있으니 재시도 전에 `capture`로 확인 |
| 브라우저 모드가 다른 브라우저나 프로필에서 동작 | 먼저 연결된 쪽입니다. 그 브라우저를 종료하거나 그쪽 확장을 끄기 |
| 브라우저 모드 실패 원인이 안 보임 | 아래 `host.log` 확인 |

```bash
tail -f ~/Library/Caches/webpilot/logs/host.log        # macOS
tail -f "$XDG_RUNTIME_DIR/webpilot/logs/host.log"      # Linux (없으면 ~/.cache/webpilot/logs/)
```

이미 끝난 세션의 기록은 옆의 `host.log.1`에 있을 수 있습니다.

<details>
<summary><b>종료 코드</b></summary>

| 코드 | 의미 |
|---|---|
| `0` | 성공 |
| `1` | 일반 오류, 세션 오류, 다른 프로세스가 쓰는 컨텍스트(`ContextInUse`) |
| `2` | 잘못된 CLI 사용법 |
| `3` | 연결 문제: `ConnectionLost` · `BridgeUnavailable` · `VersionMismatch` |
| `4` | 대상 없음: `ElementNotFound` · `StaleSnapshot` · `SelectorNotFound` · `TabNotFound` · `NoPinnedTab` · `ContextNotFound` · `CookieNotFound` · `FrameNotFound` |
| `5` | 시간 초과: `Timeout` · `TabUnresponsive` |
| `6` | 정책 차단: `PolicyDenied` |
| `7` | 잘못된 입력: `InvalidArgument` |
| `8` | 페이지 이동 실패: `NavigationFailed` · `NoPage` |
| `9` | 결과를 알 수 없음: `OutcomeUnknown` |

`--json`에서는 `error.code`로 구분할 수 있습니다.

</details>

---

[이슈](https://github.com/junyeong-ai/web-pilot/issues) · [변경 기록](CHANGELOG.md) · [보안](.github/SECURITY.md) · [개발 가이드](CLAUDE.md)
