"""서브커맨드(config·skills·session·quick-lane·models 별칭) 원본(gjc-0.20.0)·gjcn 대조.

사용: python3 -B parity/subcmd_probe.py [gjcn 실행 파일(기본 gjcn/target/debug/gjcn)] [사례 이름 부분문자열...]
각 사례를 원본·gjcn에서 새 격리 HOME(`/tmp/subcmd-<실행>-<사례>-<누구>/`, 작업 폴더는 `HOME/w`)로 돌려
stdout·stderr·종료 코드·만들어진 파일(config.yml 내용·권한)을 비교한다.
결과는 parity/out/subcmd/<사례>-{orig,gjcn,compare}.txt, 요약은 parity/out/subcmd/summary.txt.
환경: HOME·GJC_CODING_AGENT_DIR을 항상 격리 폴더로 고정하고 GJC_SESSION_* 등 운영 값은 지운다(운영 /root/.gjc를 건드리지 않는다).
tmux 사례는 전용 소켓(TMUX_TMPDIR 격리)에서 돌려 실제 tmux 서버와 섞이지 않는다.
"""
import difflib
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig", "gjc-0.20.0")
GJCN = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 and os.path.exists(sys.argv[1]) else os.path.join(ROOT, "gjcn", "target", "debug", "gjcn")
FILTERS = [a for a in sys.argv[1:] if not os.path.exists(a)]
OUT = os.path.join(ROOT, "parity", "out", "subcmd")
RUN_ID = os.environ.get("SUBCMD_RUN", "1")
# 운영 값이 새지 않게 환경을 처음부터 만든다.
BASE_ENV = {"PATH": os.environ["PATH"], "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off", "LANG": "C.UTF-8"}

VALID_CONFIG = "theme:\n  dark: titanium\nedit:\n  mode: hashline\nretry:\n  maxRetries: 7\n"
BAD_CONFIG = "bogus: 1\nhideThinkingBlock: maybe\nretry:\n  maxRetries: \"12\"\nunknownGroup:\n  inner: true\n"
OLD_CONFIG = "theme: dark\nask:\n  timeout: 30000\nqueueMode: all\n"

# (이름, 인자, 선택: {"files": {HOME 기준 경로: 내용}, "env": {...}, "tmux": 세션 이름 목록})
SCENARIOS = []


def sc(name, args, **opt):
    SCENARIOS.append((name, args, opt))


# 도움말·구문 오류
for cmd in ("config", "skills", "session", "quick-lane"):
    sc(f"help-{cmd}", [cmd, "--help"])
    sc(f"helpshort-{cmd}", [cmd, "-h"])
sc("skills-noaction", ["skills"])
sc("config-unknown-flag", ["config", "--foo"])
sc("config-bad-action", ["config", "bogus"])
sc("config-json-value", ["config", "list", "--json=1"])
sc("skills-bad-source", ["skills", "discover", "--source", "bad"])
sc("skills-bad-limit", ["skills", "discover", "--limit", "abc"])
sc("skills-missing-value", ["skills", "discover", "--query"])
sc("skills-ambiguous", ["skills", "discover", "--source", "--json"])
sc("skills-short-group", ["skills", "list", "-jx"])
sc("session-unknown-flag", ["session", "list", "--bogus"])
sc("quick-missing-action", ["quick-lane"])
sc("quick-bad-action", ["quick-lane", "bogus", "x"])
sc("quick-missing-text", ["quick-lane", "classify"])
# 루트 명령(도움말·버전·인자 오류). 원본 cli-main.ts의 빠른 길과 cli/args.ts 파서. 모델을 부르는 길은 넣지 않는다.
for nm, a in [
    ("help", ["--help"]), ("h", ["-h"]), ("word", ["help"]), ("after-word", ["hello", "--help"]), ("after-value", ["--model", "x", "--help"]),
    ("after-missing-value", ["--model", "--help"]), ("after-flags", ["-c", "--no-mcp", "--help"]), ("worktree-short", ["-w", "--help"]),
    ("worktree-long", ["--worktree=x", "--help"]), ("launch", ["launch", "--help"]), ("launch-h", ["launch", "-h"]), ("models", ["models", "--help"]),
    ("models-term", ["models", "x", "--help"]), ("list-models", ["--list-models", "--help"]), ("thinking", ["--thinking", "xx", "--help"]),
    ("acp-mode", ["--mode", "acp", "--help"]), ("both", ["-h", "-v"]), ("both-rev", ["-v", "-h"]), ("unknown-before", ["--bogus", "--help"]),
]:
    sc(f"root-help-{nm}", a)
for nm, a in [
    ("long", ["--version"]), ("short", ["-v"]), ("word", ["hello", "-v"]), ("after-print", ["-p", "-v"]), ("launch-short", ["launch", "-v"]),
    ("launch-long", ["launch", "--version"]), ("inline", ["--version=1"]), ("unknown-before", ["--foo", "--version"]), ("grouped", ["-pv"]),
    ("grouped-help", ["-ph"]), ("short-inline", ["-v=x"]),
]:
    sc(f"root-version-{nm}", a)
sc("root-help-no-color", ["--help"], env={"NO_COLOR": "1"})
sc("root-help-force-color", ["--help"], env={"FORCE_COLOR": "1", "TERM": "xterm-256color"})
sc("root-help-narrow", ["--help"], env={"COLUMNS": "40"})
sc("root-help-wide", ["--help"], env={"COLUMNS": "400"})
sc("root-launch-help-narrow", ["launch", "--help"], env={"COLUMNS": "20"})
sc("root-error-narrow", ["--bogus"], env={"COLUMNS": "20", "NO_COLOR": "1"})
for nm, a in [
    ("unknown-long", ["--bogus"]), ("unknown-short", ["-x"]), ("unknown-inline", ["--bogus=1"]), ("unknown-dash", ["-"]),
    ("unknown-launch", ["launch", "--bogus"]), ("unknown-then-bad-thinking", ["--no-session", "--bogus", "--thinking", "foo"]),
    ("hook", ["--hook", "a"]), ("extension", ["--extension", "a"]), ("extension-short", ["-e", "a"]), ("no-extensions", ["--no-extensions"]),
    ("skills", ["--skills", "a"]), ("missing-model", ["--model"]), ("model-then-flag", ["--model", "-p"]), ("missing-thinking", ["--thinking"]),
    ("bad-thinking", ["--thinking", "foo"]), ("inherit-thinking", ["--thinking", "inherit"]), ("ultra-thinking", ["--thinking", "ultra"]),
    ("twice-thinking", ["--thinking", "low", "--thinking", "low"]), ("missing-mode", ["--mode"]), ("bad-mode", ["--mode", "foo"]),
    ("removed-mode", ["--mode", "rpc"]), ("removed-mode-bridge", ["--mode=bridge"]), ("missing-credential", ["--credential"]),
    ("missing-prefer", ["--prefer-credential"]), ("missing-mcp-config", ["--mcp-config"]), ("relative-mcp-config", ["--mcp-config", "rel"]),
    ("missing-clipboard", ["--clipboard-transport"]), ("bad-clipboard", ["--clipboard-transport", "x"]), ("missing-clipboard-host", ["--clipboard-ssh-host"]),
    ("bad-clipboard-host", ["--clipboard-ssh-host", "a b"]), ("bad-clipboard-host-dot", ["--clipboard-ssh-host", ".x"]), ("missing-fork", ["--fork"]),
    ("missing-export", ["--export"]), ("missing-session-dir", ["--session-dir"]), ("missing-scope", ["--scope"]), ("bad-scope", ["--scope", "x"]),
    ("scope-without-master", ["--scope", "pwd"]), ("scope-conflict", ["--master", "--scope", "pwd", "--scope", "repo"]), ("default-alone", ["--default"]),
    ("cred-and-prefer", ["--credential", "a", "--prefer-credential", "b"]), ("key-and-prefer", ["--api-key", "k", "--prefer-credential", "b"]),
    ("mcp-and-no-mcp", ["--mcp-config", "/x", "--no-mcp"]), ("no-mcp-and-mcp", ["--no-mcp", "--mcp-config", "/x"]),
    ("mcp-twice", ["--mcp-config", "/x", "--mcp-config", "/y"]), ("mcp-with-list", ["--mcp-config", "/x", "--list-models"]),
    ("mcp-with-export", ["--mcp-config", "/x", "--export", "f"]), ("missing-tools", ["--tools"]), ("missing-plan", ["--plan"]),
    ("missing-mpreset", ["--mpreset"]), ("missing-provider", ["--provider"]), ("missing-models", ["--models"]), ("missing-provider-session-id", ["--provider-session-id"]),
    ("missing-api-key", ["--api-key"]), ("missing-system-prompt", ["--system-prompt"]), ("system-prompt-dash", ["--system-prompt", "-x"]),
    ("missing-append", ["--append-system-prompt"]), ("list-models-bogus", ["--list-models", "--bogus"]), ("master-bogus", ["--master", "--bogus"]),
    ("bad-scope-master", ["--scope", "x", "--master"]),
]:
    sc(f"root-error-{nm}", a)
