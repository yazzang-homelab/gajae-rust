# 01. CLI 동작 계약 (gajae-code 0.20.0)

- 대상 소스 루트: `/root/tmp/gjc-native/upstream` (이하 `packages/coding-agent/src`는 `CA/`로 줄여 쓴다. 근거 표기는 `CA/경로:줄`).
- 판단 표기: **[O]** observed(소스에서 직접 확인), **[I]** inferred(추정), **[U]** unknown.
- 바이너리 이름 `gjc`(`packages/utils/src/cli-metadata.ts:16`), 버전 `0.20.0`(`packages/utils/package.json:4`), 최소 Bun `>=1.4.0`(`packages/utils/package.json:43`, `cli-metadata.ts:22`에서 숫자·점 외 문자 제거 → `1.4.0`). 추가 bin `가재씨`는 `bin/gajaessi.js`로 `gjc`와 동일한 `runCli(process.argv.slice(2))` 호출(`packages/coding-agent/package.json:27-30`, `packages/coding-agent/bin/gajaessi.js:1-4`) [O].

---

## 1. CLI 플래그 전체 (`CA/cli/args.ts`, `CA/cli/root-flags.ts`)

### 1.1 파서 전반 규칙 [O]

파서는 `node:util parseArgs`가 아니라 직접 작성한 순차 파서 `parseArgs(args, authority)`(`CA/cli/args.ts:138`)다. 규칙은 다음과 같다.

1. 입력 배열을 복사한 뒤 왼쪽→오른쪽으로 순회한다(`args.ts:139,148`).
2. **시작 로그인 명령**: 토큰이 `/login` 또는 `login`이고 뒤에 인자가 0개 또는 "`-`로 시작하지 않는 1개"뿐이면 `authBootstrap = true`, `messages`에 `[/login, ...나머지].join(" ")`(`login`은 `/login`으로 정규화)을 넣고 **파싱 종료**(`args.ts:112-117,152-157`).
3. **시작 슬래시 명령**: 토큰이 `/provider`, `/provider:*`, `/provicer`(오탈자 허용), `/provicer:*`이면 그 위치부터 끝까지를 공백 join 한 문자열 하나를 `messages`에 넣고 종료(`args.ts:103-110,158-161`).
4. `--` 이후: 각 토큰이 `@`로 시작하면 `fileArgs`(앞 `@` 제거), 아니면 `messages`. 그 후 종료(`args.ts:162-168`).
5. `--flag=value`: `--`로 시작하고 `=`를 포함하면 첫 `=` 기준으로 분리, 값은 다음 위치에 splice되어 일반 경로로 소비된다. 이때 `hasInlineValue = true`(`args.ts:170-178`). 단일 대시 플래그(`-p`, `-c` …)는 `=` 분리 대상이 아니다.
6. 알려진 루트 플래그 토큰 집합(`isKnownRootFlagToken`): `LAUNCH_PARSE_FLAGS`의 모든 `--name`과 `char` 별칭 `-x`, 내부 토큰 `--help -h --version -v --session --provider-session-id`, 외부 파싱 토큰 `--acp-terminal-auth`, `--worktree`, `-w`, `-w=…`, **`-w`로 시작하는 모든 토큰**(`args.ts:18-38`). 알려지지 않은 `-`/`--` 토큰은 `unknownFlags.set(token, true)`에 넣고(값 인라인이면 `i++`로 건너뜀) 계속한다(`args.ts:179-183`).
7. `@`로 시작하는 토큰 → `fileArgs.push(slice(1))`(`args.ts:386-387`). `-`로 시작하지 않는 토큰 → `messages.push`. 나머지(알려졌지만 분기에 없는 토큰) 중 외부 파싱 토큰이 아니면 `Root option is declared but not parsed: <arg>` (`args.ts:388-390`).
8. `parseArgs(…, authority="local")`이면 파싱 끝에 `assertLocalLaunchArgs`를 호출한다(`args.ts:412-414`). `launch` 커맨드는 `"deferred"`로 파싱한 뒤 `mode !== "acp"`일 때만 직접 호출한다(`CA/commands/launch.ts:151-153,176-177`).
9. `--cwd`, `--plugin-dir`, `--hook`(local), `--extension`(local) 등은 `Args` 타입에는 필드가 있으나 파서가 `--cwd`/`--plugin-dir`을 파싱하지 않는다 → 알려지지 않은 플래그로 `Unknown option: --cwd`가 된다(`args.ts:45,89`에 필드 존재, 파싱 분기 없음; `root-flags.ts`에도 없음) [O].

값 소비 보조 함수:
- `takeFlagValue(args, i, flag, allowDashPrefixed=false)`: 다음 토큰이 없거나(빈 문자열 포함) `-`로 시작하면(허용 플래그 제외) `CliParseError("<flag> requires a value")`(`args.ts:119-126`).
- `takePromptValue`: `--system-prompt`/`--append-system-prompt` 전용. 인라인(`=`) 값이면 `-` 시작 허용, 분리 값이면 값이 정확히 `-` 이거나 `"- "`로 시작할 때만 허용(`args.ts:128-136`).

오류 종류: 모두 `CliParseError`(`CA`가 아닌 `packages/utils/src/cli.ts:80-85`). `launch` 실행 중 던져지면 상위 `run()`이 `stderr`에 `"<메시지>\n\n"` + `renderCommandHelp(bin,"launch",Cmd)` 출력 후 `process.exitCode = 2`(`packages/utils/src/cli.ts:491-500`) [O].

### 1.2 플래그 표 (출처: `args.ts` 분기 + `root-flags.ts` 설명문)

`root-flags.ts`의 `ROOT_LAUNCH_FLAGS`(`root-flags.ts:11-84`)가 도움말/완성용 공개 목록이며 설명문 원문이 거기 있다. "기본값"은 파서 기본(미지정 시 `undefined`/false)이며 런타임 기본은 별도 표기.

| 플래그 | 별칭 | 값 형식 | 파서 동작 / 오류 원문 | 근거 |
|---|---|---|---|---|
| `--model` | – | 문자열 | `takeFlagValue`. 설명: `Model to use (fuzzy match: "opus", "gpt-5.2", or "openai/gpt-5.2")` | args.ts:228; root-flags.ts:12 |
| `--plan` | – | 문자열 | 설명 `Plan model for architectural planning (or GJC_PLAN_MODEL env)`. 우선순위 `--plan` > `GJC_PLAN_MODEL` > `PI_PLAN_MODEL` | args.ts:230,432-434 |
| `--mpreset` | – | 문자열 | 모델 프로필 프리셋 이름 | args.ts:232 |
| `--default` | – | 불리언 | `--mpreset` 없이 쓰면 `--default requires --mpreset <name>` | args.ts:234,397-399 |
| `--provider` | – | 문자열 | legacy. `--model`과 결합해 사용 | args.ts:226 |
| `--api-key` | – | 문자열 | 값이 `-`로 시작하면 `--api-key requires a value` | args.ts:236 |
| `--credential` | – | 선택자 | 값 없음/`-`시작: `--credential requires <selector>` | args.ts:238-243 |
| `--prefer-credential` | – | 선택자 | `--prefer-credential requires <selector>` | args.ts:244-249 |
| `--system-prompt` | – | 문자열(파일경로 또는 텍스트) | `takePromptValue` | args.ts:250-251 |
| `--append-system-prompt` | – | 문자열 | `takePromptValue` | args.ts:252-253 |
| `--clipboard-transport` | – | `auto\|native\|osc52\|ssh` | 값 없음: `--clipboard-transport requires <auto\|native\|osc52\|ssh>`; 잘못된 값: `invalid --clipboard-transport value: <v> (expected auto, native, osc52, or ssh)` | args.ts:254-264 |
| `--clipboard-ssh-host` | – | 호스트 별칭 | 없음: `--clipboard-ssh-host requires <alias>`; 정규식 `^[A-Za-z0-9][A-Za-z0-9._-]*$` 불일치: `invalid --clipboard-ssh-host value: <JSON.stringify(v)> (must be a bare host alias — no whitespace, control characters, or leading dash)` | args.ts:265-275 |
| `--mcp-config` | – | 절대 경로 | 2번째 지정: `--mcp-config can only be specified once`; `--no-mcp`와 동시: `--no-mcp and --mcp-config are mutually exclusive`; 값 없음/`-`시작/상대경로: `--mcp-config requires <absolute-path>` | args.ts:276-287 |
| `--no-mcp` | – | 불리언 | 기존 mcpConfig와 충돌 시 위와 같은 `mutually exclusive` 오류 | args.ts:288-292 |
| `--provider-session-id` | – | 문자열 | 내부 토큰(공개 목록에 없음) | args.ts:24,293-294 |
| `--no-session` | – | 불리언 | 세션 저장 안 함(인메모리) | args.ts:295-296 |
| `--session-dir` | – | 경로 | 세션 저장/조회 디렉터리 override | args.ts:297-298 |
| `--models` | – | 쉼표 구분 | `split(",").map(trim)` (빈 항목 필터 없음) | args.ts:299-302 |
| `--no-tools` | – | 불리언 | 모든 내장 도구 비활성 | args.ts:303 |
| `--no-lsp` | – | 불리언 | LSP 도구·포맷·진단 비활성 | args.ts:305 |
| `--no-pty` | – | 불리언 | `GJC_NO_PTY=1`, `PI_NO_PTY=1`을 env에 설정 | args.ts:307; main.ts:2070-2073 |
| `--tmux` | – | 불리언 | tmux 안에서 인터랙티브 시작(§3.6) | args.ts:309 |
| `--extension` | `-e` | 문자열, 반복 | 숨김(소비자 플래그). 로컬 시작에서는 `Unknown option: --extension` | args.ts:311-314; root-flags.ts:96,108 |
| `--hook` | – | 문자열, 반복 | 숨김. 로컬에서 `Unknown option: --hook` | args.ts:315-318 |
| `--no-extensions` | – | 불리언 | 숨김, ACP 전용 | args.ts:319-321 |
| `--no-skills` | – | 불리언 | 숨김, ACP·local 둘 다 소유 → 로컬에서도 허용(동작: `Args.noSkills`; “arbitrary skill discovery is always disabled”) | args.ts:322-324; root-flags.ts:110 |
| `--skills` | – | 쉼표 구분 | 숨김, ACP 전용. `split(",").map(trim).filter(Boolean)` | args.ts:325-330 |
| `--tools` | – | 쉼표 구분 | 소문자화·trim·빈값 제거. `BUILTIN_TOOLS`에 없는 이름은 오류 아님: `logger.warn("Unknown tool passed to --tools", {tool, validTools})`, 목록에서 제외. 결과가 빈 배열이어도 `result.tools = []` | args.ts:331-348 |
| `--thinking` | – | `off\|minimal\|low\|medium\|high\|xhigh\|max` | 2번째: `--thinking can only be specified once`; 값 없음/`-`시작: `--thinking requires <level> (off, minimal, low, medium, high, xhigh, max)`; 무효·`inherit`: `Invalid --thinking level "<raw>". Expected one of: off, minimal, low, medium, high, xhigh, max` | args.ts:349-368; root-flags.ts:7; packages/ai/src/model-thinking.ts:27-34 |
| `--print` | `-p` | 불리언 | 비대화형 처리 후 종료(§3,§4) | args.ts:369-370; root-flags.ts:45 |
| `--mode` | – | `text\|json\|acp` | 값 없음/`-`시작: `--mode requires a value`; `rpc`/`rpc-ui`/`bridge`: `--mode <m> was removed; external control now uses the Gajae-Code SDK (docs/sdk.md)`; 기타: `invalid --mode value: <m> (expected text, json, or acp)` | args.ts:202-215 |
| `--continue` | `-c` | 불리언 | 직전 세션 계속 | args.ts:216-217 |
| `--resume` | `-r`, `--session` | 선택값(옵션) | 다음 토큰이 존재하고 `-`로 시작하지 않으면 그것이 값(문자열), 아니면 `true`(피커). `--session`/`-r`도 동일 | args.ts:218-224 |
| `--fork` | – | 세션 ID 접두사/경로 | `takeFlagValue` | args.ts:225-226 |
| `--export` | – | 세션 파일 경로 | `takeFlagValue`. 첫 번째 위치 인자가 출력 경로 | args.ts:371-372; main.ts:2257-2269 |
| `--no-rules` | – | 불리언 | rules 탐색/로딩 비활성 | args.ts:373-374 |
| `--no-title` | – | 불리언 | `GJC_NO_TITLE=1`, `PI_NO_TITLE=1` 설정(`--mode acp`도 동일) | args.ts:375-376; main.ts:2074-2077 |
| `--list-models` | – | 선택값 | 다음 토큰이 있고 `-`/`@`로 시작하지 않으면 검색 패턴(문자열), 아니면 `true` | args.ts:377-384 |
| `--allow-home` | – | 불리언 | `~`에서 시작해도 임시 디렉터리로 자동 이동하지 않음 | args.ts:200-201; main.ts:1521-1523 |
| `--master` | – | 불리언 | 인터랙티브 마스터 세션. `--scope` 미지정 시 `masterScope="repo"` | args.ts:186-187,396 |
| `--scope` | – | `repo\|pwd\|global` | 무효: `invalid --scope value (expected repo, pwd, or global)`; 서로 다른 값 중복: `--scope cannot be specified with conflicting values`; `--master` 없이: `--scope requires --master` | args.ts:188-199,393-395 |
| `--worktree` | `-w` | 선택값(브랜치명) | `args.ts`는 무시(외부 파싱 토큰). `launch.ts`가 `parseLaunchWorktreeMode`로 먼저 추출(§3.5) | args.ts:26-34; launch-worktree.ts:559-591 |
| `--help` | `-h` | 불리언 | `help = true` | args.ts:185-186 |
| `--version` | `-v` | 불리언 | `version = true` | args.ts:187-188 |
| `--acp-terminal-auth` | – | 불리언 | 외부 처리(§3.4) | args.ts:26-27; acp/terminal-auth.ts:1-37 |