sc("root-bare-resume-short", ["-r"])
sc("root-bare-resume-alias", ["resume"])
sc("root-bare-resume-session", ["--session"])
sc("root-bare-resume-dash", ["--resume", "-p"])
sc("root-bare-resume-continue", ["-r", "--continue"])
sc("root-bare-resume-fork", ["-r", "--fork", "x"])
sc("root-bare-resume-nosession", ["-r", "--no-session"])
sc("root-master-noninteractive", ["--master"])
sc("root-no-prompt", [])
sc("root-launch-no-prompt", ["launch"])
sc("root-no-skills", ["--no-skills"])
sc("root-acp-bogus", ["acp", "--bogus"])
sc("root-acp-help", ["acp", "--help"])
sc("root-acp-bad-thinking", ["acp", "--thinking", "foo"])
# ACP 시작은 원본이 거주 캐시·사이드카 소유자 파일을 만든다(ACP 런타임 부수 효과) — 출력만 비교한다.
sc("root-acp-unknown-flags", ["--mode", "acp", "--bogus", "-x"], nofiles=True)
sc("root-acp-hook", ["--mode", "acp", "--hook", "a"], nofiles=True)
sc("root-acp-unsupported-list", ["--mode", "acp", "--no-session", "--tools", "read", "--system-prompt", "x", "--continue"])
sc("root-acp-no-extensions", ["--mode", "acp", "--no-extensions"], nofiles=True)

# config
sc("config-path", ["config", "path"])
sc("config-list-fresh", ["config", "list"])
sc("config-list-json-fresh", ["config", "list", "--json"])
sc("config-get-fresh", ["config", "get", "theme.dark"])
sc("config-get-json", ["config", "get", "retry.maxRetries", "--json"])
sc("config-get-bool", ["config", "get", "hideThinkingBlock"])
sc("config-get-unknown", ["config", "get", "no.such"])
sc("config-get-nokey", ["config", "get"])
sc("config-set-nokey", ["config", "set"])
sc("config-set-novalue", ["config", "set", "theme.dark"])
sc("config-reset-nokey", ["config", "reset"])
sc("config-set-unknown", ["config", "set", "no.such", "1"])
sc("config-set-str", ["config", "set", "theme.dark", "titanium"])
sc("config-set-json", ["config", "set", "theme.dark", "titanium", "--json"])
sc("config-set-multiword", ["config", "set", "theme.dark", "a", "b", "c"])
sc("config-set-bool", ["config", "set", "hideThinkingBlock", "yes"])
sc("config-set-bool-bad", ["config", "set", "hideThinkingBlock", "maybe"])
sc("config-set-num", ["config", "set", "retry.maxRetries", "5"])
sc("config-set-num-bad", ["config", "set", "retry.maxRetries", "abc"])
sc("config-set-num-range", ["config", "set", "retry.maxRetries", "-1"])
sc("config-set-enum", ["config", "set", "edit.mode", "replace"])
sc("config-set-enum-bad", ["config", "set", "edit.mode", "zzz"])
sc("config-set-array", ["config", "set", "enabledModels", "[\"a/b\",\"c\"]"])
sc("config-set-array-bad", ["config", "set", "enabledModels", "nope"])
sc("config-set-record", ["config", "set", "modelRoles", "{\"default\":\"x/y\"}"])
sc("config-set-record-bad", ["config", "set", "modelRoles", "[1]"])
sc("config-reset", ["config", "reset", "theme.dark"], files={".gjc/agent/config.yml": VALID_CONFIG})
sc("config-reset-json", ["config", "reset", "edit.mode", "--json"], files={".gjc/agent/config.yml": VALID_CONFIG})
sc("config-set-existing", ["config", "set", "edit.mode", "replace"], files={".gjc/agent/config.yml": VALID_CONFIG})
sc("config-list-existing", ["config", "list"], files={".gjc/agent/config.yml": VALID_CONFIG})
sc("config-get-existing", ["config", "get", "theme.dark"], files={".gjc/agent/config.yml": VALID_CONFIG})
sc("config-get-old-migrate", ["config", "get", "theme.dark"], files={".gjc/agent/config.yml": OLD_CONFIG})
sc("config-get-old-light", ["config", "get", "theme.light"], files={".gjc/agent/config.yml": OLD_CONFIG})
sc("config-get-old-ask", ["config", "get", "ask.timeout"], files={".gjc/agent/config.yml": OLD_CONFIG})
sc("config-doctor-fresh", ["config", "doctor"])
sc("config-doctor-json-fresh", ["config", "doctor", "--json"])
sc("config-doctor-bad", ["config", "doctor"], files={".gjc/agent/config.yml": BAD_CONFIG})
sc("config-doctor-bad-json", ["config", "doctor", "--json"], files={".gjc/agent/config.yml": BAD_CONFIG})
sc("config-get-coerced", ["config", "get", "retry.maxRetries"], files={".gjc/agent/config.yml": BAD_CONFIG})
sc("config-get-invalid", ["config", "get", "hideThinkingBlock"], files={".gjc/agent/config.yml": BAD_CONFIG})
sc("config-set-badyaml", ["config", "set", "edit.mode", "replace"], files={".gjc/agent/config.yml": "a: [unclosed\n"})
sc("config-doctor-badyaml", ["config", "doctor"], files={".gjc/agent/config.yml": "a: [unclosed\n"})
sc("config-set-future", ["config", "set", "edit.mode", "replace"], files={".gjc/agent/config.yml": "configSchemaVersion: 9\nedit:\n  mode: hashline\n"})
sc("config-get-secret", ["config", "get", "providers.exaApiKey"], files={".gjc/agent/config.yml": "providers:\n  exaApiKey: sk-123\n"})
sc("config-get-secret-shown", ["config", "get", "providers.exaApiKey", "--show-secrets"], files={".gjc/agent/config.yml": "providers:\n  exaApiKey: sk-123\n"})
sc("config-list-secret", ["config", "list", "--json"], files={".gjc/agent/config.yml": "providers:\n  exaApiKey: sk-123\n"})
sc("config-project-layer", ["config", "get", "edit.mode"], files={"w/.gjc/settings.json": "{\"edit\":{\"mode\":\"replace\"}}"})
sc("config-init-xdg", ["config", "init-xdg"])
# 설정 계층 병합(원본 `#mergeSettingsLayers`·`#loadProjectSettings`): 전역 config.yml < 프로젝트 레이어 < 오버라이드.
MG = {".gjc/agent/config.yml": "edit:\n  mode: hashline\nretry:\n  enabled: false\n  maxRetries: 5\nenabledModels: [a, b]\nui:\n  language: en\ndisabledExtensions: [x]\nnotifications:\n  enabled: true\n"}
for nm, key, files in [
    ("both-files", "edit.mode", {"w/.gjc/settings.json": '{"edit":{"mode":"replace"}}', "w/.gjc/config.yml": "edit:\n  mode: patch\n"}),
    ("deep", "retry.maxRetries", {"w/.gjc/config.yml": "retry:\n  maxRetries: 2\n"}),
    ("array", "enabledModels", {"w/.gjc/config.yml": "enabledModels: [c]\n"}),
    ("global-only", "ui.language", {"w/.gjc/config.yml": "ui:\n  language: ko\n"}),
    ("denied", "disabledExtensions", {"w/.gjc/config.yml": "disabledExtensions: []\n"}),
    ("notif", "notifications.enabled", {"w/.gjc/config.yml": "notifications:\n  enabled: false\n  terminalBell: true\n"}),
    ("flat-dotted", "edit.mode", {"w/.gjc/settings.json": '{"edit.mode":"replace"}'}),
    ("flat-dotted-yml", "edit.mode", {"w/.gjc/config.yml": "edit.mode: replace\n"}),
    ("auth-pin", "auth.credentialPins", {"w/.gjc/config.yml": "auth:\n  credentialPins: {a: b}\n  other: 1\n"}),
    ("clip-scalar", "clipboard.transport", {".gjc/agent/config.yml": "clipboard:\n  transport: osc52\n", "w/.gjc/config.yml": "clipboard: 3\n"}),
    ("bad-project-yml", "edit.mode", {"w/.gjc/config.yml": "edit: [unclosed\n"}),
    ("project-list", "retry.maxRetries", {"w/.gjc/config.yml": "- a\n"}),
    ("deep-keep", "retry.enabled", {"w/.gjc/config.yml": "retry:\n  maxRetries: 2\n"}),
    ("notif-bell", "notifications.terminalBell", {"w/.gjc/config.yml": "notifications:\n  enabled: false\n  terminalBell: true\n"}),
    ("claude-dir", "edit.mode", {"w/.claude/settings.json": '{"edit":{"mode":"replace"}}'}),
    ("legacy-theme", "theme.dark", {"w/.gjc/config.yml": "theme:\n  dark: dark\n"}),
]:
    sc(f"config-merge-{nm}", ["config", "get", key, "--json"], files={**MG, **files})
sc("config-merge-parent", ["config", "get", "edit.mode"], files={**MG, "w/.gjc/config.yml": "edit:\n  mode: patch\n", "w/sub/x": ""}, sub="/sub")
sc("config-merge-list", ["config", "list", "--json"], files={**MG, "w/.gjc/config.yml": "retry:\n  maxRetries: 2\nedit:\n  mode: patch\n"})

# skills
sc("skills-list", ["skills", "list"])
sc("skills-list-json", ["skills", "list", "--json"])
sc("skills-read-noname", ["skills", "read"])
sc("skills-read-unknown", ["skills", "read", "nope"])
sc("skills-read-ralplan", ["skills", "read", "ralplan"])
sc("skills-discover", ["skills", "discover"])
sc("skills-discover-json", ["skills", "discover", "--json"])
sc("skills-discover-query", ["skills", "discover", "--query", "plan"])
sc("skills-discover-limit", ["skills", "discover", "--limit", "1", "--offset", "1"])
sc("skills-discover-user", ["skills", "discover", "--source", "user"], files={".gjc/agent/skills/mine/SKILL.md": "---\nname: mine\ndescription: My skill\n---\nbody\n"})
sc("skills-discover-project", ["skills", "discover", "--source", "project", "--json"], files={"w/.gjc/skills/proj/SKILL.md": "---\nname: proj\ndescription: Project skill\n---\nbody\n"})
# session(전용 tmux 소켓)
sc("session-list-empty", ["session", "list"])
sc("session-default", ["session"])
sc("session-list-json-empty", ["session", "list", "--json"])
sc("session-status-nameless", ["session", "status"])
sc("session-status-missing", ["session", "status", "nope"])
sc("session-status-missing-json", ["session", "status", "nope", "--json"])
sc("session-bogus", ["session", "bogus"])
sc("session-bogus-json", ["session", "bogus", "--json"])
sc("session-bogus-named", ["session", "bogus", "x"])
sc("session-remove-missing", ["session", "remove", "nope"])
sc("session-attach-missing", ["session", "attach", "nope"])
sc("session-list-tagged", ["session", "list"], tmux=[("gjc-a", True), ("plain", False)])
sc("session-list-tagged-json", ["session", "list", "--json"], tmux=[("gjc-a", True), ("gjc-b", True), ("plain", False)])
sc("session-status-tagged", ["session", "status", "gjc-a"], tmux=[("gjc-a", True), ("plain", False)])
sc("session-status-tagged-json", ["session", "status", "gjc-a", "--json"], tmux=[("gjc-a", True)])
sc("session-status-untagged", ["session", "status", "plain"], tmux=[("gjc-a", True), ("plain", False)])
sc("session-status-untagged-json", ["session", "status", "plain", "--json"], tmux=[("plain", False)])
sc("session-remove-live", ["session", "remove", "gjc-a"], tmux=[("gjc-a", True)])
sc("session-remove-live-json", ["session", "rm", "gjc-a", "--json"], tmux=[("gjc-a", True)])
# quick-lane
for i, text in enumerate([
    "add validation to processKeywordDetector",
    "fix src/hooks/bridge.ts",
    "autoresearch the caching layer",
    "refactor the entire architecture across all modules",
    "make it better",
    "rename the variable foo to bar in utils.ts",
    "삭제 migration 전체 시스템",
    "   ",
]):
    sc(f"quick-text-{i}", ["quick-lane", "classify", text])
    sc(f"quick-json-{i}", ["quick-lane", "classify", "--json", text])
sc("quick-multiword", ["quick-lane", "classify", "fix", "the", "bug", "in", "src/a.ts"])
# models 별칭(모델 목록은 llama.cpp 127.0.0.1:8080 탐색을 포함한다)
sc("models-alias", ["models"])
sc("models-alias-pattern", ["models", "claude-opus-4-8"], env={"ANTHROPIC_API_KEY": "x"})
sc("list-models", ["--list-models"])
sc("models-alias-nomatch", ["models", "zzzzqq"], env={"ANTHROPIC_API_KEY": "x"})
sc("models-alias-direct-pattern", ["--list-models", "claude-opus-4-8"], env={"ANTHROPIC_API_KEY": "x"})


SID = "0123456789abcdef"
H64 = "a" * 64
OLDSESS = '{"type":"session","version":3,"id":"%s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/nowhere"}\n' % SID


def sc_gc(name, args, **opt):
    sc("gc-" + name, ["gc", *args], **opt)


# gc(격리 TMPDIR·TMUX_TMPDIR; --prune은 시드한 격리 폴더에서만)
sc_gc("help", ["--help"])
sc_gc("help-short", ["-h"])
sc_gc("unknown-flag", ["--bogus"])
sc_gc("dry", [])
sc_gc("json", ["--json"])
sc_gc("prune-empty", ["--prune"])
sc_gc("disk", ["--disk"])
sc_gc("disk-json", ["--disk", "--json"], sortjson=True)
sc_gc("disk-prune", ["--disk", "--prune"])
sc_gc("empty-noroots", ["--empty-delete"])
sc_gc("empty-badroot", ["--empty-delete", "--root", "relative"])
sc_gc("empty-missing", ["--empty-delete", "--root", "/tmp/definitely-missing-gc-root"])
sc_gc("empty-manifest-bad", ["--empty-delete", "--manifest", "/tmp/definitely-missing-gc-manifest"])
SESS_FILES = {".gjc/agent/sessions/--nowhere--/2024-01-01T00-00-00-000Z_%s.jsonl" % SID: OLDSESS, ".gjc/agent/blobs/" + H64: "x", "w/x": ""}
AGE = {".gjc/agent/sessions/--nowhere--/2024-01-01T00-00-00-000Z_%s.jsonl" % SID: 400, ".gjc/agent/blobs/" + H64: 400}
sc_gc("disk-seeded", ["--disk"], files=SESS_FILES, age=AGE)
sc_gc("disk-seeded-json", ["--disk", "--json"], files=SESS_FILES, age=AGE, sortjson=True)
sc_gc("disk-seeded-prune", ["--disk", "--prune"], files=SESS_FILES, age=AGE)
sc_gc("disk-natives", ["--disk", "--json"], files={".gjc/natives/0.20.0/a": "aa", ".gjc/natives/0.1.0/a": "aa", ".gjc/natives/0.2.0/a": "aa", ".gjc/natives/0.3.0/a": "aa", ".gjc/natives/0.4.0/a": "aa", ".gjc/backups/old/x": "b"}, age={".gjc/backups/old": 90}, realnatives=True, sortjson=True, drop_running_native=True)
sc_gc("local-roots", [], files={"tmp/gjc-local/abc/x": "1"})
sc_gc("local-roots-prune", ["--prune"], files={"tmp/gjc-local/abc/x": "1"}, age={"tmp/gjc-local/abc": 3})
sc_gc("tmux-live", [], tmux=[("gjc-a", True), ("plain", False)])
sc_gc("tmux-live-json", ["--json"], tmux=[("gjc-a", True)])
sc_gc("tmux-prune", ["--prune"], tmux=[("gjc-a", True)])
TERM_MARK = '{"schema_version":1,"session_id":"sid1","state":"completed","cwd":"{HOME}/w","workdir":"{HOME}/w","session_file":null}'
TERM_OPTS = {"@gjc-project": "{HOME}/w", "@gjc-session-id": "sid1", "@gjc-session-state-file": "{HOME}/w/state.json", "@gjc-branch": "main"}
sc_gc("tmux-terminal", [], files={"w/state.json": TERM_MARK}, tmux=[("gjc-t", True, {"dead": True, "options": TERM_OPTS}), ("gjc-b", True, {"dead": True})])
sc_gc("tmux-terminal-json", ["--json"], files={"w/state.json": TERM_MARK}, tmux=[("gjc-t", True, {"dead": True, "options": TERM_OPTS})])
sc_gc("tmux-terminal-prune", ["--prune"], files={"w/state.json": TERM_MARK}, tmux=[("gjc-t", True, {"dead": True, "options": TERM_OPTS}), ("gjc-live", True)])
# zfs의 readdir 순서는 폴더마다 다른 해시 순서라 원본도 실행마다 같은 폴더 쌍의 순서가 달라진다: 이 사례만 연속한 `  [` 줄을 정렬해 비교한다.
sc_gc("local-marker-prune", ["--prune"], files={"tmp/gjc-local/abc/.gjc-local-legacy-migrated-v1": "1", "tmp/gjc-local/def/x": "1"}, age={"tmp/gjc-local/abc": 3}, sortlines=True)
sc_gc("local-marker", ["--json"], files={"tmp/gjc-local/abc/.gjc-local-legacy-migrated-v1": "1"}, age={"tmp/gjc-local/abc": 3})