상호 배타/교차 검증 총정리 (모두 `CliParseError`, 종료코드 2):
- `--credential` + `--prefer-credential`: `--credential and --prefer-credential cannot be used together` (args.ts:400-402)
- `--api-key` + `--prefer-credential`: `--api-key and --prefer-credential cannot be used together` (args.ts:403-405)
- `--mcp-config` + (`--list-models` 또는 `--export`): `--mcp-config is only supported in standalone interactive, tmux, print, text, or json modes.` (args.ts:406-410)
- (이 파서가 잡지 않는) `--api-key` + `--credential`은 `runRootCommand`에서 `process.stderr`에 빨간색(chalk)으로 `--api-key and --credential cannot be used together` 출력 후 `process.exit(1)`(main.ts:2390-2393) [O].

런타임에서 추가로 거부되는 조합(파서 밖) [O]:
- `--master`와 (`--print` | `--mode` | `--export` | `--list-models` | `--no-session`): `Error("--master requires an interactive durable TUI launch")` (`CA/master-mode/context.ts:27-38`)
- `--master`인데 비대화형/auto-print/nonInteractiveError: `Error("--master requires an interactive TTY launch")` (`context.ts:40-50`; 호출 main.ts:2314-2325, 이 경우 stderr 빨간 메시지 + `exitCode=1`)
- `--fork` + `--no-session`: `Error("--fork requires session persistence")` (main.ts:1394-1397)
- `--resume`(값 없음) + (`--continue`|`--fork`|`--no-session`): stderr `--resume without a session cannot be combined with --continue, --fork, or --no-session.` exitCode 1 (main.ts:913-914,995-997,2122-2127)
- `--resume`(값 없음)이 인터랙티브 TTY가 아닐 때: stderr `--resume requires an interactive terminal; use --resume <id>.` exitCode 1 (main.ts:915,2128-2132)
- `--clipboard-transport ssh`인데 `clipboard.sshHost` 설정도 없음: stderr(빨강) `Error: --clipboard-transport ssh requires --clipboard-ssh-host <alias> (or clipboard.sshHost in config)` 후 `exit(1)` (main.ts:2360-2365)
- `--api-key`인데 모델 미지정(`sessionOptions.model`/`modelPattern` 둘 다 없음): `--api-key requires a model to be specified via --model, --provider/--model, or --models` `exit(1)` (main.ts:2609-2615)
- ACP 모드에서 허용되지 않는 플래그: `Unsupported under SDK-backed ACP: <목록>. Use ACP session configuration or SDK controls after session creation.` (main.ts:275-316; 목록 항목 원문은 `--allow-home --default --api-key --append-system-prompt --credential --prefer-credential --continue --cwd @file --fork --hook "initial prompt" --models --mcp-config --no-mcp --no-lsp --no-pty --no-rules --no-session --no-skills --no-title --no-tools --plugin-dir --print --provider --provider-session-id --resume --session-dir --skills --plan --system-prompt --tmux --tools --extension "unknown flags: …"`)
- ACP에서 `--model`이 표준 모델 ID로 해석되지 않으면: `Unsupported under SDK-backed ACP: --model could not be resolved to a canonical model ID. Use session/set_config_option after session creation.` (main.ts:317-321)

### 1.3 `--help` 출력에서의 플래그 렌더링 [O]
`renderCommandBody`(`packages/utils/src/cli.ts:333-386`) 형식: 각 플래그 줄은 `  ` + (`-x, ` 또는 4칸 공백) + `--name` + (boolean이면 없음 / `optionalValue`면 `[=<value>]` / 그 외 `=<value>`) 를 가장 긴 왼쪽 열 폭+2로 `padEnd` 후 설명을 붙인다. 순서는 `ROOT_LAUNCH_FLAGS` 객체 삽입 순서(`root-flags.ts:11-84`)이며 `worktree`는 `-w, --worktree[=<value>]`, `resume`은 `-r, --resume[=<value>]`, `list-models`는 `    --list-models[=<value>]`.

---

## 2. 서브커맨드 전체 (`CA/cli-main.ts:37-76`, `CA/cli-commands.ts:12-14`, `CA/commands/*.ts`)

### 2.1 두 개의 레지스트리 [O]
- `cli-commands.ts`의 `commands`(공유 배열)는 **공개 패밀리 `sdk`, `daemon` 두 개만** 담는다(`cli-commands.ts:12-14`). `cli-ordinary.ts`가 이 둘을 `dispatchPublicFamily`로 먼저 처리한다(§7).
- `cli-main.ts:37-76`의 `commands`가 전체 레지스트리(37개 엔트리, `launch` 포함). `isSubcommand(first)`는 `first`가 비어있지 않고 `-`/`@`로 시작하지 않으며 이름 또는 별칭이 일치할 때만 true(`cli-main.ts:337-340`).
- `CA/commands/`에 있으나 레지스트리에 **등록되지 않은** 파일: `agents.ts`, `commit.ts`, `ssh.ts`, `worktree.ts`(`cli-main.ts:37-76`에 `name:` 없음). 즉 `gjc agents|commit|ssh|worktree`는 `launch`의 프롬프트 메시지로 해석된다 [O](등록부 부재로부터의 결론; 실행 검증은 하지 않음 → [I]).

### 2.2 서브커맨드 표 (등록 순서)

| 이름(별칭) | 한 줄 목적 (`static description`) | 구현 파일 |
|---|---|---|
| `doctor` | Diagnose bootstrap, configuration, installation, plugins, and services | `commands/doctor.ts:5` → `cli/doctor-cli.ts` |
| `codex-native-hook` | Run GJC native UserPromptSubmit/Stop skill-state hook | `commands/codex-native-hook.ts:5` |
| `state` | Read or update current-session GJC workflow state receipts under .gjc/_session-{sessionid}/state | `commands/state.ts:5-6` |
| `setup` | Install GJC defaults or optional feature dependencies | `commands/setup.ts:22` → `cli/setup-cli.ts` |
| `acp` | Run Gajae Code as an ACP (Agent Client Protocol) server over stdio | `commands/acp.ts:13` |
| `auth-broker` | Manage the gjc auth-broker (credential vault) | `commands/auth-broker.ts:14` → `cli/auth-broker-cli.ts` |
| `auth-gateway` | Run an auth-gateway forward proxy backed by the configured broker | `commands/auth-gateway.ts:14` → `cli/auth-gateway-cli.ts` |
| `skills` | Inspect bundled GJC workflow skills and discover custom filesystem skills | `commands/skills.ts:10` → `cli/skills-cli.ts` |
| `session` | List, inspect, attach, and remove tagged GJC-managed tmux sessions | `commands/session.ts:48` |
| `accounts` | List, check, pin, prefer, and remove stored OAuth accounts | `commands/accounts.ts:11` → `cli/accounts-cli.ts` |
| `harness` | Operate coding harnesses (v1: gajae-code) as a session/evidence/recovery/PR control plane | `commands/harness.ts:655` |
| `coordinator` | Inspect GJC coordinator MCP bridge contracts | `commands/coordinator.ts:76` |
| `ultragoal` | Run native GJC Ultragoal workflow commands | `commands/ultragoal.ts:15` |
| `gc` | Garbage-collect stale GJC session/PID records (dry-run by default) | `commands/gc.ts:21` |
| `crash` | Inspect crash signatures and file an assisted bug report | `commands/crash.ts:12` → `cli/crash-cli.ts` |
| `autoresearch` | Run native GJC Autoresearch workflow commands | `commands/autoresearch.ts:6` |
| `ralplan` | Run native GJC RALPLAN consensus planning workflow | `commands/ralplan.ts:25` |
| `config` | Manage configuration settings | `commands/config.ts:11` → `cli/config-cli.ts` |
| `stats` | View usage statistics | `commands/stats.ts:8` → `cli/stats-cli.ts` |
| `notify` | Configure Telegram, Discord, or Slack notifications | `commands/notify.ts:26` → `cli/notify-cli.ts` |
| `sdk` | (공개 레지스트리 소유) Discover SDK transports, sessions, search, spawn and advisory guides. | `commands/sdk.ts:1692`; 문법 `cli/public-command-registry.ts:217-` |
| `daemon` | Manage Telegram, Discord and Slack background daemons, not the SDK broker. | `commands/daemon.ts:24` → `cli/daemon-cli.ts`; `cli/public-command-registry.ts:508` |
| `web-search` (`q`) | Test web search providers | `commands/web-search.ts:29-31` → `cli/web-search-cli.ts` |
| `local-provider` | Diagnose configured local OpenAI-compatible providers | `commands/local-provider.ts:15` → `cli/local-provider-smoke.ts` |
| `model-presets` | Manage the signed model preset registry | `commands/model-presets.ts:5` → `cli/model-presets-cli.ts` |
| `mcp-serve` | Serve GJC MCP compatibility bridges | `commands/mcp-serve.ts:98` |
| `mcp` | Register MCP servers that ordinary standalone sessions load at startup | `commands/mcp.ts:10` → `cli/mcp-cli.ts` |
| `contribute-pr` (`contribution-prep`) | Dump redacted context and prepare a fresh contribute-pr worker prompt | `commands/contribution-prep.ts:8` |
| `deep-interview` | Run native GJC deep-interview workflow. (+ 여러 줄 설명) | `commands/deep-interview.ts:6` |
| `migrate` | Import MCP servers, skills, slash commands, and instructions from other coding agents | `commands/migrate.ts:8` → `cli/migrate-cli.ts` |
| `update` | Check for and install updates | `commands/update.ts:31` → `cli/update-cli.ts` |
| `read` | Show what the read tool will return for a path or URL | `commands/read.ts:9` → `cli/read-cli.ts` |
| `customize` | Inspect discovered customizations (MCP, skills, hooks, tools, extensions, commands, plugins) | `commands/customize.ts:15` → `cli/customize-doctor.ts` |
| `plugin` | Manage plugins (install, uninstall, list, etc.) | `commands/plugin.ts:24` → `cli/plugin-cli.ts` |
| `completion` | Generate shell completion specs | `commands/completion.ts:39` → `cli/completion-cli.ts` |
| `launch` (숨김 기본 커맨드) | Red-claw AI coding assistant | `commands/launch.ts:117-193` |
| `quick-lane` | Classify a task into the quick lane (bounded, direct execution) or the deep path (planning/interview) | `commands/quick-lane.ts:14-15`; 인자 `action`은 `classify`만 허용(`quick-lane.ts:17-18`) |