# session create/remove/force-close(감독자 없는 가짜 gjc 창)
CREATE_ENV = {"GJC_TMUX_SESSION": "gjc-new"}
sc("session-create", ["session", "create"], env=CREATE_ENV, shim=True, post=[["session", "list"], ["session", "status", "gjc-new", "--json"]])
sc("session-create-json", ["session", "create", "--json"], env=CREATE_ENV, shim=True, post=[["session", "list", "--json"]])
sc("session-create-dup", ["session", "create"], env={"GJC_TMUX_SESSION": "gjc-a"}, shim=True, tmux=[("gjc-a", True)])
sc("session-create-dup-json", ["session", "create", "--json"], env={"GJC_TMUX_SESSION": "gjc-a"}, shim=True, tmux=[("gjc-a", True)])
sc("session-create-remove", ["session", "create"], env=CREATE_ENV, shim=True, post=[["session", "remove", "gjc-new"], ["session", "list"]])
sc("session-create-force-close", ["session", "create"], env=CREATE_ENV, shim=True, post=[["session", "force-close", "gjc-new"], ["session", "list"]])
sc("session-create-force-close-json", ["session", "create"], env=CREATE_ENV, shim=True, post=[["session", "force-close", "gjc-new", "--json"], ["session", "list", "--json"]])
sc("session-create-force-close-badid", ["session", "create"], env=CREATE_ENV, shim=True, post=[["session", "force-close", "gjc-new", "--session-id", "nope"], ["session", "list"]])
sc("session-force-close-missing", ["session", "force-close", "nope"])
sc("session-force-close-missing-json", ["session", "force-close", "nope", "--json"])
sc("session-force-close-untagged", ["session", "force-close", "plain"], tmux=[("plain", False)])
sc("session-force-close-nometa", ["session", "force-close", "gjc-a"], tmux=[("gjc-a", True)])
sc("session-force-close-noname", ["session", "force-close"])
sc("session-remove-idle", ["session", "remove", "gjc-d"], tmux=[("gjc-d", True, {"dead": True})])
sc("session-remove-idle-json", ["session", "remove", "gjc-d", "--json"], tmux=[("gjc-d", True, {"dead": True})])
sc("session-remove-untagged", ["session", "remove", "plain"], tmux=[("plain", False)])
sc("session-rm-alias-idle", ["session", "rm", "gjc-d"], tmux=[("gjc-d", True, {"dead": True}), ("gjc-e", True)], post=[["session", "list"]])


sc("session-attach-ok", ["session", "attach", "gjc-a"], tmux=[("gjc-a", True)], attach="detach")
sc("session-attach-untagged", ["session", "attach", "plain"], tmux=[("plain", False)], attach="detach")
sc("session-attach-missing-live", ["session", "attach", "nope"], tmux=[("gjc-a", True)], attach="detach")


# completion
sc("help-completion", ["completion", "--help"])
sc("completion-text", ["completion"])
sc("completion-fig", ["completion", "fig"])
sc("completion-json", ["completion", "--json"])
sc("completion-bad-target", ["completion", "zsh"])
sc("completion-dir-noinstall", ["completion", "--dir", "x"])
sc("completion-force-noinstall", ["completion", "--force"])
sc("completion-install", ["completion", "--install"])
sc("completion-install-json", ["completion", "--install", "--json"])
sc("completion-install-dir", ["completion", "--install", "--dir", "out/specs"])
sc("completion-install-dir-json", ["completion", "fig", "--install", "--dir", "out/specs", "--json"])
sc("completion-install-foreign", ["completion", "--install"], files={".fig/autocomplete/build/index.js": "export default ['git'];\n"})
sc("completion-install-foreign-force", ["completion", "--install", "--force"], files={".fig/autocomplete/build/index.js": "export default ['git'];\n"})
sc("completion-install-listed", ["completion", "--install", "--json"], files={".fig/autocomplete/build/index.js": "export default ['gjc', 'git'];\n"})
sc("completion-install-stale", ["completion", "--install", "--json"], files={".fig/autocomplete/build/index.js": "// Generated by gjc completion inshellisense\n\nexport default [];\n"})
sc("completion-install-current", ["completion", "--install", "--json"], post=[["completion", "--install", "--json"]])
sc("completion-install-blocked", ["completion", "--install", "--dir", "blocker/sub"], files={"w/blocker": "file"})


# mcp: 설정 파일(mcp.json)만 쓰고 읽는다(서버에 연결하지 않는다).
MCP_USER = ".gjc/agent/mcp.json"
MCP_FILE = '{"mcpServers":{"zeta":{"type":"stdio","command":"npx","args":["-y","pkg","--api-key","sk-1","TOKEN=abc","plain"],"env":{"A":"1","B":"2"}},"Alpha":{"type":"http","url":"https://u:p@h.test/a/b?token=1&x=2&x=3#frag","headers":{"Authorization":"Bearer x"},"timeout":5000},"off":{"command":"x","enabled":false},"nolo":{"command":"y","autoload":false,"auth":{"type":"oauth","credentialId":"c1","tokenUrl":"https://t.test/tok","clientId":"i","clientSecret":"s"},"oauth":{"clientId":"i","redirectUri":"http://localhost:1/cb","callbackPort":1,"callbackPath":"/cb"}},"dis":{"command":"z"},"10":{"command":"n10"},"2":{"command":"n2"}},"disabledServers":["dis"],"extra":{"keep":true}}'
for cmd in ("mcp",):
    sc(f"help-{cmd}", [cmd, "--help"])
    sc(f"helpshort-{cmd}", [cmd, "-h"])
sc("mcp-help-after-dashdash", ["mcp", "list", "--", "--help"])
sc("mcp-help-after-add", ["mcp", "add", "x", "y", "--help"])
sc("mcp-default-list-empty", ["mcp"])
sc("mcp-list-empty", ["mcp", "list"])
sc("mcp-list-empty-json", ["mcp", "list", "--json"])
sc("mcp-list-empty-project", ["mcp", "list", "--project"])
sc("mcp-list-file", ["mcp", "list"], files={MCP_USER: MCP_FILE})
sc("mcp-list-file-json", ["mcp", "list", "-j"], files={MCP_USER: MCP_FILE})
sc("mcp-list-project", ["mcp", "list", "--project"], files={"w/.gjc/mcp.json": MCP_FILE})
sc("mcp-list-project-json", ["mcp", "--project", "list", "--json"], files={"w/.gjc/mcp.json": MCP_FILE})
sc("mcp-bad-action", ["mcp", "bogus"])
sc("mcp-unknown-flag", ["mcp", "list", "--bogus"])
sc("mcp-bad-type", ["mcp", "add", "a", "--type", "bogus"])
sc("mcp-bad-sharing", ["mcp", "add", "a", "x", "--sharing", "no"])
sc("mcp-bad-timeout", ["mcp", "add", "a", "x", "--timeout", "abc"])
sc("mcp-dash-arg", ["mcp", "add", "a", "npx", "-y", "pkg"])
sc("mcp-extra-positional-list", ["mcp", "list", "a", "b", "c"])
sc("mcp-add-noname", ["mcp", "add"])
sc("mcp-add-nocommand", ["mcp", "add", "a"])
sc("mcp-add-nocommand-flag", ["mcp", "add", "a", "--type", "stdio"])
sc("mcp-add-nourl", ["mcp", "add", "a", "--type", "http"])
sc("mcp-add-nourl-sse", ["mcp", "add", "a", "--type", "sse"])
sc("mcp-add-badname", ["mcp", "add", "bad name", "x"])
sc("mcp-add-longname", ["mcp", "add", "x" * 101, "x"])
sc("mcp-add-badenv", ["mcp", "add", "a", "x", "--env", "FOO"])
sc("mcp-add-emptyenvkey", ["mcp", "add", "a", "x", "--env", "=v"])
sc("mcp-add-badheader", ["mcp", "add", "a", "--url", "https://h.test", "--header", "X"])
sc("mcp-add-stdio", ["mcp", "add", "ctx", "npx", "--arg=-y", "--arg", "@upstash/context7-mcp"], post=[["mcp", "list"]])
sc("mcp-add-stdio-json", ["mcp", "add", "ctx", "npx", "--arg=x", "--env", "API_KEY=sk-9", "--env", "PLAIN=1", "--cwd", "/tmp", "--timeout", "4000", "--json"])
sc("mcp-add-command-flag", ["mcp", "add", "ctx", "--command", "node", "ignored", "also"], post=[["mcp", "list", "--json"]])
sc("mcp-add-empty-command-flag", ["mcp", "add", "ctx", "--command="])
sc("mcp-add-http", ["mcp", "add", "docs", "--type", "http", "--url", "https://example.test/mcp?key=1", "--header", "Authorization=Bearer_TOKEN"])
sc("mcp-add-url-implies-http", ["mcp", "add", "docs", "--url", "https://example.test/mcp", "--json"])
sc("mcp-add-url-positional", ["mcp", "add", "docs", "--type", "sse", "http://localhost:8080/sse", "--shared", "--json"])
sc("mcp-add-sse-timeout", ["mcp", "add", "docs", "--type", "sse", "--url", "http://u:p@localhost:8080/", "--timeout", "100", "--sharing", "shared"], post=[["mcp", "list", "--json"]])
sc("mcp-add-project", ["mcp", "add", "ctx", "npx", "--project", "--arg", "x"], post=[["mcp", "list", "--project"], ["mcp", "list"]])
sc("mcp-add-exists", ["mcp", "add", "zeta", "other"], files={MCP_USER: MCP_FILE})
sc("mcp-add-exists-json", ["mcp", "add", "zeta", "other", "--json"], files={MCP_USER: MCP_FILE})
sc("mcp-add-exists-disabled", ["mcp", "add", "off", "other", "--json"], files={MCP_USER: MCP_FILE})
sc("mcp-add-force", ["mcp", "add", "zeta", "other", "--force"], files={MCP_USER: MCP_FILE}, post=[["mcp", "list", "--json"]])
sc("mcp-add-force-new", ["mcp", "add", "fresh", "other", "--force", "--json"], files={MCP_USER: MCP_FILE})
sc("mcp-add-into-disabled", ["mcp", "add", "dis", "other", "--force", "--json"], files={MCP_USER: MCP_FILE})
sc("mcp-add-keeps-schema", ["mcp", "add", "n", "x"], files={MCP_USER: '{"$schema":"custom","mcpServers":{},"zz":1}'})
sc("mcp-add-no-servers-key", ["mcp", "add", "n", "x"], files={MCP_USER: '{"other":1}'})
sc("mcp-add-numeric-names", ["mcp", "add", "5", "x"], files={MCP_USER: MCP_FILE}, post=[["mcp", "list", "--json"]])
sc("mcp-remove-noname", ["mcp", "remove"])
sc("mcp-remove-missing", ["mcp", "remove", "zz"])
sc("mcp-remove-missing-file", ["mcp", "remove", "zz"], files={MCP_USER: MCP_FILE})
sc("mcp-remove", ["mcp", "remove", "zeta"], files={MCP_USER: MCP_FILE})
sc("mcp-remove-json", ["mcp", "remove", "Alpha", "--json"], files={MCP_USER: MCP_FILE})
sc("mcp-remove-project", ["mcp", "remove", "nolo", "--project"], files={"w/.gjc/mcp.json": MCP_FILE})
sc("mcp-remove-last", ["mcp", "remove", "a"], files={MCP_USER: '{"mcpServers":{"a":{"command":"x"}}}'}, post=[["mcp", "list"]])
sc("mcp-list-badjson", ["mcp", "list"], files={MCP_USER: "{bad"})
for i, bad in enumerate(['{"a":1,}', "[1,2", "nope", '{"a":', "{'a':1}", '{"a" 1}', '{"a":1}}', '{"a":tru}', '{"a":"x', '[1,]', '{"a":-}', '{"a":01}']):
    sc(f"mcp-list-badjson-{i}", ["mcp", "list"], files={MCP_USER: bad})