(근거 목록: `cli-main.ts:37-76` 이름/별칭; 설명은 각 파일 `static description` 줄. `contribute-pr` 별칭 `contribution-prep`: `cli-main.ts:62-66`; `web-search` 별칭 `q`: `cli-main.ts:56`.)

### 2.3 `models` 별칭 (서브커맨드 아님, 라우팅) [O]
`routeModelsAlias`(`cli-main.ts:388-399`):
- `gjc models presets …` → `["model-presets", ...rest]`
- `gjc models` → `["launch","--list-models"]`
- 나머지가 모두 `-`/`@`로 시작하지 않는 토큰들 → `["launch","--list-models", rest.join(" ")]`
- 그 외(플래그 섞임) → `["launch","--list-models", ...rest]`
이유 주석: `gjc models`가 프롬프트로 해석되어 중첩 에이전트가 무한 재귀 실행되는 문제(#3857) 방지(`cli-main.ts:379-387`).
기타 라우팅: `gjc coordinator-mcp …` → `["mcp-serve","coordinator",…]`(`cli-main.ts:374-377`), `gjc resume`(인자 정확히 1개) → `["--resume"]`(`cli-main.ts:369-372`).

### 2.4 숨김 내부 진입점 (사용자 문서 외) [O]
`cli-ordinary.ts:79-174`, `cli-main.ts:417-505`:
- `--internal-managed-owner-supervisor`, `--internal-tmux-owner-isolation`, `internal memory-guard-native-smoke --json`, `internal broker-hop`, `sdk stderr-drain-internal`, `--supports-macos-community-app`(stdout `macos-community-app-offer\n`), `--internal-macos-community-app-offer`, `--internal-doctor-worker`, `--internal-doctor-probe native|projection`, `--smoke-test`(stdout 끝에 `smoke-test: ok\n`), `--fixture <id>`(없으면 stderr `gjc --fixture requires a fixture id`, exitCode 1), `notify daemon-internal`, `daemon discord-internal|slack-internal`.
- bash 쉘 워커 3종(`BASH_SHELL_WORKER_ARG` 등, 인자가 정확히 1개)(`cli-ordinary.ts:80-97`).
- 재구현 시 이들은 후순위; 상세 프로토콜 [U].

### 2.5 `sdk`/`daemon` 공개 패밀리 요약 [O]
`PUBLIC_COMMANDS`(`cli/public-command-registry.ts:216-554`) 경로: `sdk`, `sdk serve`, `sdk broker`, `sdk broker run`, `sdk broker attest-spawn-anchors`, `sdk search`, `sdk spawn`, `sdk session`, `sdk session {list,inspect,send,status,tail,retire,raw}`, `sdk session raw {control,query,global}`, `sdk guides {refresh,list,show,status,trust}`, `daemon`(기본 자식 `status`), `daemon <action>`. 경계 플래그: `--help/-h`, `--json`, `--help-section`(기본 `overview`; 선택지 `overview|usage|children|arguments|options|examples|recovery`), `--help-page`(기본 `1`), `--help-revision`(SHA256)(`public-command-registry.ts:5-13,107-129`). 도움말은 JSON 문서 `{"schema":"gjc.command-help","version":1,"ok":true,"command":[…],"canonicalCommand":[…],"revision":"<sha256>","section":"…","page":1,"sections":[…],"entries":[…],"sectionComplete":bool,"documentComplete":bool,"next":{section,page,executable:"gjc",argv:[…]}|null}`(`public-command-help.ts:66-80,286-306`), 최대 `PUBLIC_HELP_MAX_BYTES = 8192`, 항목이 크면 1024바이트 base64 조각(`public-command-help.ts:9-10,323-338`). 실패 종료코드 1|2(`public-command-errors.ts:71,169`, usage 오류=2). 전체 문법은 SDK 영역 문서 소관이며 여기선 [U].

---

## 3. 실행 모드 분기

### 3.1 전체 진입 순서 (argv → 모드) [O]
1. `bin/gjc.js`는 `cli.ts`의 `runCli(process.argv.slice(2))` 호출(`packages/coding-agent/bin/gajaessi.js:1-4` 동일 형태). `cli.ts`는 정적 import가 순수 메타데이터뿐인 “inert” 진입(`cli.ts:3-12`).
2. `Bun.semver.order(Bun.version, MIN_BUN_VERSION) < 0`이면 `formatBunRuntimeError(...)`를 stderr에 쓰고 `process.exit(1)`(`cli.ts:19-24`). `process.title = "gjc"`(`cli.ts:25`).
3. `argv[0]==="sdk" && argv[1]==="diagnostics"`이면 `./sdk/cli/diagnostics-cli`의 `runDiagnosticsCli(argv.slice(2))`. 예외 시 stderr `gjc sdk diagnostics: observation unavailable\n`, `exitCode = 2`(`cli.ts:33-42`).
4. 그 외 → `cli-ordinary.ts`의 `runOrdinaryCli`(§7 순서), 최종적으로 `cli-main.ts`의 `runCliAfterAdmission`.
5. `runCliAfterAdmission` 내부 순서와 `run()` 디스패치: `cli-main.ts:417-529`(§7).
6. 서브커맨드가 아니면 `routeRootArgv`가 `["launch", ...argv]`로 감싼다(`cli-main.ts:402-415`). 인자 없는 `gjc`는 `argv=[]` → `first===undefined` → `isSubcommand(undefined)=false` → `["launch"]` [O].

### 3.2 `launch` 커맨드 (`CA/commands/launch.ts:150-193`) [O]
순서:
1. `prepareAcpTerminalAuthArgs(this.argv)`로 `--acp-terminal-auth` 제거(`launch.ts:151`).
2. `parseArgs([...args],"deferred")`; `mode !== "acp"`면 `assertLocalLaunchArgs`; `assertMasterLaunchArgs`(`launch.ts:152-154`).
3. `help`/`version`이면 `runRootCommand(parsed,args)` 직행(`launch.ts:155-158`).
4. 워크트리: `planLaunchWorktree(process.cwd(), parseLaunchWorktreeMode(args).mode)` → `reserveLaunchWorktreePreflight` → `prepareLaunchWorktree(process.cwd(), args)`; 실패 시 예약 해제 + `persistCoordinatorLaunchFailure`(env `GJC_COORDINATOR_SESSION_STATE_FILE`가 있을 때만 상태 JSON 기록) 후 rethrow(`launch.ts:160-170`).
5. 워크트리 활성이면 `process.chdir(launch.cwd)`, `setProjectDir(launch.cwd)`; 인자 재파싱 + 재검증(`launch.ts:171-178`).
6. `launchDefaultTmuxIfNeeded({...})`가 true면 반환(tmux로 위임됨)(`launch.ts:179-188`).
7. `runRootCommand(launchParsed, launch.args)`(`launch.ts:189`), finally에서 예약 해제(`launch.ts:190-192`).

### 3.3 모드 결정 (`runRootCommand`, `CA/main.ts:2279-2339`; `CA/cli/launch-disposition.ts:28-45`) [O]
입력: `stdinIsTTY`(= `process.stdin.isTTY`), `pipedInput`, `hasPreparedInput`(= `messages.length>0 || fileArgs.length>0`), `print`, `mode`.
```
explicitNonInteractive = print || mode !== undefined
hasPrepared            = pipedInput !== undefined || hasPreparedInput
hasNonTtyStdin         = stdinIsTTY !== true
autoPrint              = !explicitNonInteractive && hasNonTtyStdin && hasPrepared
isInteractive          = !explicitNonInteractive && !autoPrint
if isInteractive && stdinIsTTY !== true → nonInteractiveError (아래 메시지), isInteractive=false
```
`nonInteractiveError` 원문: `stdin is not a TTY and no prompt or prepared input was provided; use -p/--print (or pass a prompt or @file) for non-interactive runs.` → stderr 빨강 출력 후 `process.exit(1)`(main.ts:2326-2329).

결과 모드 `mode = parsedArgs.mode || "text"`(main.ts:2339). 분기:
| 조건 | 모드 |
|---|---|
| `--mode acp` 또는 `gjc acp` 서브커맨드 | ACP (`runAcpMode`, main.ts:2720-2730) |
| `isInteractive` (TTY stdin, `-p`/`--mode` 없음, non-TTY+입력 없음 아님) | 인터랙티브 TUI(`runInteractiveMode`, main.ts:2840-2942) |
| 그 외(`-p`, `--mode text|json`, auto-print) | print 모드(`runPrintMode`, main.ts:2943-2963), 출력형식 = `mode`(`"text"` 또는 `"json"`) |

주의 [O]:
- `--mode text`만 줘도 `explicitNonInteractive`이므로 비대화형 print이다(TUI 아님).
- `-p`와 `--mode json`을 함께 주면 print + json 출력.
- auto-print: `echo hi | gjc` 또는 `gjc "프롬프트" < /dev/null`처럼 stdin이 TTY가 아니고 입력(파이프 텍스트/메시지/@file)이 있을 때 `-p` 없이 print/text.
- stdin이 TTY가 아니고 입력 전혀 없음(예: 빈 파이프, `< /dev/null` 만) → 위 `nonInteractiveError`, 종료 1.
- 인터랙티브 부트스트랩 문구: TTY stdin·stdout이고 `argv[0]==="launch"`이며 인자에 `--print/-p/--export/--list-models/--mode/--help/-h/--version/-v`(및 `=`형)가 없으면 stdout에 `"\u001b[?25h\u001b[38;5;45mGJC\u001b[0m warming workspace\r\n\r\n> "` 출력(`cli-main.ts:126-149,526-527`).

### 3.4 ACP 모드 (`CA/commands/acp.ts`, `CA/modes/acp/terminal-auth.ts`) [O]
- `gjc acp [flags]`: `prepareAcpTerminalAuthArgs`로 `--acp-terminal-auth`를 추출(`terminal-auth.ts:8-37`). 플래그가 있으면 `--mode acp`/`--mode=acp` 토큰도 제거하고 `terminalAuth=true`.
- `parseArgs(args, terminalAuth ? "local" : "acp")`; `unknownFlags`가 있으면 `Unknown ACP option: <쉼표+공백 구분 목록>`(`acp.ts:19-21`; 구분자는 `.join(", ")`); `terminalAuth`인데 `--mode`가 별도 지정되면 `--acp-terminal-auth only supports --mode acp`(`acp.ts:22-24`); `terminalAuth`가 아니면 `parsed.mode="acp"`(`acp.ts:25-27`). → `runRootCommand`.
- ACP는 `readPipedInput` 호출 안 함(`main.ts:2282-2283`), `applyAcpDefaultSettingOverrides`로 일부 설정을 기본값으로 덮음(main.ts:2274-2276, 220-224; 대상 경로 목록은 main.ts:200-218 [U: 일부 줄 미열람]), 세션 인덱스 등록도 하지 않음(`registerDirectSession(mode==="acp"?undefined:sessionManager,…)`, main.ts:2652-2654).
- ACP 프로토콜 자체(JSON-RPC 메시지)는 별도 영역 [U].

### 3.5 `--worktree` / `-w` 규칙 (`CA/gjc-runtime/launch-worktree.ts:559-591`) [O]
- 토큰 `--worktree`/`-w`: 다음 토큰이 유효한 이름이면 `{enabled:true, detached:false, name}`; 이름이 없으면 `{enabled:true, detached:true, name:null}` (`resolveOptionalWorktreeName`, launch-worktree.ts ~530-557; 정확한 유효성 규칙 줄은 [U]).
- `--worktree=<name>`, `-w=<name>`, `-w<name>`(붙여쓰기): 값 trim, 비어있으면 detached.
- `--` 이후는 건드리지 않고 그대로 남긴다.
- 워크트리 경로 = `<resolveWorktreeBucket(repoRoot)>/<슬러그>`; `GJC_WORKTREE_DIR` 기본 `{repo}/.worktrees`(docs/environment-variables.md:557). 경로가 repo 루트와 같으면 `worktree_path_conflict:<path>`(launch-worktree.ts:604).
- 점유 오류 원문: `worktree_in_use:<path> is already held by <session X|another launch>. Use gjc --worktree <name> for a separate checkout, or stop that session.`(launch.ts:69-75); 인덱스 열기 실패: `worktree_occupancy_unavailable:<path>`(launch.ts:97).

### 3.6 `--tmux` (`CA/gjc-runtime/launch-tmux.ts`) [O: 게이트 / U: 세부]
- 명시적 `--tmux`일 때만 시도(`buildDefaultTmuxLaunchPlan`: `!context.parsed.tmux || policy==="direct"` → undefined, launch-tmux.ts:1108-1111).
- 정책: env `GJC_LAUNCH_POLICY` = `tmux|direct`(소문자 trim); 없으면 `GJC_NO_TMUX` = `1|true` → direct; 기본 `tmux`(launch-tmux.ts:304-309).
- 이미 tmux 안(`env.TMUX`)이거나 `GJC_TMUX_LAUNCHED=1`이면 새 tmux 안 띄움(launch-tmux.ts:1112; 상수 `windows-powershell-command.ts:4`).
- 인터랙티브 루트 launch여야 함: stdin·stdout TTY, `help/version/print/mode/export/listModels` 없음(launch-tmux.ts:311-322).
- tmux가 없으면 `launchDefaultTmuxIfNeeded`가 true를 반환(실패 진단은 별도) (launch-tmux.ts:1581-1589). 세션명·소유자 수명주기·psmux 처리 등 세부는 [U].

### 3.7 stdin 파이프 처리 (`CA/main.ts:333-366,2279-2288`) [O]
- ACP면 stdin 읽지 않음.
- `readPipedInput`(메시지·@file 없는 경우): `process.stdin.isTTY === true`면 `undefined`; 아니면 `Bun.stdin.text()` 전체를 읽고 `trim()`이 비면 `undefined`, 아니면 **원문(트림 안 한 텍스트)** 반환; 읽기 오류는 `undefined`(main.ts:333-342).
- `readPipedInputIfReady`(메시지 또는 @file이 이미 있는 경우; 멈춤 방지): TTY면 `undefined`; `readable|end|error` 이벤트 또는 `setImmediate` 중 먼저 오는 것을 기다린 뒤 `process.stdin.read()` 가능한 청크만 모아 UTF-8 문자열화; 청크 없거나 공백뿐이면 `undefined`(main.ts:344-366).
- 테스트 훅 `deps.readPipedInput`이 우선(main.ts:2284-2285).

### 3.8 `@file` 인자 (`CA/cli/file-processor.ts`, `CA/cli/initial-message.ts`) [O]
수집: 위치 인자 중 `@`로 시작 → `fileArgs`(`@` 제거). `--` 뒤에서도 동일.
`processFileArguments(fileArgs, {autoResizeImages: settings["images.autoResize"]})` (main.ts:2292-2294; 기본 true, file-processor.ts:88):
각 파일마다
1. 경로: `path.resolve(resolveReadPath(fileArg, getProjectDir()))`(`~` 확장, macOS 스크린샷 유니코드 공백 처리 포함; file-processor.ts:94).
2. `statSync(..., throwIfNoEntry:false)` 없으면 `console.error(chalk.red("Error: File not found: <절대경로>"))` + `process.exit(1)`(file-processor.ts:96-100; 읽기 중 ENOENT도 동일 메시지, 118-121).
3. `readImageMetadata`로 이미지 판정. 한도 `MAX_CLI_TEXT_BYTES = 5*1024*1024`, `MAX_CLI_IMAGE_BYTES = 25*1024*1024`(file-processor.ts:73-74). 초과 시 stderr 노랑 `Warning: Skipping file contents (too large: <formatBytes>): <절대경로>`, 텍스트에 `<file name="<절대경로>">(skipped: too large, <formatBytes>)</file>\n` 추가 후 다음 파일(file-processor.ts:105-111).
4. 빈 파일(`length===0`)은 조용히 건너뜀(124-126).
5. 이미지: base64 인코드; `autoResizeImages`면 `resizeImage`(최대 2000x2000, 주석 file-processor.ts:83) 시도, 실패 시 원본 사용. 첨부 `{type:"image",mimeType,data}`. 텍스트에는 `<file name="<절대경로>">${dimensionNote}</file>\n` (노트 없으면 `<file name="<절대경로>"></file>\n`)(file-processor.ts:128-166).
6. 텍스트: `new TextDecoder().decode`, 텍스트에 `<file name="<절대경로>">\n<내용>\n</file>\n` (file-processor.ts:168-171). 디코드 예외: `Error: Could not read file <path>: <msg>` exit 1.
최종 초기 메시지(`buildInitialMessage`, initial-message.ts:20-58):
```
hasInitialContext = stdin!==undefined || fileText!==undefined || fileImages.length>0
없으면 → { initialMessage: undefined, initialImages: undefined } (메시지는 messages에 그대로 남음)
body = fileText(있으면) + messages[0](있으면, messages.shift()로 소비)
initialMessage = stdin!==undefined ? (body.length>0 ? `${stdin}\n${body}` : stdin)
               : body.length>0 ? body
               : (fileImages 있음 ? "" : undefined)
initialImages = fileImages.length>0 ? fileImages : undefined
```
남은 `messages[1..]`는 이후 print 모드에서 차례로 별개 프롬프트로 전송된다(§4.2).
※ 주의: `hasInitialContext`가 거짓이면 첫 메시지는 `initialMessage`가 아니라 `parsed.messages`에 남아 print 모드의 `for (message of messages)` 루프(후속 프롬프트)로 전달된다(main.ts:2946-2950, print-mode.ts:331-333) — 결과적 동작은 동일 순서.

### 3.9 `--list-models` / `--export` / `--version`/`--help` 분기 위치 [O]
- 루트 fast-path에서 `--help/-h/help`(§5)와 `--version/-v` 처리(`cli-main.ts:507-520`).
- `runRootCommand` 안에서: `version`(main.ts:2235-2238), `listModels`(2240-2255), `export`(2257-2269) 순서로 설정 로드 **이전**에 처리하고 `process.exit(0|1)`.

---

## 4. print 모드 동작 (`CA/modes/print-mode.ts`)

### 4.1 옵션/상수 [O]
`PrintModeOptions {mode:"text"|"json"; messages?:string[]; initialMessage?:string; initialImages?:ImageContent[]; suppressProcessExit?:boolean}`(print-mode.ts:22-36). `CONTEXT_OVERFLOW_EXIT_CODE = 78`(text 모드 전용)(print-mode.ts:49). 빈 응답 오류 상수 `{code:"empty_response", message:"Turn completed without assistant text."}`(print-mode.ts:51-54).

### 4.2 실행 절차 (`runPrintMode`, print-mode.ts:241-421) [O]
1. `new Set(session.configWarnings)` 각각을 stderr에 `Warning: <w>\n`(print-mode.ts:252-254).
2. `mode==="json"`이면 세션 헤더(`session.sessionManager.getHeader()`)가 있으면 stdout에 `JSON.stringify(header)+"\n"` 1줄(print-mode.ts:256-259). 헤더 형태: `{"type":"session","version":N,"id":"…","title"?:…,"timestamp":"<ISO>","cwd":"…","parentSession"?:…}`(`CA/session/session-manager.ts:280-291`). `--no-session` 인메모리 세션의 헤더 존재 여부는 [U].
3. 슬래시 명령 목록 로드: `session.setSlashCommands(await loadSlashCommands({cwd}))`(print-mode.ts:266-268).
4. 확장 초기화 `initializeExtensions`(UI 없음). 오류 보고: stderr `Extension sendMessage failed: <msg>\n`/`Extension sendUserMessage failed: <msg>\n`(action이 `extension_send`면 앞쪽), `Extension error (<extensionPath>): <error>\n`(print-mode.ts:271-280).
5. json이면 `session.subscribe(event => …)`: 모든 `AgentSessionEvent`를 `JSON.stringify(event)+"\n"`로 stdout에 기록. `event.type==="agent_failed"` 이거나 (`message_end` && role `assistant` && stopReason `error|aborted`)이면 `jsonFailureObserved=true`(print-mode.ts:284-296).
6. 입력 전송: `initialMessage !== undefined`이면 `submitInput(initialMessage, initialImages)`, 이어서 `messages` 각각 `submitInput(message)`(print-mode.ts:326-333). 
   - `submitInput(text, images?)`: `text`가 `/`로 시작하면 `executeLocalHeadlessBuiltinSlashCommand` 시도. 현재 `localHeadless: true`인 내장 명령은 `aside`(builtin-registry.ts:868-882), `import-session`(886-892) 둘뿐(grep으로 2건 확인) [O]. 소비되면(`"consumed" in command`) `exitCode`가 있고 `!suppressProcessExit`면 `process.exitCode = exitCode`, 반환(프롬프트로 안 보냄). `{prompt}`가 반환되면 그 텍스트로 대체. 출력 콜백: json이면 `{"type":"local_command_output","command":"<첫 공백 앞 토큰>","output":"<문자열>"}` 한 줄, text면 `<value>\n`(print-mode.ts:297-324; 결과 타입 `slash-commands/types.ts:42`). 그 외 `/…`는 `session.prompt`에서 일반 슬래시 확장(파일 기반 `commands/*.md` 등)(print-mode.ts:261-265 주석).
   - 일반 경로: `submittedPrompt = true; lastPromptMessageStart = session.state.messages.length; await session.prompt(text, images ? {images} : undefined)`(print-mode.ts:321-323).
7. 종결 판정 `resolvePrintTerminalDisposition(messages, submittedPrompt, lastPromptMessageStart)`(print-mode.ts:67-91):
   - `submittedPrompt` 거짓 → `undefined`(판정 없음).
   - 해당 턴 메시지 중 마지막 assistant 없음 → `failure(empty_response)`.
   - 마지막 assistant의 `stopReason`이 `error|aborted`이고 `errorMessage !== "__gjc.silent_abort__"`(`SILENT_ABORT_MARKER`, `CA/session/messages.ts:102`) → `failure({code:"assistant_error", message: sanitizeText(errorMessage || "Request <stopReason>")})`.
   - silent abort → `undefined`.
   - assistant 텍스트(text 블록 join)를 trim한 길이 0 → `failure(empty_response)`.
   - 그 외 `success`.
8. `failure`면 `!suppressProcessExit`일 때 `process.exitCode = 1`. 그리고
   - json이고 `!jsonFailureObserved`: stdout에 `{"type":"agent_failed","error":{"code":"…","message":"…"}}` 1줄 추가.
   - text이고 오류 코드가 `empty_response`: stderr `Turn completed without assistant text.\n`(print-mode.ts:336-343).
9. **text 모드 최종 출력**(`mode==="text" && (!consumedCommand || submittedPrompt)`)(print-mode.ts:345-387): 세션 메시지 중 마지막 assistant 메시지 `m`에 대해
   - `m.stopReason ∈ {error,aborted}` 이고 silent abort 아님: 
     - `isOverflow = stopReason==="error" && isContextOverflow(m, session.model?.contextWindow)`.
     - stderr 줄 = overflow면 `formatContextOverflowError`(아래), 아니면 `sanitizeText(errorMessage || "Request <stopReason>")`. 종료코드 = overflow면 `78`, 아니면 `1`(`!suppressProcessExit`일 때만 설정).
     - overflow가 아니면 `resolveProviderSafetyStopHint(m, session)`가 있을 때 그 힌트도 stderr 한 줄 추가.
     - stdout 본문은 출력하지 않음(`printContent=false`).
   - `m.errorMessage`가 있고 stopReason이 error/aborted가 아니면 stderr에 `sanitizeText(errorMessage)\n`(본문은 그대로 출력).
   - `printContent`면 `m.content`의 각 `type==="text"` 블록마다 stdout에 `sanitizeText(text)+"\n"`. (thinking/toolCall 블록은 출력 안 함. 블록 사이 구분은 블록당 개행 1개.)
   - overflow 메시지 원문(print-mode.ts:99-105): autoCompaction 켜짐 → `Context window exhausted: automatic compaction ran but could not reduce the request below the model's context limit. Reduce the input size (smaller file reads / tool output), raise the compaction threshold, or switch to a larger-context model.`; 꺼짐 → `Context window exhausted and automatic compaction is disabled. Enable it (compaction.enabled=true with a non-off compaction.strategy) so GJC can compact and continue, reduce the input size, or switch to a larger-context model.`; 둘 다 뒤에 provider 메시지가 있으면 ` (provider error: <sanitizeText(errorMessage)>)` 추가.
10. `await stdout.flush()`; 예외는 `ManagedAppendIdentityMismatchError`이면 `exitCode=1` + stderr `<error.operatorMessage>\n`, 그 외는 `failures`에 수집(print-mode.ts:389-395).
11. finally: `session.dispose()`(오류 수집), stdout flush, `unsubscribe()`, stdout 소유자 `dispose()`; 수집된 오류가 1개면 그대로 throw, 2개 이상이면 `AggregateError(errors, "Print mode failed while flushing output and disposing the session")`(print-mode.ts:396-421,230-235).

stdout 쓰기 특성 [O]: `createPrintStdoutOwner`는 `EPIPE`를 래치하면 이후 쓰기를 조용히 버리고 오류로 취급하지 않는다. 그 외 쓰기 오류는 첫 오류를 보관했다가 `flush`에서 throw(print-mode.ts:112-210). 소비자가 파이프를 닫아도 종료코드가 오염되지 않는다.

### 4.3 stdout 스키마

#### 4.3.1 `text` (`-p` 또는 `--mode text`, 기본)
- 오직 마지막 assistant 메시지의 텍스트 블록들만, 각 블록 뒤 `\n`. 도구 호출·중간 이벤트·헤더 없음. 이전 라운드 assistant 메시지는 출력하지 않는다.
- 예: 프롬프트 `Say hi` → stdout `Hi!\n`, 종료 0.
- 메시지가 여러 개(`gjc -p "a" "b"`)면 각각 순차 전송, 출력은 **마지막 턴의 마지막 assistant만**(print-mode.ts:347).

#### 4.3.2 `json` (`--mode json`, NDJSON — 한 줄에 JSON 1개)
첫 줄은 세션 헤더, 이후 `AgentSessionEvent`가 발생 순서대로. 이벤트는 가공 없이 `JSON.stringify` 된다(`print-mode.ts:294`). 이벤트 합집합(`AgentEvent`: `packages/agent/src/types.ts:848-908`; 세션 확장 `CA/session/agent-session.ts:867-909`):

코어(`AgentEvent`):
- `{"type":"agent_start","scope"?}`
- `{"type":"agent_failed","error":{"code":str,"message":str,"providerDiagnostic"?},"scope"?}`
- `{"type":"agent_end","messages":[AgentMessage…],"stopReason"?:"completed|paused|cancelled|maintenance","maintenanceOutcome"?,"disownedSteering"?,"telemetry"?,"coverage"?,"scope"?}`
- `{"type":"turn_start"}`, `{"type":"turn_end","message":AgentMessage,"toolResults":[ToolResultMessage…]}`
- `{"type":"message_start","message":…}`, `{"type":"message_update","message":…,"assistantMessageEvent":AssistantMessageEvent}`, `{"type":"message_end","message":…}`
- `{"type":"tool_execution_start","toolCallId","toolName","args","intent"?}`, `{"type":"tool_execution_update","toolCallId","toolName","args","partialResult"}`, `{"type":"tool_execution_end","toolCallId","toolName","result","isError"?}`
세션 확장: `auto_compaction_start{reason:"threshold|overflow|idle",action:"context-full|handoff"}`, `auto_compaction_end{action,result,aborted,willRetry,errorMessage?,skipped?,continuationSkipReason?}`, `auto_retry_start{attempt,maxAttempts,delayMs,errorMessage,unbounded?}`, `auto_retry_end{success,attempt,finalError?}`, `model_fallback_switched{eventId,from,to,reason,role,scope,activeIndex,chainLength,attemptsUsed}`, `ttsr_triggered{rules}`, `todo_reminder{todos,attempt,maxAttempts}`, `todo_auto_clear`, `irc_message{message}`, `subagent_steer_message{message}`, `notice{level:"info|warning|error",message,source?}`, `thinking_level_changed{thinkingLevel}`, `goal_updated{goal,state?}`. 도구/메시지/각종 서브스키마의 상세 필드는 에이전트 루프·세션 영역 문서 소관 [U: 본 문서 범위 밖].

`assistantMessageEvent`(`packages/ai/src/types.ts:1202-1239`): `start`, `text_start|delta|end`, `thinking_start|delta|end`, `reasoning_summary_start|delta|end`, `toolcall_start|delta|end`, `done{reason:"stop|length|toolUse",message}`, `error{reason:"aborted|error",error,partial?}`, `toolChoiceIncapability{…}`; 각각 `contentIndex`, `partial`(AssistantMessage) 포함.
`AssistantMessage`(`types.ts:931-`): `{role:"assistant",content:[{type:"text",text}|{type:"thinking",thinking}|{type:"toolCall",id,name,arguments}…],api,provider,model,usage:{input,output,cacheRead,cacheWrite,totalTokens,…},stopReason:"stop|length|toolUse|error|aborted",errorMessage?,errorCode?,…,timestamp}`.
`UserMessage{role:"user",content:string|[{type:"text"|"image"…}],timestamp}`(`types.ts:878-888`), `ToolResultMessage{role:"toolResult",toolCallId,toolName,content,details?,isError,timestamp}`(`types.ts:1007-1019`).

일반적인 이벤트 순서 예(단일 턴, 도구 없음) — 개념적 예시이며 정확한 필드 값은 실행 로그로 검증하지 않음 [I]:
```
{"type":"session","version":3,"id":"<id>","timestamp":"2026-11-10T00:00:00.000Z","cwd":"/work"}
{"type":"agent_start"}
{"type":"turn_start"}
{"type":"message_start","message":{"role":"user","content":"Say hi","timestamp":1}}
{"type":"message_end","message":{"role":"user",…}}
{"type":"message_start","message":{"role":"assistant","content":[],…}}
{"type":"message_update","message":{…},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hi","partial":{…}}}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hi!"}],"stopReason":"stop",…}}
{"type":"turn_end","message":{…},"toolResults":[]}
{"type":"agent_end","messages":[…],"stopReason":"completed"}
```
(`version` 숫자는 [U]; 이벤트 종류와 필드명은 위 타입 정의에서 [O].)

실패 시 json: 이벤트 스트림에 `agent_failed` 또는 오류/중단 `message_end`가 이미 있으면 추가 줄 없음; 없고 판정이 failure면 마지막에 `{"type":"agent_failed","error":{"code":"empty_response"|"assistant_error","message":"…"}}` 1줄. json 모드는 `CONTEXT_OVERFLOW_EXIT_CODE(78)`를 쓰지 않고 실패 시 항상 1(print-mode.ts:41-48 주석, 336-339).

로컬 헤드리스 명령 출력(json): `{"type":"local_command_output","command":"/aside","output":"…"}`.

### 4.4 종료 코드 요약 [O]
| 상황 | 종료코드 | 근거 |
|---|---|---|
| 성공 | `process.exitCode` 미설정 → `postmortem.quit(0)` | main.ts:2961-2963 |
| 모델 오류/중단/빈 응답(text·json) | 1 | print-mode.ts:337,364 |
| text 모드 컨텍스트 초과(자동 압축 실패) | 78 | print-mode.ts:49,362 |
| 모델 없음(비대화형) | stderr 빨강 `modelFallbackMessage ?? "No models available. <온보딩 안내>"` + 노랑 `\nAdvanced manual config remains available at <ModelsConfigFile.path()>` 후 `postmortem.quit(1)`+`exit(1)` | main.ts:2827-2838 |
| 인자 파싱 오류 | 2 (+ 사용법 출력) | utils/cli.ts:494-500 |
| 알 수 없는 서브커맨드(`run()`까지 도달 시) | 1, stderr `Error: command <id> not found` | utils/cli.ts:482-486 |
| Bun 버전 미달 | 1 | cli.ts:19-24 |
| `--export` 실패 / 파일 없음 | 1 | main.ts:2262-2266 |
| managed append identity 불일치 | 1 | print-mode.ts:392-394 |
| `suppressProcessExit` | exitCode를 건드리지 않음(호출자 책임) | print-mode.ts:31-35 |
종료는 `postmortem.quit(typeof process.exitCode==="number" ? process.exitCode : 0)`(main.ts:2961-2963) [O].

---

## 5. `--version` / `--help` / `--list-models` 출력 형식

### 5.1 `--version` [O]
- 루트 경로(대부분): `process.stdout.write(`${APP_NAME}/${VERSION}\n`)` → `gjc/0.20.0\n` (`cli-main.ts:518`). 판정 `hasRootVersionFlag`는 `--version`/`-v` 토큰이 서브커맨드·`--`·워크트리 선택자 이전에 나오면 참(`cli-main.ts:285-297,301`).
- 이 fast-path를 통과하지 못한 경우(예: `-w` 선택자가 먼저 오는 `gjc -w --version`) `runRootCommand`가 `${VERSION}\n` = `0.20.0\n`만 출력하고 `exit(0)`(main.ts:2235-2238). 두 형식이 공존한다 [O].
- `run()`(utils) 자체도 `gjc/<version>\n`을 출력하는 분기가 있다(`utils/cli.ts:446-449`).

### 5.2 `--help` / `-h` / `help` [O]
- 판정 `hasRootHelpFlag`: 서브커맨드·`--`·워크트리 선택자 전까지의 토큰 중 `--help`,`-h`,`help` 중 하나가 있으면 참. 값을 받는 루트 플래그의 값 토큰은 건너뜀(`rootFlagValueIndex`). 따라서 `gjc fix help`처럼 평범한 위치 인자에 `help`가 있어도 도움말이 출력된다(주의) (`cli-main.ts:285-301,507-516`) [O].
- 출력 = `renderRootHelp({bin,version,commands: Map([["launch",RootHelpCommand]])})` + (`getExtraHelpText()`가 비어있지 않으면) `"\n" + extra + "\n"`(`cli-main.ts:507-516`).
- `renderRootHelp` 레이아웃(`packages/utils/src/cli.ts:292-318`):
```
gjc v0.20.0

USAGE
  $ gjc [COMMAND]

ARGUMENTS
  MESSAGES  Messages to send (prefix files with @)

FLAGS
  <ROOT_LAUNCH_FLAGS 모두: "      --model=<value>  Model to use …" 형식>

EXAMPLES
  # Interactive mode
  gjc
  …(RootHelpCommand.examples, cli-main.ts:309-323)

<여기에 getExtraHelpText()가 이어짐>
```
(숨김 `launch`만 있으므로 `COMMANDS` 섹션은 생략된다. 정확한 공백 폭은 `renderCommandBody` 알고리즘으로 결정: 왼쪽 열 최대폭 + 2.)
- `getExtraHelpText()`(`CA/cli/fast-help.ts:3-116`): `Commands:` 목록(25+줄, 예 `  gjc [prompt]             - Start an interactive coding session (default launch command)`), `Environment Variables:` 블록(제공자 키·`GJC_CODING_AGENT_DIR` 등), `Available Tools (default-enabled unless noted):` 목록(`read bash edit write search find lsp python notebook browser task todo_write web_search ask`), `Useful Commands:` (`--list-models`, `models`, `--help`). 줄 전문은 fast-help.ts에 그대로 있으므로 구현 시 **문자열 그대로 이식**한다.
- 서브커맨드 도움말 `gjc <cmd> --help`: `run()`이 `--`전 인자에 `--help|-h`가 있으면 `renderCommandHelp`: `<description>\n` + `USAGE` + `  $ gjc <id> [ARGS…] [FLAGS]\n` + 본문(`utils/cli.ts:321-331,457-477`). 등록되지 않은 id면 stderr `Unknown command: <id>`(종료코드 변경 없음). `sdk`/`daemon`/`stats`는 별도 경로(`public-command-help.ts`, `showStatsFastHelp` — `cli-main.ts:111-124`: 
```
Usage: gjc stats [options]

View usage statistics

Options:
  -p, --port <number>   Port for the dashboard server (default: 3847)
  -j, --json            Output stats as JSON
  -s, --summary         Print summary to console
  -h, --help            Show this help
```
).

### 5.3 `--list-models [pattern]` (`CA/cli/list-models.ts`, `CA/main.ts:2240-2255`) [O]
흐름: 설정 로드 전에 `modelRegistry.refresh("online-if-uncached")` → `runListModelsCommand({modelRegistry, cwd:getProjectDir(), extensionFactories:[{factory:getBundledGrokBuildExtensionFactory(),name:BUNDLED_GROK_BUILD_EXTENSION_ID}], settingsExtensions:[], disabledExtensionIds:[], disableExtensionDiscovery:true, searchPattern})` → `process.exit(0)`. 확장 로드 오류는 stderr `Failed to load extension: <path>: <error>\n`(list-models.ts:187-189).
`listModels`(list-models.ts:58-132):
1. `models = modelRegistry.getAvailable()`; 비면 stdout `No models available. Set API keys in environment variables.` 후 반환(종료 0).
2. 패턴이 있으면 `fuzzyFilter(models, pattern, m => "<provider> <id>")`.
3. canonical 행: `getCanonicalModelSelections({availableOnly:true, candidates:filtered})` → `{canonical: record.id, selected:"<provider>/<id>", variants:String(variants.length), context:formatNumber(contextWindow), maxOut:formatNumber(maxTokens)}`, `canonical` 기준 `localeCompare` 정렬.
4. 필터 결과와 canonical 모두 비면 stdout `No models matching "<pattern>"`(종료 0).
5. 프로바이더 모델: provider→id `localeCompare` 정렬. 행 `{provider, model:id, context, maxOut, thinking: model.thinking ? getSupportedEfforts(model).join(",") : model.reasoning ? "yes" : "-", images: input에 "image" 포함이면 "yes" 아니면 "no"}`.
6. 출력: canonical 행이 있으면 `Canonical models` 줄 + 표(헤더 `canonical  selected  variants  context  max-out`), providerRows도 있으면 빈 줄; providerRows가 있으면 `Provider models` 줄 + 표(헤더 `provider  model  context  max-out  thinking  images`).
표 렌더(`renderTable`, list-models.ts:37-53): 각 열 폭 = max(헤더 길이, 행 값 길이), 값은 `padEnd(폭)`, 열 구분은 **공백 2칸**, 줄 끝 패딩(공백)도 그대로 출력(마지막 열 포함).
`formatNumber`(`packages/utils/src/format.ts:35-43`): `<1000`은 그대로, `<10000`은 `X.XK`(소수 1자리, 끝 `.0` 제거), `<1e6`은 `roundBelow(n/1000,1000)K`, 이후 `M`,`B` 동일 규칙(`roundBelow` 세부 구현은 [U]).

---

## 6. 환경변수 (CLI 시작 경로에서 읽는 것)

`$pickenv(...keys)`는 `Bun.env`에서 앞 키부터 `trim()` 후 비어있지 않은 첫 값을 반환(`packages/utils/src/env.ts:469-477`). 많은 변수에 `PI_*` 레거시 별칭이 병행한다.

| 이름 | 의미 | 기본값/동작 | 근거 |
|---|---|---|---|
| `GJC_TIMING` / `PI_TIMING` | 시작 타이밍 트리 출력. 값 `x`는 첫 렌더 후 종료(타이밍 프로브) | 미설정=끔 | cli-ordinary.ts:30-32; main.ts:2841-2843,2953 |
| `GJC_MANAGED_OWNER_CHILD_TOKEN` | 존재하면 managed-owner 입장 심사(`admitManagedOwnerBeforeCli`) 실행 | 미설정=건너뜀 | cli-ordinary.ts:41,113-123; cli-main.ts:456-466 |
| `GJC_MALLOC_ENV_REEXEC` | darwin malloc env 재실행 루프 가드. 미설정이고 `MallocStackLogging`/`MallocStackLoggingNoCompact` 설정 시 정화 후 재실행 | darwin 전용 | cli-ordinary.ts:94-106; malloc-env-guard.ts:39 |
| `MallocStackLogging`, `MallocStackLoggingNoCompact` | (darwin) 정화 대상 | 시작 시 `delete process.env.*` | cli-ordinary.ts:50-51 |
| `GJC_SKIP_NOFILE_CHECK` | `1`/`true`면 macOS `ulimit -n` 경고 생략. 임계값 `RECOMMENDED_MACOS_NOFILE_LIMIT=4096` | darwin에서만 점검(`/bin/sh -c "ulimit -n"`) | cli/nofile-limit.ts:3,32-52 |
| `GJC_PLAN_MODEL` / `PI_PLAN_MODEL` | 플랜 모델 role override(일회성, 저장 안 함). `--plan` 우선 | 미설정 | args.ts:432-434; main.ts:2348-2351 |
| `GJC_NO_PTY` / `PI_NO_PTY` | `--no-pty`가 설정(출력용) | `--no-pty`→`"1"` | main.ts:2070-2073 |
| `GJC_NO_TITLE` / `PI_NO_TITLE` | `--no-title` 또는 `--mode acp`가 설정 | `"1"` | main.ts:2074-2077 |
| `GJC_LIFECYCLE_REQUEST_ID` + `GJC_SESSION_ID` | 둘 다 있고 `GJC_SESSION_ID`가 `^[A-Za-z0-9._-]{1,128}$`면 새 세션을 사전할당 ID로 시작(자동 이어하기 금지). 직접 세션 등록에도 전달 | 미설정 | main.ts:1495-1500,2652-2656 |
| `CI`, `GJC_AUTOMATION` | `1|true|yes|on`(대소문자 무시)이면 자동 온보딩 제안 억제 | 미설정 | main.ts:1058-1066 |
| `GJC_LAUNCH_POLICY` | `--tmux` 시작 정책 `tmux`(기본)/`direct` | `tmux` | launch-tmux.ts:111,304-309; docs/environment-variables.md:304 |
| `GJC_NO_TMUX` | `1|true` → direct (정책 변수가 우선) | | launch-tmux.ts:307; docs/environment-variables.md:305 |
| `GJC_TMUX_LAUNCHED`, `TMUX` | 이미 tmux 내부면 재실행 안 함 | | launch-tmux.ts:1112; windows-powershell-command.ts:4 |
| `GJC_COORDINATOR_SESSION_STATE_FILE`, `GJC_COORDINATOR_SESSION_ID`, `GJC_TMUX_OWNER_GENERATION` | launch 실패 시 코디네이터 상태 JSON 기록(§8.4) | 상태 파일 미설정이면 기록 안 함 | launch.ts:35-66; session-state-sidecar.ts:38,41-42 |
| `GJC_CODING_AGENT_DIR` / `PI_CODING_AGENT_DIR` | 에이전트 디렉터리(기본 `~/.gjc/agent`). 신뢰된 값만(프로젝트 `.env` 스냅샷 제외) | 기본 홈 기준 | utils/dirs.ts:563-564,611-616; fast-help.ts:81 |
| `GJC_WORKTREE_DIR` | `--worktree` 워크트리 버킷 | `{repo}/.worktrees` | docs/environment-variables.md:557 |
| `HOME`/`USERPROFILE`, `XDG_{DATA,STATE,CACHE}_HOME` | 신뢰된 홈/XDG 해석(조건부: `$XDG_*_HOME/gjc`가 이미 존재할 때) | | utils/dirs.ts:5-12,310,446-448 |
| `HERDR_BIN_PATH` | 프로젝트 `.env`가 공급한 값은 `runRootCommand` 시작 시 삭제 | | main.ts:2089-2113 |
| 프로바이더 키(`ANTHROPIC_API_KEY`, `OPENAI_API_KEY` 등) | 모델 인증 | `--api-key`는 런타임 override | fast-help.ts:37-78; main.ts:2439-2442 |
| `GJC_UI_LANGUAGE` | 첫 사용 온보딩 언어(en/ko/zh/ja). 무효값=영어, 피커 없음 | | fast-help.ts:82; docs/environment-variables.md:15 |
| `GJC_PACKAGE_DIR` | 패키지 디렉터리 override(Nix/Guix) | | fast-help.ts:83 |
| `GJC_MODEL_PRESET_REGISTRY_URL`, `GJC_MODEL_PRESET_REGISTRY_DISABLED` | 서명된 프리셋 레지스트리 URL / 비활성(`1|true|yes|on`) | | fast-help.ts:85-86 |
| `GJC_NOTIFY` | `off|0|false`면 알림 표면 끔(비대화형 `-p --no-session` 권장) | | docs/environment-variables.md:614 |
| `GJC_ACP_PERMISSION_MODE`, `GJC_ACP_ABORT_SCOPE` | ACP 권한/중단 범위 | `prompt` / `turn` | docs/environment-variables.md:643-644 |
| `BUN_ENV`/`NODE_ENV=test` | 테스트 런타임 판정 | | utils/env.ts:636-639 |
전체 환경변수 레퍼런스는 `docs/environment-variables.md`(약 270줄)이며 도구·TUI·알림 등 시작 경로 밖 변수는 본 문서 범위 밖 [U].

---

## 7. 시작 시퀀스 (프로세스 시작 → 세션 생성까지)

### 7.1 `cli.ts` → `cli-ordinary.ts` (`runOrdinaryCli`, cli-ordinary.ts:79-174) [O]
순서(앞 조건이 맞으면 해당 처리 후 즉시 return):
1. (모듈 로드 시) `GJC_TIMING`/`PI_TIMING` 설정 시 `startTiming()`(cli-ordinary.ts:30-32).
2. bash 쉘 워커 3종: `argv.length===1 && argv[0]`가 각각 `BASH_SHELL_WORKER_ARG`(guardian), `BASH_SHELL_SUPERVISOR_ARG`, `BASH_SHELL_RUNTIME_ARG`(worker)(cli-ordinary.ts:80-97).
3. darwin malloc env 재실행(`reexecWithScrubbedMallocEnv`); 코드가 null이 아니면 `process.exitCode=code` 후 return(98-111).
4. `internal memory-guard-native-smoke --json`(argv 3개 정확히)(112-116).
5. `--internal-tmux-owner-isolation`(117-121).
6. `--internal-managed-owner-supervisor`(122-126).
7. `GJC_MANAGED_OWNER_CHILD_TOKEN` 설정 시 입장 심사: `blocked`면 return, `recovery`면 복구 완료 후 return(127-138).
8. `internal broker-hop …`(139-142).
9. `sdk stderr-drain-internal …`(143-153; 오류 시 stderr `gjc sdk: invalid internal stderr drainer invocation\n`, exitCode 2).
10. `sdk`/`daemon` → `dispatchPublicFamily`(`installRuntimeGlobals` 선행)(154-157).
11. `--supports-macos-community-app`, `--internal-macos-community-app-offer`(158-172).
12. `--internal-doctor-worker`(정확히 1 인자 + `GJC_*` 토큰 env + 비-TTY stdin, 아니면 stderr `gjc doctor: invalid internal worker invocation\n` exitCode 2)(173-186), `--internal-doctor-probe native|projection`(실패 stderr `gjc doctor: invalid internal probe invocation\n`/`gjc doctor: internal probe unavailable\n`, exitCode 2/3)(187-200), `doctor` → `runDoctorCli(argv.slice(1))`.
13. `cli-main.ts:runCliAfterAdmission(argv)`.

### 7.2 `runCliAfterAdmission` (`cli-main.ts:417-530`) [O]
1~3. 위 2~3번과 동일한 bash 워커/ malloc 재실행(중복 방어).
4. `internal memory-guard-native-smoke --json`; 5. tmux owner isolation; 6. managed owner supervisor; 7. managed owner 입장 심사.
8. `notify daemon-internal` fast path, `daemon discord-internal|slack-internal` fast path(내부 소유자 ID 검증 실패 시 stderr `gjc <cmd>: <msg>\n`, exitCode 2)(cli-main.ts:151-178,468-477).
9. `--smoke-test`(487-490), `--fixture <id>`(491-504).
10. `normalizeResumeAlias` → `routeLegacyRootArgv` → (`models presets`면 `routeModelsAlias`)(505-507).
11. 루트 `--help` fast path(507-516), `--version` fast path(517-520).
12. `runArgv = legacyArgv ?? modelPresetsArgv ?? routeRootArgv(normalizedArgv)`(521).
13. `stats --help` fast path(522-525).
14. 인터랙티브 부트스트랩 문구 stdout(526-527).
15. `installRuntimeGlobals`(macOS `ulimit -n` 경고 + malloc 변수 delete)(cli-main.ts:87-109 근처, 528).
16. `run({bin:"gjc",version,argv:runArgv,commands,help:showHelp})`(utils/cli.ts:428-504): 서브커맨드 id 추출, 도움말/버전/`dispatch`(sdk·daemon 소유)/`--help`/미등록 처리 후 `new Cmd(argv, config).run()`.
(`main(args)`(main.ts:2968-2992)는 별도 진입으로 같은 admission 후 `runCli(args.length===0 ? ["launch"] : args)` 호출.)

### 7.3 `runRootCommand` (`main.ts:2108-2966`) — 세션 생성까지 [O]
1. `dropProjectSuppliedHerdrBinPath(process.env)`; `assertMasterLaunchArgs`(2113-2115).
2. **bare resume**(`--resume` 값 없음)이면: 충돌/비TTY 검사(§1.2), 테마 초기화, `maybeAutoChdir`, 세션 목록(`SessionManager.listForResumePickerReadOnly(cwd,sessionDir)` 또는 `listManagedForResumePickerReadOnly(cwd, agentDir)`) → 비면 stdout(dim) `No sessions found\n` 후 return; 피커 `selectSession`; 취소면 return; 설정 로드(`Settings.loadForScope({cwd})`); `SessionManager.openExistingStrict(...)`; 오류 시 stderr `operatorFacingSessionOpenMessage(...) ?? "Could not open the selected session. Use --resume <id>."` exitCode 1(2122-2209; 상수 main.ts:921).
3. `initTheme`(기본값으로 선행 초기화), `maybeAutoChdir`(2211-2220). `maybeAutoChdir`: `--allow-home` 없고 cwd가 홈과 같을 때만 `~/tmp`, `/tmp`, `/var/tmp`, `os.tmpdir()` 중 첫 디렉터리로 `setProjectDir`(main.ts:1521-1569).
4. 인증/모델 레지스트리: `getAgentDir()` → `resolveStartupAuthConfig(agentDir)` → `discoverAuthStorage(agentDir, cfg)` → `new ModelRegistry(authStorage)`(2226-2233).
5. `--version`(출력 후 exit 0), `--list-models`, `--export`(§3.9).
6. `cwd = getProjectDir()`, `Settings.init({cwd})`(2271-2273); ACP면 기본 설정 override(2274-2276); `modelRegistry.applyConfiguredModelBindings(settings)`; `applyTerminalControlFlagsToEnv`(2277-2278).
7. 입력 준비(§3.7, §3.8) → `buildInitialMessage` → `resolveLaunchDisposition`(2279-2309) → master 검증(2314-2325) → `nonInteractiveError` 처리(2326-2329).
8. 업데이트 라우트 분류: `classifyStartupUpdateRoute(parsedArgs, autoPrint)`(`interactive|print|text|json|acp`, main.ts:139-150), `StartupUpdateOrchestrator`(설정 `startup.checkUpdate`)(2331-2337).
9. 비대화형·비ACP면 `authStorage.setUsageProbeMode("cache-only")`(2343). `initializeWithSettings`(2346). `--plan`/`GJC_PLAN_MODEL`로 plan role override(2350-2351). 클립보드 transport/ssh host override(2354-2365).
10. 최종 테마 초기화(2367-2376). 인터랙티브면 `runStartupCredentialAutoImportIfNeeded`(2378-2388).
11. 자격 검증: `--api-key`+`--credential`, `--credential`+`--prefer-credential`, `--api-key`+`--prefer-credential` 각각 빨강 메시지+`exit(1)`(2390-2401). `parseCliCredentialSelector` 오류는 메시지 빨강+`exit(1)`(2405-2420).
12. 시작 프로필 확인(`modelProfile.default` 또는 `--mpreset`), 시작 모델 선택자 계산, `--api-key`+`--model`이면 런타임 API 키 설정, `refreshMissingQualifiedModelProviders`(2422-2448).
13. 스코프 모델: `--models` 또는 설정 `enabledModels` → `resolveModelScope`(2450-2463).
14. **세션 매니저 생성** `createSessionManager(parsed, cwd, settings)`(§8.2), 열기 오류 시 `operatorFacingSessionOpenMessage` 있으면 stderr + exitCode 1 + 정리 후 return(2465-2487).
15. 재개 세션의 cwd 복원(`setProjectDir(sessionCwd)`, 존재 디렉터리일 때)(2494-2505). master 컨텍스트 생성(2506-2513).
16. `buildSessionOptions`(§8.3)(2515-2523); 루트 토큰 로그 텔레메트리 래핑(2524-2566; 세션 `<session>/token-logs`에 `persistTaskTokenLog`, `subagentId:"root"`, `turn`은 1부터).
17. 세션 옵션 채움: `authStorage`, `modelRegistry`, `startupAuthConfig`, `hasUI = isInteractive`, `notificationHostModeSupported = sdkHostModeSupported = isInteractive`, `setPrimaryControlSurface(.., "cli")`, `settings`, `masterModeContext`; 인터랙티브면 `deferMcpConfigStartup = true`(+ 조건부 `sessionMcpControlGrant`); `deferMemoryBackendStartup`(2567-2602).
18. ACP 시작 옵션 `resolveAcpStartupOptions`(2604); 자격 선택자 적용; `--api-key` 검사(2606-2617).
19. 비대화형 + `--no-session` + 모델/프로필 없음 + 사용 가능 모델 0개 → stderr 빨강 `No models available. <온보딩 안내>` / 노랑 `\nAdvanced manual config remains available at <path>`, exitCode 1, 정리 후 return(2619-2642).
20. 직접 세션 등록 `registerDirectSession`(ACP 제외; 인덱스 락 실패 메시지+exitCode 1)(2649-2679); 확장 훅으로 `session_switch`/`session_branch`/`agent_end` 시 ID 동기화(2687-2706).
21. `createAgentSession(sessionOptions)`(`logger.time("createAgentSession")`) → ACP가 아니면 `modelRegistry.refreshInBackground("online-if-uncached", credentialSessionId)`(2707-2718).
22. 모드 분기: ACP(`runAcpMode({agentDir, startupOptions})`, finally `authStorage.close()`, `stopThemeWatcher()`, `postmortem.cleanup()`) / 그 외 세션 생성(2732-2742) → Herdr 리포터(2744-2747) → 시작 모델 프로필 적용(2761-2797) → 모델 폴백/레지스트리 오류 알림(2799-2823) → `applyExtensionFlagValues(session, rawArgs)`(2825) → 비대화형 모델 없음 종료(2827-2838) → 인터랙티브(2840-2942) 또는 print(2943-2964).

### 7.4 launch 실패 시 코디네이터 상태 파일 (`launch.ts:30-67`) [O]
env `GJC_COORDINATOR_SESSION_STATE_FILE` 비어있지 않을 때 원자적으로 기록되는 JSON(들여쓰기 2칸+개행):
```json
{"schema_version":1,"session_id":"<GJC_COORDINATOR_SESSION_ID|null>","state":"errored","ready_for_input":false,"updated_at":"<ISO>","current_turn_id":null,"last_turn_id":null,"live":false,"reason":"<메시지의 첫 ':' 앞>","source":"agent_session_event","event":"launch_error","cwd":"<cwd>","session_file":null,"final_response":{"text":"<message>","format":"markdown","source":"launch_error","artifact_path":null,"truncated":false},"error":{"code":"<reason>","message":"<message>","recoverable":true},"owner_generation":"<GJC_TMUX_OWNER_GENERATION|null>"}
```
`owner_generation`은 `GJC_COORDINATOR_SESSION_ID`가 있을 때만 포함.

---

## 8. 세션 생성 관련 CLI 규칙

### 8.1 `--system-prompt` / `--append-system-prompt` [O]
`resolvePromptInput(input, desc)`(`CA/system-prompt.ts:297-312`): 입력 없음 → undefined; 줄바꿈 포함 → 문자열 그대로; 아니면 `Bun.file(input).text()` 시도, 실패(ENOENT/ENAMETOOLONG 외 오류는 `logger.warn("Could not read <desc> file", …)`)하면 입력 문자열을 그대로 사용. `--append-system-prompt` 미지정 시 사용자 `APPEND_SYSTEM.md`(설정 디렉터리 `user` 레벨만; 저장소 사본은 선택 안 됨)를 사용(main.ts:1572-1578; `cli/append-system-prompt.ts:7-12`). 합성: 둘 다 있으면 `[system, append, ...default.slice(1)]`, system만 `[system, ...default.slice(1)]`, append만 `[...default, append]`(main.ts:1699-1706).

### 8.2 세션 선택 규칙 `createSessionManager` (`main.ts:1380-1519`) [O]
우선순위 순:
1. `resume === true` → `undefined`(피커 경로에서 별도 처리).
2. `--fork <src>`: `--no-session`이면 `--fork requires session persistence`. `src`에 `/`, `\` 또는 `.jsonl` 접미가 있으면 경로로 보고 `SessionManager.forkFrom`; 아니면 ID 접두사로 `resolveResumableSession`, 없으면 `SessionNotFoundError`.
3. `--no-session` → `SessionManager.inMemory()`.
4. `--resume <arg>`: 경로형이면 `SessionManager.open(path, destination = --session-dir || dirname(path))`; ID형이면 해석, 없으면 `SessionNotFoundError`; 전역 스코프 매치이고 cwd가 다르면 포크 여부 프롬프트(`promptForkSession`), 거절 시 `SessionForkDeclinedError`.
5. `--continue` → `SessionManager.continueRecent`.
6. `--session-dir`만 있으면 새 세션을 그 디렉터리에 `SessionManager.create`.
7. `GJC_LIFECYCLE_REQUEST_ID`와 유효한 `GJC_SESSION_ID`가 있으면 `undefined`(SDK 측이 사전할당 ID로 새 세션 생성).
8. 설정 `autoResume`이 참이면 `continueRecent`; 이력이 있으면 `parsed.continue = true`로 표시(모델/사고수준을 CLI 기본으로 덮지 않게).
9. 기본: `SessionManager.create(cwd, managedDestination(cwd, agentDir))`.
`session.directoryMigration === "disabled"`면 마이그레이션 정책 `disabled`, 아니면 `copy-retain`(main.ts:1385).

### 8.3 `buildSessionOptions` (`main.ts:1580-1731`) [O]
- `options.cwd = parsed.cwd ?? getProjectDir()`; `--mcp-config` → `mcpConfigPath`; `--no-mcp` → `enableMcpAutoload=false`; `--provider-session-id` → `providerSessionId`.
- 모델: `--model` 있으면 `resolveCliModel({cliProvider,cliModel,modelRegistry,preferences})`. 경고는 stderr 노랑 `Warning: <w>`. 오류이고 `--provider` 없고 모델 문자열에 `:`가 없으면 `modelPattern = parsed.model`로 연기(확장이 등록할 수 있으므로); 아니면 stderr 빨강 오류 + `exit(1)`. 성공 시 `options.model` + 설정 모델 role `default` 덮어쓰기(`<resolved.selector ?? provider/id>`), `--thinking` 없고 해석된 thinkingLevel이 있으면 적용. `--model` 없고 `scopedModels` 있고 `--continue`/`--resume` 없음이면 기억된 `default` role과 일치하는 스코프 모델, 없으면 `scopedModels[0]`.
- `--thinking` > 스코프 첫 모델의 명시 thinking(이어하기 아닐 때).
- `--tools` → `toolNames`; `--no-tools`이면 `--tools` 지정이 있으면 그 목록, 없으면 `[]`. `--no-lsp` → `enableLsp=false`; `--no-rules` → `rules=[]`.
- 확장 발견은 항상 기본(`disableExtensionDiscovery=false`, `additionalExtensionPaths=[]`) — `--extension` 계열 플래그는 로컬에서 거부되므로.

---

## 9. 재구현 우선순위 (must / should / could)

| 우선순위 | 항목 | 근거 |
|---|---|---|
| **must** | 순차 인자 파서(§1.1): `--flag=value`, `--`, `@file`, 위치 메시지, 시작 `/login`·`/provider` 처리, 알 수 없는 플래그 → `Unknown option: <x>` | args.ts:138-415 |
| **must** | 플래그 표 전체와 오류 원문(§1.2), 상호배타 검사, 종료코드 2 + 사용법 출력 | args.ts:393-410; utils/cli.ts:491-500 |
| **must** | 모드 결정식(`resolveLaunchDisposition`) + `nonInteractiveError` 원문 | launch-disposition.ts:28-45 |
| **must** | print 모드 text/json 출력·종료코드(0/1/78), 헤더 줄, 이벤트 NDJSON, `agent_failed` 합성, EPIPE 무시 | print-mode.ts:241-421 |
| **must** | stdin 파이프 읽기·`@file` 처리·초기 메시지 조합(5MB/25MB 한도, `<file name=…>` 래핑) | main.ts:333-366; file-processor.ts; initial-message.ts |
| **must** | 서브커맨드 라우팅(`launch` 기본, `models`→`--list-models`, `resume` 별칭), `--version`(`gjc/0.20.0`), `--help` fast-path | cli-main.ts:369-529 |
| **must** | 세션 선택 우선순위(§8.2)와 시작 순서(§7.3)의 핵심: 설정 로드→인증→모델 해석→세션 매니저→세션 옵션→세션 생성→모드 실행 | main.ts:2108-2964 |
| **should** | `--list-models` 표 출력(canonical/provider 표, `formatNumber`, fuzzy 검색) | list-models.ts |
| **should** | `--export` HTML 내보내기 CLI(`Exported to: <path>`) | main.ts:2257-2269 |
| **should** | 루트 도움말 문서 레이아웃과 `fast-help` 문구 이식, 서브커맨드 도움말 `renderCommandHelp` | utils/cli.ts:292-386; fast-help.ts |
| **should** | `--worktree`/`-w` 파싱, 점유 검사 오류 원문 | launch-worktree.ts; launch.ts |
| **should** | 자격 선택자/`--api-key`/`--prefer-credential` 런타임 override 및 오류 메시지 | main.ts:2390-2442 |
| **should** | ACP 모드 진입(`gjc acp`, 허용 플래그 제한 메시지, `--acp-terminal-auth`) | acp.ts; main.ts:231-331 |
| **could** | `--tmux`/`GJC_LAUNCH_POLICY` 연동, bare `--resume` 피커 UI, `maybeAutoChdir`, 인터랙티브 부트스트랩 문구 | launch-tmux.ts; main.ts:1521-1569 |
| **could** | `sdk`/`daemon` 공개 패밀리의 JSON 도움말 문서(8192바이트 페이징) | public-command-help.ts |
| **could** | 나머지 서브커맨드(doctor, setup, plugin, update 등)의 개별 동작 — 영역별 후속 문서 | commands/*.ts, cli/*-cli.ts |
| **could** | 내부 진입점(managed owner, broker-hop, doctor worker, smoke-test, malloc 재실행, nofile 경고) | cli-ordinary.ts; cli-main.ts |

---

## 10. 미확인 항목 (unknown)

1. 세션 헤더 `version` 현재 값과 `--no-session`(인메모리) 세션에서 JSON 헤더 줄이 출력되는지 — `getHeader()`가 `null`을 반환하면 줄이 생략됨(print-mode.ts:257-258). 구현체 확인 필요(`CA/session/session-manager.ts`).
2. JSON 모드 이벤트 시퀀스의 실제 실행 로그(위 예시는 타입에서 추론, §4.3.2 [I]); `message_update` 발생 빈도·`agent_end.messages` 크기 등.
3. `resolveOptionalWorktreeName`의 유효 이름 판정 세부(launch-worktree.ts ~520-557 미열람), 워크트리 슬러그 `sanitizePathToken`·브랜치 검증 `validateBranchName` 규칙.
4. `--tmux` 실제 launch 플랜(세션명 생성, 소유자 수명주기, psmux/Windows 처리, 진단 문구) — launch-tmux.ts 1100줄 이후 대부분 미열람.
5. `applyStartupModelProfilesForRoot` / `resolveStartupModelRefreshSelectors` / `--mpreset`·`--default` 처리 세부 오류 메시지(main.ts:476-905) 미열람.
6. ACP 기본 설정 override 대상 목록(`ACP_DEFAULTED_SETTING_PATHS`, main.ts:~200-218)과 `runAcpMode` 프로토콜.
7. `classifyStartupUpdateRoute`/`checkForNewVersion`의 네트워크 동작과 출력(main.ts:127-218).
8. `runInteractiveMode` 내부(TUI 초기화, 변경로그 표시 `getChangelogForDisplay`, 온보딩 제안) 세부.
9. `sdk`/`daemon` 패밀리의 전체 문법·오류 JSON 스키마(public-command-errors.ts)와 `DAEMON_ACTION_TOKENS` 값 목록.
10. 개별 서브커맨드(`doctor`, `setup`, `config`, `plugin`, `update`, `session`, `harness`, `ultragoal` 등)의 플래그·출력 — 이 문서는 목록·목적·파일만 다룸.
11. `BUILTIN_TOOLS` 키 전체 목록(`--tools` 검증 기준; `CA/tools/index.ts`) — fast-help의 도구 목록 14종은 참고용일 뿐 [I].
12. `roundBelow`(utils/format.ts)의 정확한 반올림 규칙, `sanitizeText` 구현(출력에서 제거되는 제어문자 범위).
13. `isContextOverflow` 판정 규칙(packages/ai) 및 `resolveProviderSafetyStopHint` 문구.
14. 알 수 없는 서브커맨드가 `launch` 프롬프트로 해석됨(§2.1)은 레지스트리 부재로부터의 추론 [I]이며 실행으로 검증하지 않음. `agents|commit|ssh|worktree` 파일이 다른 경로(예: 슬래시 명령)에서 쓰이는지 [U].
15. 로컬 비대화형에서 `PI_*` 레거시 변수 전체 목록과 `.env` 프로젝트 로딩 우선순위(`$env` vs `Bun.env`) — `utils/env.ts` 상당 부분 미열람.