sc("mcp-list-emptyfile", ["mcp", "list"], files={MCP_USER: ""})
sc("mcp-add-badjson", ["mcp", "add", "a", "x"], files={MCP_USER: "{bad"})
sc("mcp-list-no-servers", ["mcp", "list"], files={MCP_USER: '{"other":1}'})
sc("mcp-list-bad-config-fields", ["mcp", "list", "--json"], files={MCP_USER: '{"mcpServers":{"a":{"type":"sse"},"b":{"command":"c","args":[]}}}'})
sc("mcp-add-invalid-sharing-existing", ["mcp", "add", "a", "x"], files={MCP_USER: '{"mcpServers":{}}'}, post=[["mcp", "list"]])


# doctor (진단·미리보기; 보수 --repair/--fix 실행은 옮기지 않았다)
DOC = dict(doctor=True)
CFG_OK = "skills:\n  enabled: true\n  enableSkillCommands: false\n"
NPM_LOCK = '{"plugins":{"alpha":{"version":"1.0.0","enabled":true},"beta":{"enabled":"x"}}}'
MKT = '{"version":2,"plugins":{"gamma":[{"scope":"user","enabled":true},{"scope":"project"}],"bad":1}}'
GJCREG = '{"version":1,"scope":"user","plugins":[{"name":"delta","scope":"user","enabled":false},{"name":"epsilon","scope":"project"}]}'
for nm, a in [
    ("help", ["--help"]), ("h", ["-h"]), ("help-late", ["--json", "--bogus", "-h"]), ("help-after-dashdash", ["--", "--help"]),
    ("text", []), ("json", ["--json"]), ("dry-run", ["--dry-run"]), ("dry-run-json", ["--dry-run", "--json"]), ("fix-only", ["--fix"]),
    ("check-runtime", ["--check", "runtime"]), ("check-config-json", ["--check", "config", "--json"]), ("check-one", ["--check", "config.user.skills.enabled", "--json"]),
    ("check-eq", ["--check=mcp", "--json"]), ("check-dup", ["--check", "link", "--check", "link", "--json"]), ("check-two", ["--check", "runtime", "--check", "credentials"]),
    ("check-bogus", ["--check", "bogus"]), ("check-bogus-json", ["--check", "bogus", "--json"]), ("check-unknown-id", ["--check", "config.nope"]),
    ("check-native", ["--check", "native", "--json"]), ("check-projection", ["--check", "projection", "--json"]), ("check-projection-dry", ["--dry-run", "--check", "projection"]),
    ("scope-user", ["--scope", "user", "--json"]), ("scope-project", ["--scope=project"]), ("scope-bad", ["--scope", "x"]), ("scope-twice", ["--scope", "user", "--scope", "project"]),
    ("timeout-ok", ["--timeout-ms", "2000", "--json"]), ("timeout-low", ["--timeout-ms", "10"]), ("timeout-hex", ["--timeout-ms=0x7d0", "--json"]), ("timeout-frac", ["--timeout-ms", "1500.5"]),
    ("unknown-opt", ["--bogus"]), ("unknown-opt-json", ["--bogus", "--json"]), ("positional", ["extra"]), ("positional-json", ["extra", "--json"]),
    ("check-novalue", ["--check"]), ("check-novalue-json", ["--json", "--check"]), ("allow-bad", ["--allow-risk", "nope"]), ("allow-ok", ["--allow-risk", "network"]),
    ("repair-notarget", ["--repair", "config.set-validated"]), ("repair-unknown", ["--repair", "x.y", "--target", "t1:x"]), ("target-bad", ["--target", "abc"]),
    ("fix-notarget", ["--fix", "--repair", "config.set-validated"]), ("sha-bad", ["--sha256", "zz"]), ("setvalue-bad", ["--set-value-json", "maybe"]),
    ("drain-alone", ["--drain"]), ("yes-only", ["--yes"]), ("ref-only", ["--ref", "x"]), ("set-only", ["--set-value-json", "true"]),
]:
    sc(f"doctor-{nm}", ["doctor", *a], **DOC)
sc("doctor-cfg-ok", ["doctor", "--json"], files={".gjc/agent/config.yml": CFG_OK}, **DOC)
sc("doctor-cfg-ok-text", ["doctor"], files={".gjc/agent/config.yml": CFG_OK, "w/.gjc/config.yml": "skills:\n  enabled: false\n"}, **DOC)
sc("doctor-cfg-private", ["doctor", "--json", "--check", "permissions"], files={".gjc/agent/config.yml": CFG_OK}, chmod={".gjc/agent/config.yml": 0o600}, **DOC)
sc("doctor-cfg-badtype", ["doctor", "--json", "--check", "config"], files={".gjc/agent/config.yml": "skills:\n  enabled: yes-please\n  enableSkillCommands: 3\n"}, **DOC)
sc("doctor-cfg-skills-list", ["doctor", "--check", "config"], files={".gjc/agent/config.yml": "skills: [1, 2]\n"}, **DOC)
sc("doctor-cfg-bad-yaml", ["doctor", "--check", "config"], files={".gjc/agent/config.yml": "skills: [unclosed\n  - x: : :\n"}, **DOC)
sc("doctor-cfg-root-list", ["doctor", "--check", "config"], files={".gjc/agent/config.yml": "- a\n- b\n"}, **DOC)
sc("doctor-cfg-empty", ["doctor", "--check", "config"], files={".gjc/agent/config.yml": ""}, **DOC)
sc("doctor-cfg-comment-only", ["doctor", "--check", "config", "--json"], files={".gjc/agent/config.yml": "# only a comment\n"}, **DOC)
sc("doctor-cfg-scalar", ["doctor", "--check", "config"], files={".gjc/agent/config.yml": "just text\n"}, **DOC)
sc("doctor-cfg-project", ["doctor", "--check", "config", "--scope", "project", "--json"], files={"w/.gjc/config.yml": "skills:\n  enabled: 1\n"}, **DOC)
sc("doctor-mcp-servers", ["doctor", "--check", "mcp", "--json"], files={".gjc/agent/mcp.json": '{"mcpServers":{"zeta":{"command":"x"},"Alpha":{"url":"https://h.test","type":"http","autoload":false},"off":{"command":"y","enabled":false},"7":{"command":"z"}},"disabledServers":["zeta"]}'}, **DOC)
sc("doctor-mcp-project", ["doctor", "--check", "mcp"], files={"w/.gjc/mcp.json": '{"mcpServers":{"p":{"command":"x","autoload":"no"},"q":"str"}}'}, **DOC)
sc("doctor-mcp-badjson", ["doctor", "--check", "mcp"], files={".gjc/agent/mcp.json": "{bad"}, **DOC)
sc("doctor-mcp-jsonc", ["doctor", "--check", "mcp", "--json"], files={".gjc/agent/mcp.json": '// c\n{"mcpServers":{"a":{"command":"x",},}, /* x */ }'}, **DOC)
sc("doctor-mcp-list", ["doctor", "--check", "mcp"], files={".gjc/agent/mcp.json": '{"mcpServers":[1]}'}, **DOC)
sc("doctor-mcp-empty-servers", ["doctor", "--check", "mcp"], files={".gjc/agent/mcp.json": '{"mcpServers":{}}'}, **DOC)
sc("doctor-mcp-root-array", ["doctor", "--check", "mcp"], files={".gjc/agent/mcp.json": '[]'}, **DOC)
sc("doctor-mcp-emptyfile", ["doctor", "--check", "mcp"], files={".gjc/agent/mcp.json": ''}, **DOC)
sc("doctor-mcp-dir", ["doctor", "--check", "mcp"], files={".gjc/agent/mcp.json/x": 'a'}, **DOC)
sc("doctor-cfg-dir", ["doctor", "--check", "config"], files={".gjc/agent/config.yml/x": 'a'}, **DOC)
sc("doctor-cred", ["doctor", "--check", "credentials", "--json"], files={".gjc/agent/agent.db": "x"}, **DOC)
sc("doctor-cred-dir", ["doctor", "--check", "credentials"], files={".gjc/agent/agent.db/x": "x"}, **DOC)
sc("doctor-plugins", ["doctor", "--check", "plugin", "--json"], files={".gjc/plugins/gjc-plugins.lock.json": NPM_LOCK, ".gjc/plugins/installed_plugins.json": MKT, ".gjc/agent/gjc-plugins/registry.json": GJCREG, "w/.gjc/plugin-overrides.json": '{"disabled":["alpha"]}'}, **DOC)
sc("doctor-plugins-text", ["doctor", "--check", "plugin"], files={".gjc/plugins/gjc-plugins.lock.json": NPM_LOCK, ".gjc/plugins/installed_plugins.json": MKT, ".gjc/agent/gjc-plugins/registry.json": GJCREG}, **DOC)
sc("doctor-plugins-bad", ["doctor", "--check", "plugin"], files={".gjc/plugins/gjc-plugins.lock.json": "{", ".gjc/plugins/installed_plugins.json": '{"version":1,"plugins":{}}', ".gjc/agent/gjc-plugins/registry.json": '{"version":2}', "w/.gjc/plugin-overrides.json": '{"disabled":"x"}'}, **DOC)
sc("doctor-plugins-bad-entries", ["doctor", "--check", "plugin"], files={".gjc/agent/gjc-plugins/registry.json": '{"version":1,"scope":"user","plugins":[1,{"name":2,"scope":"user"}]}'}, **DOC)
sc("doctor-service", ["doctor", "--check", "service", "--json"], files={".gjc/agent/sdk/broker.json": '{"pid":1}', ".gjc/agent/sdk/broker.lock/owner.json": '{"pid":1}', ".gjc/agent/notifications/telegram-daemon.state.json": "[1]", ".gjc/agent/notifications/telegram-daemon.steal": "{}", ".gjc/agent/sdk/daemons/discord/state.json": '{"a":1}', ".gjc/agent/sdk/daemons/slack/owner.lock": "{}"}, **DOC)
sc("doctor-service-text", ["doctor", "--check", "service"], files={".gjc/agent/sdk/broker.json": '{"pid":1}', ".gjc/agent/sdk/daemons/discord/state.json": 'nope'}, **DOC)
sc("doctor-service-symlink", ["doctor", "--check", "service"], files={".gjc/agent/sdk/real/broker.json": '{}'}, symlinks={".gjc/agent/sdk/daemons": "real"}, **DOC)
sc("doctor-projection-skills", ["doctor", "--check", "projection", "--json"], files={".gjc/agent/skills/mine/SKILL.md": "---\nname: mine\ndescription: d\n---\nbody\n", ".gjc/agent/config.yml": CFG_OK, "w/.gjc/skills/proj/SKILL.md": "---\nname: proj\ndescription: p\n---\nb\n"}, **DOC)
sc("doctor-projection-mcp", ["doctor", "--check", "projection"], files={".gjc/agent/mcp.json": '{"mcpServers":{"a":{"command":"x"},"b":{"command":"y"}}}', "w/.gjc/mcp.json": '{"mcpServers":{"c":{"command":"z"}}}'}, **DOC)
sc("doctor-projection-blocked", ["doctor", "--check", "projection", "--json"], files={".gjc/agent/config.yml": "skills:\n  enabled: 5\n"}, **DOC)
sc("doctor-all-dirty", ["doctor", "--json"], files={".gjc/agent/config.yml": "skills:\n  enabled: 5\n", ".gjc/agent/mcp.json": "{bad", ".gjc/agent/agent.db": "x"}, **DOC)

# update: 네트워크 없는 부분만(도움말·인자 오류·--channel 검사). 올바른 채널로 실제 조회하는 길은 원본이 네트워크를 부르므로 넣지 않는다.
for nm, a in [("help", ["--help"]), ("h", ["-h"]), ("bad-channel", ["--channel", "bad"]), ("bad-channel-eq", ["--channel=beta", "-f"]), ("unknown", ["--bogus"]), ("bad-action", ["x"]),
              ("channel-missing", ["--channel"]), ("check-bool-value", ["--check=1"]), ("short-group", ["-fx"]), ("extra-positional", ["update-recovery", "y"])]:
    sc(f"update-{nm}", ["update", *a])
sc("doctor-check-native-dry", ["doctor", "--dry-run", "--check", "native", "--json"], **DOC)
sc("doctor-check-native-dry-text", ["doctor", "--dry-run", "--check", "native"], **DOC)

# read
BIG = "".join(f"line {i} " + "x" * (i % 40) + "\n" for i in range(1, 401))
LONGLINE = "start " + "y" * 2000 + "\nsecond\n"
RD = {"w/t.txt": "a\nb\nc\n", "w/big.txt": BIG, "w/long.txt": LONGLINE, "w/empty.txt": "", "w/nonl.txt": "x\ny", "w/crlf.txt": "a\r\nb\r\n", "w/uni.txt": "한글\n日本語\n", "w/sub/in.txt": "inner\n", "w/a:50": "colon name\n"}
sc("help-read", ["read", "--help"])
sc("read-nopath", ["read"])
sc("read-emptypath", ["read", ""])
sc("read-missing", ["read", "nope.txt"], files=RD)
sc("read-text", ["read", "t.txt"], files=RD)
sc("read-big", ["read", "big.txt"], files=RD)
sc("read-big-head", ["read", "big.txt", "--truncation", "head"], files=RD)
sc("read-big-last", ["read", "big.txt", "--truncation=last"], files=RD)
sc("read-big-both", ["read", "big.txt", "--truncation", "both"], files=RD)
sc("read-bad-truncation", ["read", "t.txt", "--truncation", "mid"], files=RD)
sc("read-range", ["read", "big.txt:50-60"], files=RD)
sc("read-range-open", ["read", "big.txt:395-"], files=RD)
sc("read-range-plus", ["read", "big.txt:10+5"], files=RD)
sc("read-range-multi", ["read", "big.txt:5-6,300-302"], files=RD)
sc("read-range-beyond", ["read", "big.txt:900-910"], files=RD)
sc("read-range-bad", ["read", "big.txt:9-3"], files=RD)
sc("read-raw", ["read", "t.txt:raw"], files=RD)
sc("read-raw-big", ["read", "big.txt:raw"], files=RD)
sc("read-raw-range", ["read", "big.txt:raw:5-6"], files=RD)
sc("read-longline", ["read", "long.txt"], files=RD)
sc("read-empty", ["read", "empty.txt"], files=RD)
sc("read-nonl", ["read", "nonl.txt"], files=RD)
sc("read-crlf", ["read", "crlf.txt"], files=RD)
sc("read-uni", ["read", "uni.txt"], files=RD)
sc("read-dir", ["read", "."], files=RD)
sc("read-subdir", ["read", "sub"], files=RD)
sc("read-colon-name", ["read", "a:50"], files=RD)
import base64
PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
sc("read-image", ["read", "dot.png"], bin={"w/dot.png": PNG})
sc("read-binary", ["read", "bin.dat"], bin={"w/bin.dat": bytes(range(256)) * 4})
sc("read-abs", ["read", "{HOME}/w/t.txt"], files=RD)


# stats: 세션 JSONL을 stats.db로 모아 요약·JSON을 쓴다(웹 대시보드 서버는 옮기지 않아 대조하지 않는다).
NOW_H = int(__import__("time").time() // 3600) * 3600 * 1000
SDIR = ".gjc/agent/sessions/--w--proj--"


def jl(*rows):
    text = "".join(__import__("json").dumps(r, ensure_ascii=False, separators=(",", ":")) + "\n" for r in rows)
    return re.sub(r'"(\{T\d\})"', r"\1", text)  # 시각 자리표시자는 숫자로


def asst(i, ts, model="claude-x", provider="anthropic", parent=None, stop="stop", inp=100, out=50, cr=0, cw=0, cost=None, extra=None, **kw):
    usage = {"input": inp, "output": out, "cacheRead": cr, "cacheWrite": cw, "totalTokens": inp + out + cr + cw}
    if cost is not None:
        usage["cost"] = cost
    usage.update(kw.pop("usage", {}))
    msg = {"role": "assistant", "model": model, "provider": provider, "api": "anthropic-messages", "timestamp": ts, "usage": usage, "stopReason": stop, "duration": 2000, "ttft": 300}
    msg.update(extra or {})
    e = {"type": "message", "id": i, "parentId": parent, "timestamp": "2024-01-01T00:00:00.000Z", "message": msg}
    e.update(kw)
    return e


def usr(i, iso, text, **kw):
    return {"type": "message", "id": i, "parentId": None, "timestamp": iso, "message": {"role": "user", "content": text, **kw}}


def hdr(cwd="/w/proj"):
    return {"type": "session", "id": "s1", "timestamp": "2024-01-01T00:00:00.000Z", "cwd": cwd}


def tn(i):
    return "{T%d}" % i


BASIC = jl(
    hdr(),
    usr("u1", "{I0}", "WHAT THE HELL, noooo this is broken!!! fuck"),
    asst("a1", "{T0}", cr=2000, cost={"input": 0.001, "output": 0.002, "cacheRead": 0.0001, "cacheWrite": 0, "total": 0.0031}, parent="u1"),
    usr("u2", "{I1}", "no, that's not what I meant. you didn't read it"),
    asst("a2", "{T1}", model="gpt-5", provider="openai", stop="error", inp=5000, out=0, extra={"errorMessage": "boom sk-abcdefghijklmnopqrstuvwxyz123456"}, parent="u2"),
    asst("a3", "{T2}", model="gpt-5", provider="openai", stop="aborted", inp=10, out=1),
    asst("a4", "{T3}", model="gpt-5", provider="openai", inp=4500, out=20, cost={"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}),
    {"type": "service_tier_change", "id": "t1", "serviceTier": "priority"},
    asst("a5", "{T4}", model="gpt-5", provider="openai", inp=300, out=30),
    asst("a6", "{T5}", model="claude-x", provider="anthropic", inp=0, out=0, stop=None),
)
SESS = {SDIR + "/a.jsonl": BASIC}
sc("stats-help", ["stats", "--help"])
sc("stats-unknown-flag", ["stats", "--bogus"])
sc("stats-empty-summary", ["stats", "--summary"])
sc("stats-empty-json", ["stats", "--json"])
sc("stats-summary", ["stats", "--summary"], files=SESS)
sc("stats-json", ["stats", "-j"], files=SESS)
sc("stats-short-both", ["stats", "-js"], files=SESS)
sc("stats-resync", ["stats", "-s"], files=SESS, post=[["stats", "-s"], ["stats", "-j"]])
sc("stats-two-files", ["stats", "-s"], files={SDIR + "/a.jsonl": BASIC, ".gjc/agent/sessions/--w--other--/b.jsonl": jl(usr("u9", "{I2}", "hi"), asst("b1", "{T2}", model="m2", provider="p2", parent="u9")), ".gjc/agent/sessions/--w--proj--/a/sub.jsonl": jl(hdr(), {"type": "configured_model_chain", "id": "c1", "role": "default", "origin": "subagent", "identity": "executor"}, asst("c2", "{T3}", model="m3", provider="p3"))})
sc("stats-truncated-tail", ["stats", "-j"], files={SDIR + "/a.jsonl": BASIC + '{"type":"message","id":"zz","mess'})
sc("stats-bad-lines", ["stats", "-j"], files={SDIR + "/a.jsonl": "not json\n" + BASIC + "{broken\n[1,2]\n42\n"})
sc("stats-cache-miss", ["stats", "-s"], files={SDIR + "/a.jsonl": jl(
    hdr(),
    asst("m1", "{T0}", model="mm", provider="pp", inp=9000, cr=0, extra={"promptPrefix": {"change": "initial"}}),
    asst("m2", "{T1}", model="mm", provider="pp", inp=100, cr=9000, extra={"promptPrefix": {"change": "append"}}),
    asst("m3", "{T2}", model="mm", provider="pp", inp=9000, cr=0, extra={"promptPrefix": {"change": "tools"}}),
    asst("m4", "{T3}", model="mm", provider="pp", inp=9000, cr=0, extra={"promptPrefix": {"change": "messages", "divergedRole": "assistant"}}),
    asst("m5", "{T4}", model="mm", provider="pp", inp=9000, cr=0, extra={"promptPrefix": {"change": "model"}}),
    asst("m6", "{T5}", model="mm", provider="pp", inp=9000, cr=0, extra={"promptPrefix": {"change": "bogus"}}),
)})
sc("stats-catalog-cost", ["stats", "-j"], files={SDIR + "/a.jsonl": jl(
    hdr(),
    asst("c1", "{T0}", model="claude-3-5-sonnet-20240620", provider="anthropic", inp=1234, out=567, cr=89, cw=10),
    asst("c2", "{T1}", model="claude-3-5-sonnet-20240620", provider="anthropic", inp=1000, out=500, cost={"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}),
    asst("c3", "{T2}", model="claude-3-5-sonnet-20240620", provider="anthropic", inp=1000, out=500, cost={"input": 0.5, "output": 0}),
    asst("c4", "{T3}", model="gpt-5", provider="openai-codex", inp=1000, out=500),
    asst("c5", "{T4}", model="no-such", provider="nobody", inp=1000, out=500, cost={"total": 9}),
)})
sc("stats-old-only", ["stats", "-s"], files={SDIR + "/a.jsonl": jl(hdr(), asst("o1", 1700000000000, model="old", provider="p"))})
sc("stats-header-v2-dir", ["stats", "-j"], files={".gjc/agent/sessions/v2-abc123/x.jsonl": jl(hdr("/real/cwd"), asst("v1", "{T0}", model="mv", provider="pv"))})


def subst(content, home):
    """{HOME}와 시각 자리표시자({T0}..{T5}: 시간 경계에 맞춘 과거 밀리초, {I0}..{I5}: 같은 시각의 ISO 문자열)를 채운다."""
    content = content.replace("{HOME}", home)
    for i in range(6):
        ms = NOW_H - (i + 1) * 3600000 + 1000 * (i + 1)
        content = content.replace(f"{{T{i}}}", str(ms))
        iso = __import__("datetime").datetime.fromtimestamp(ms / 1000, __import__("datetime").timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")
        content = content.replace(f"{{I{i}}}", iso)
    return content


def seed(name, who, opt):
    home = f"/tmp/subcmd-{RUN_ID}-{name}-{who}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/.gjc/agent", exist_ok=True)
    os.makedirs(f"{home}/w", exist_ok=True)
    if opt.get("realnatives"):
        os.makedirs(f"{home}/.gjc/natives", exist_ok=True)
    else:
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    for rel, content in opt.get("files", {}).items():
        path = os.path.join(home, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(subst(content, home))
    for rel, mode in opt.get("chmod", {}).items():
        os.chmod(os.path.join(home, rel), mode)
    for rel, target in opt.get("symlinks", {}).items():
        path = os.path.join(home, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        os.symlink(target, path)
    for rel, data in opt.get("bin", {}).items():
        path = os.path.join(home, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb") as f:
            f.write(data)
    for rel, days in opt.get("age", {}).items():
        t = 1.7e9 if days >= 365 else __import__("time").time() - days * 86400
        os.utime(os.path.join(home, rel), (t, t))
    return home


def tree(home):
    """만들어진 파일: 경로·권한(·config.yml 내용). 휘발성 파일은 뺀다."""
    rows = []
    skip = re.compile(r"(^|/)(natives|logs|agent\.db.*|gjc-crash.*|\.gjc-exact-replace-destination-.*|\.tmux.*|tmux-.*|history\.db.*|models\.db.*|stats\.db.*)$")
    for dp, dn, fn in os.walk(home):
        dn[:] = sorted(d for d in dn if not skip.search(os.path.relpath(os.path.join(dp, d), home)))
        for f in sorted(fn):
            p = os.path.join(dp, f)
            rel = os.path.relpath(p, home)
            if skip.search(rel) or os.path.islink(p):
                continue
            mode = oct(os.stat(p).st_mode & 0o777)
            body = ""
            if rel.endswith(("config.yml", "settings.json", "SKILL.md", "mcp.json")):
                body = "\n" + open(p, errors="replace").read()
            rows.append(f"{rel} {mode}{body}")
    return "\n".join(rows)


def normalize(text, home, who):
    text = text.replace(home, "<HOME>")
    text = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z", "<TS>", text)
    # Bun 처리 안 된 예외의 스택·충돌 기록 줄(런타임 고유).
    text = re.sub(r"^    at .*\n", "", text, flags=re.M)
    text = re.sub(r"^\[Uncaught Exception\] crash recorded at .*\n", "", text, flags=re.M)
    if who == "gjcn":
        text = re.sub(r"\bgjcn\b", "gjc", text)
    return text


def sort_bracket_runs(text):
    """연속한 `  [` 줄 묶음을 정렬한다(readdir 순서 비결정 흡수)."""
    lines, run, out = text.split("\n"), [], []
    for line in lines + [None]:
        if line is not None and line.startswith("  ["):
            run.append(line)
            continue
        out.extend(sorted(run))
        run = []
        if line is not None:
            out.append(line)
    return "\n".join(out)


def tmux_env(home):
    env = {"TMUX_TMPDIR": f"{home}/tmuxsock"}
    os.makedirs(env["TMUX_TMPDIR"], exist_ok=True)
    return env


def run_attach(home, env, exe, args, opt):
    """터미널을 붙잡는 `session attach`: 별도 전용 서버(-L drv)의 창 안에서 돌리고 capture-pane·종료 코드·클라이언트 목록으로 비교한다.

    창 안 명령은 대상 서버를 가리키는 `$TMUX`를 받는다(원본은 `$TMUX` 없이 읽은 세션의 변경을 거부한다). 붙은 뒤 대상 서버에서 `detach-client`로 떼고 종료 코드를 읽는다.
    """
    import time
    pid = subprocess.run(["tmux", "display-message", "-p", "#{pid}"], env=env, capture_output=True, text=True).stdout.strip()
    target_tmux = f"{home}/tmuxsock/tmux-{os.getuid()}/default,{pid},0"
    rc_file = f"{home}/attach.rc"
    cmd = f"env TMUX={target_tmux} {exe} {' '.join(args)}; echo rc=$? > {rc_file}; sleep 30"
    drv = ["tmux", "-L", "drv"]
    subprocess.run([*drv, "new-session", "-d", "-x", "300", "-y", "12", "-s", "d", "sh", "-c", cmd], env={k: v for k, v in env.items() if k != "TMUX"}, check=True, cwd=f"{home}/w")
    time.sleep(2.5)
    cap = subprocess.run([*drv, "capture-pane", "-p", "-t", "d"], env=env, capture_output=True, text=True).stdout
    clients = subprocess.run(["tmux", "list-clients", "-F", "#{session_name}"], env=env, capture_output=True, text=True).stdout
    if opt["attach"] == "detach":
        subprocess.run(["tmux", "detach-client", "-s", args[-1]], env=env, capture_output=True)
        for _ in range(60):
            if os.path.exists(rc_file):
                break
            time.sleep(0.1)
        time.sleep(0.3)
        cap_after = subprocess.run([*drv, "capture-pane", "-p", "-t", "d"], env=env, capture_output=True, text=True).stdout
    else:
        cap_after = ""
    rc = open(rc_file).read() if os.path.exists(rc_file) else "(none)\n"
    subprocess.run([*drv, "kill-server"], env=env, capture_output=True)
    # 상태줄(시각·호스트)은 비교에서 뺀다.
    clean = lambda t: re.sub(r"\n\s*$", "\n", "\n".join(l if not re.match(r"^\[", l) else re.sub(r"\s+\".*$", "", re.sub(r"0:\w+", "0:<win>", l)) for l in t.rstrip().split("\n") if "crash recorded at" not in l and not l.startswith("    at ")))
    out = f"clients:\n{clients}--- pane\n{normalize(clean(cap), home, 'x')}\n--- after\n{normalize(clean(cap_after), home, 'x')}\n--- rc\n{normalize(rc, home, 'x')}"
    return out


def norm_doctor(text):
    """doctor 출력에서 실행마다·설치마다 다른 값을 가린다: 실행 ID·시각·소요 시간, 홈 경로에서 나온 해시(루트·설치), Bun 버전 자리."""
    import json
    text = re.sub(r"\b([rp])[0-9a-f]{64}\b", r"\1<H>", text)
    out = []
    for line in text.split("\n"):
        if line.startswith("{"):
            try:
                d = json.loads(line)
                for k in ("runId", "generatedAt", "durationMs"):
                    d.pop(k, None)
                for c in d.get("checks", []):
                    for k in ("durationMs", "observedAt"):
                        c.pop(k, None)
                    if c.get("id") == "runtime.identity":
                        c["evidence"]["runtimeVersion"] = "<RT>"
                line = json.dumps(d, indent=1)
            except ValueError:
                pass
        out.append(line)
    return "\n".join(out)


def run(name, args, opt, who, exe):
    home = seed(name, who, opt)
    env = dict(BASE_ENV, HOME=home, GJC_CODING_AGENT_DIR=f"{home}/.gjc/agent", **opt.get("env", {}))
    env.update(tmux_env(home))
    os.makedirs(f"{home}/tmp", exist_ok=True)
    env["TMPDIR"] = f"{home}/tmp"
    if opt.get("shim"):
        # 창 안에서 `gjc`로 불리는 프로그램을 가짜로 바꾼다(실제 TUI를 띄우지 않는다).
        os.makedirs(f"{home}/bin", exist_ok=True)
        with open(f"{home}/bin/gjc", "w") as f:
            f.write("#!/bin/sh\nexec sleep 300\n")
        os.chmod(f"{home}/bin/gjc", 0o755)
        env["PATH"] = f"{home}/bin:" + env["PATH"]
    tm = opt.get("tmux", [])
    for item in tm:
        sname, tagged = item[0], item[1]
        extra = item[2] if len(item) > 2 else {}
        # extra: {"dead": 창 안 프로세스가 이미 끝난 세션, "options": {tmux 사용자 옵션: 값({HOME} 치환)}}
        subprocess.run(["tmux", "new-session", "-d", "-s", sname, "sleep 1" if extra.get("dead") else "sleep 300"], env=env, check=True)
        if extra.get("dead"):
            subprocess.run(["tmux", "set-option", "-t", f"={sname}:", "remain-on-exit", "on"], env=env)
            for _ in range(100):
                r = subprocess.run(["tmux", "list-panes", "-t", f"={sname}:", "-F", "#{pane_dead}"], env=env, capture_output=True, text=True)
                if r.stdout.strip() == "1":
                    break
                __import__("time").sleep(0.05)
        if tagged:
            subprocess.run(["tmux", "set-option", "-t", f"={sname}:", "@gjc-profile", "1"], env=env, check=True)
        for k, v in extra.get("options", {}).items():
            subprocess.run(["tmux", "set-option", "-t", f"={sname}:", k, v.replace("{HOME}", home)], env=env, check=True)
    try:
        if opt.get("attach"):
            return run_attach(home, env, exe, args, opt)
        p = subprocess.run([exe, *[a.replace("{HOME}", home) for a in args]], cwd=f"{home}/w" + opt.get("sub", ""), env=env, capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
        stdout = p.stdout
        if opt.get("sortjson"):
            # 디렉터리 항목 순서는 원본이 readdir 순서(파일시스템 의존), gjcn은 바이트 순 정렬이라 id로 정렬해 비교한다.
            import json
            doc = json.loads(stdout)
            for surf in (doc.get("disk", doc).get("surfaces", {}) or {}).values():
                surf["records"].sort(key=lambda r: r["id"])
            if opt.get("drop_running_native"):
                # 원본은 실행 중 버전(0.20.0) 네이티브 애드온을 natives에 풀어 놓는다(gjcn에는 없는 부수 효과): 그 레코드와 바이트 합계를 뺀다.
                d = doc["disk"] if "disk" in doc else doc
                nat = d["surfaces"]["natives"]
                nat["records"] = [r for r in nat["records"] if r["id"] != "0.20.0"]
                for k in ("scanned", "kept"):
                    nat[k] = len(nat["records"]) if k == "scanned" else None
                for k in ("scanned_bytes", "kept_bytes"):
                    nat[k] = None
                d["totals"].update(scanned_bytes=None, kept_bytes=None)
            stdout = json.dumps(doc, indent=2) + "\n"
        if opt.get("sortlines"):
            stdout = sort_bracket_runs(stdout)
        if opt.get("doctor"):
            stdout = norm_doctor(stdout)
        # post: 같은 환경에서 이어 돌리는 확인 명령들(결과를 본문 뒤에 붙인다).
        for post_args in opt.get("post", []):
            q = subprocess.run([exe, *post_args], cwd=f"{home}/w" + opt.get("sub", ""), env=env, capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
            stdout += f"\n[post {' '.join(post_args)}] exit {q.returncode}\n{q.stdout}--- post stderr\n{q.stderr}"
        out = f"[exit {p.returncode}]\n--- stdout\n{normalize(stdout, home, who)}\n--- stderr\n{normalize(p.stderr, home, who)}\n--- files\n{"" if opt.get("nofiles") else normalize(tree(home), home, who)}\n"
    except subprocess.TimeoutExpired:
        out = "[timeout]\n"
    finally:
        if tm:
            # -S로 고정: TMUX_TMPDIR 폴더가 사라졌으면 tmux가 사용자 기본 서버로 넘어가 그걸 죽인다.
            sock = f"{env['TMUX_TMPDIR']}/tmux-{os.getuid()}/default"
            if os.path.exists(sock):
                subprocess.run(["tmux", "-S", sock, "kill-server"], capture_output=True)
    return out


def main():
    os.makedirs(OUT, exist_ok=True)
    same = 0
    diffs = []
    total = 0
    for name, args, opt in SCENARIOS:
        if FILTERS and not any(f in name for f in FILTERS):
            continue
        total += 1
        res = {}
        for who, exe in (("orig", ORIG), ("gjcn", GJCN)):
            res[who] = run(name, args, opt, who, exe)
            with open(f"{OUT}/{name}-{who}.txt", "w") as f:
                f.write(res[who])
        if res["orig"] == res["gjcn"]:
            same += 1
            verdict = "SAME\n"
        else:
            diffs.append(name)
            verdict = "DIFF\n" + "".join(difflib.unified_diff(res["orig"].splitlines(True), res["gjcn"].splitlines(True), "orig", "gjcn"))
        with open(f"{OUT}/{name}-compare.txt", "w") as f:
            f.write(verdict)
        print(("SAME " if verdict == "SAME\n" else "DIFF ") + name, flush=True)
    summary = f"match {same}/{total}\ndiffs: {' '.join(diffs)}\n"
    if not FILTERS:
        with open(f"{OUT}/summary.txt", "w") as f:
            f.write(summary)
    print(summary)


main()
