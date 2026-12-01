#!/usr/bin/env python3
"""규칙(rules)·컨텍스트 파일(AGENTS.md) 발견 원본(.orig/gjc-0.20.0)·재구현(gjcn) 대조.

사용:  rules_probe.py compare <케이스>…|all     (RULES_PROBE_ORIG_ONLY=1 / RULES_PROBE_GJCN_ONLY=1)
flags_probe.py의 격리 실행기(격리 HOME·작업 폴더, print 모드 `-p --mode json`, 모의 모델 bench/discord_ask_mock.py)를 재사용해
모델에 간 요청(시스템 프롬프트·메시지·도구)과 세션 엔트리를 견준다. 결과: parity/out/rules/<케이스>-{orig,gjcn,compare}.txt.
운영 /root/.gjc는 건드리지 않는다. 작업 폴더는 /tmp/rules-probe 아래(flags_probe와 겹치지 않게 포트도 따로 쓴다).
"""
import json, os, sys

os.environ.setdefault("FLAGS_PROBE_PORT", "18941")
os.environ.setdefault("FLAGS_PROBE_MCP_PORT", "18942")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import flags_probe as F  # noqa: E402
import mcp_probe as M  # noqa: E402

OUT_DIR = f"{M.ROOT}/parity/out/rules"
RULE = "rule" + "://"  # 일부 도구 래퍼가 명령 속 내부 URL을 풀려 하므로 쪼개 둔다


def put(base, rel, text):
    path = os.path.join(base, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


def rule(name, fm, body="본문 지시", user=False):
    """프로젝트(<work>/.gjc/rules)나 사용자(<home>/agent/rules)에 규칙 파일을 만든다."""
    def setup(c):
        base = c["home"] + "/agent/rules" if user else c["work"] + "/.gjc/rules"
        put(base, f"{name}.md", f"---\n{fm}\n---\n{body}\n" if fm is not None else body + "\n")
    return setup


def many(*setups):
    def run(c):
        for s in setups:
            s(c)
    return run


def cfg(text):
    return lambda c: put(c["home"], "agent/config.yml", "modelRoles:\n  default: mock/m\n" + text)


def read(path):
    return M.script(M.call("read", path=path))


# ── 규칙 ──
F.sc("rules-always-true", [], setup=rule("a", "description: 한 규칙\nalwaysApply: true", "항상 따를 것"))
F.sc("rules-always-false", [], setup=rule("a", "description: 설명 있음\nalwaysApply: false", "읽어야 보이는 본문"))
F.sc("rules-globs-only", [], setup=rule("g", 'globs:\n  - "*.rs"', "글롭만 있음"))
F.sc("rules-globs-desc", [], setup=rule("g", 'description: 러스트 규칙\nglobs:\n  - "*.rs"\n  - "src/**"', "러스트 본문"))
F.sc("rules-desc-only", [], setup=rule("d", "description: 설명만 있는 규칙", "설명 본문"))
F.sc("rules-no-frontmatter", [], setup=rule("n", None, "앞머리 없는 본문"))
F.sc("rules-broken-frontmatter", [], setup=rule("b", "description: [깨짐\nalwaysApply: true", "깨진 앞머리 본문"))
F.sc("rules-empty-body", [], setup=rule("e", "description: 비어 있음\nalwaysApply: true", ""))
F.sc("rules-same-name", [], setup=many(rule("s", "description: 프로젝트 것\nalwaysApply: true", "프로젝트 본문"), rule("s", "description: 사용자 것\nalwaysApply: true", "사용자 본문", user=True)))
F.sc("rules-user-only", [], setup=rule("u", "description: 사용자 규칙", "사용자 본문", user=True))
F.sc("rules-many", [], setup=many(rule("b-rule", "description: 둘째", "b"), rule("a-rule", 'description: 첫째\nglobs: "*.ts"', "a"), rule("c-always", "alwaysApply: true", "c 항상")))
F.sc("rules-rules-md", [], setup=lambda c: put(c["work"], ".gjc/RULES.md", "고정 규칙 본문\n"))
F.sc("rules-no-rules-flag", ["--no-rules"], setup=many(rule("a", "description: 한 규칙\nalwaysApply: true", "항상 따를 것"), rule("d", "description: 목록용", "d")))
F.sc("rules-cursor", [], setup=lambda c: put(c["work"], ".cursor/rules/c.mdc", '---\ndescription: 커서 규칙\nglobs: "*.py"\nalwaysApply: false\n---\n커서 본문\n'))
F.sc("rules-cursor-always", [], setup=lambda c: put(c["work"], ".cursor/rules/c.mdc", "---\nalwaysApply: true\n---\n커서 항상\n"))
F.sc("rules-windsurf", [], setup=lambda c: put(c["work"], ".windsurf/rules/w.md", "---\ndescription: 윈드서프\n---\n윈드서프 본문\n"))
F.sc("rules-cline", [], setup=lambda c: put(c["work"], ".clinerules/k.md", "---\ndescription: 클라인\n---\n클라인 본문\n"))
F.sc("rules-agents-dir", [], setup=lambda c: put(c["work"], ".agents/rules/z.md", "---\ndescription: 에이전트 규칙\n---\n본문\n"))
F.sc("rules-hidden-file", [], setup=rule(".hidden", "description: 숨김", "h"))
# rule:// 읽기: 모의 모델이 read 도구로 규칙 주소를 읽는다
F.sc("rules-read-rule", [], read(RULE + "d"), setup=rule("d", "description: 읽을 규칙", "규칙 본문 줄1\n줄2"))
F.sc("rules-read-rule-missing", [], read(RULE + "nope"), setup=rule("d", "description: 읽을 규칙", "규칙 본문"))
F.sc("rules-read-rule-empty", [], read(RULE), setup=rule("d", "description: 읽을 규칙", "규칙 본문"))
F.sc("rules-read-rule-always", [], read(RULE + "a"), setup=rule("a", "alwaysApply: true\ndescription: 항상", "항상 본문"))
F.sc("rules-read-rule-sel", [], read(RULE + "d:2"), setup=rule("d", "description: 읽을 규칙", "줄1\n줄2\n줄3"))
F.sc("rules-read-rule-noflag", ["--no-rules"], read(RULE + "d"), setup=rule("d", "description: 읽을 규칙", "규칙 본문"))
# TTSR: 모의 모델의 답글에 조건 정규식이 들어 있다
TT = "답글: 여기에 FORBIDDEN_TOKEN 이 있습니다. 그 뒤 문장"
F.sc("ttsr-text", [], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN", "그 단어를 쓰지 말 것"))
F.sc("ttsr-no-match", [], "답글: 안전한 답", setup=rule("t", "condition: FORBIDDEN_TOKEN", "그 단어를 쓰지 말 것"))
F.sc("ttsr-thinking-scope", [], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nscope: thinking", "생각 범위"))
F.sc("ttsr-legacy-key", [], TT, setup=rule("t", "ttsr_trigger: FORBIDDEN_TOKEN", "옛 키"))
F.sc("ttsr-never-interrupt", [], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN\ninterruptMode: never", "끊지 않음"))
F.sc("ttsr-prose-only", [], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN\ninterruptMode: prose-only", "산문만"))
F.sc("ttsr-tool-only", [], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN\ninterruptMode: tool-only", "도구만"))
F.sc("ttsr-invalid-regex", [], TT, setup=rule("t", 'condition: "("\ndescription: 깨진 정규식', "정규식 오류"))
F.sc("ttsr-setting-off", [], TT, setup=many(rule("t", "condition: FORBIDDEN_TOKEN\ndescription: 꺼짐", "x"), cfg("ttsr:\n  enabled: false\n")))
F.sc("ttsr-keep-mode", [], TT, setup=many(rule("t", "condition: FORBIDDEN_TOKEN", "x"), cfg("ttsr:\n  contextMode: keep\n")))
F.sc("ttsr-no-rules-flag", ["--no-rules"], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN", "x"))
WT = M.script(M.call("write", path="a.rs", content="let x = FORBIDDEN_TOKEN;"))
F.sc("ttsr-tool-interrupt", [], WT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nscope: tool", "도구 인자 금지"))
F.sc("ttsr-tool-scope-glob", [], WT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nscope: \"tool:write(*.rs)\"", "러스트 쓰기 금지"))
F.sc("ttsr-tool-scope-glob-miss", [], WT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nscope: \"tool:write(*.py)\"", "파이썬 쓰기 금지"))
F.sc("ttsr-tool-never", [], WT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nscope: tool\ninterruptMode: never", "알림만"))
F.sc("ttsr-tool-default-scope", [], WT, setup=rule("t", "condition: FORBIDDEN_TOKEN", "기본 범위는 본문과 도구"))
F.sc("ttsr-globs-field", [], WT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nglobs:\n  - \"*.rs\"", "globs 필터"))
F.sc("ttsr-condition-glob", [], WT, setup=rule("t", "condition: \"*.rs\"", "글롭 조건"))
F.sc("ttsr-after-gap", [], TT, setup=rule("t", "condition: FORBIDDEN_TOKEN\nrepeatMode: after-gap\nrepeatGap: 1", "간격 반복"))
F.sc("ttsr-two-rules", [], TT, setup=many(rule("t1", "condition: FORBIDDEN_TOKEN", "첫째"), rule("t2", "condition: \"FORBIDDEN_\\\\w+\"", "둘째")))
F.sc("ttsr-also-always", [], TT, setup=many(rule("t", "condition: FORBIDDEN_TOKEN\nalwaysApply: true", "ttsr이면 항상 적용 아님"), rule("v", "alwaysApply: true", "항상")))
# TTSR astCondition: 도구 호출이 실행되기 전 구조 검색으로 막는다(원본 `#ttsrBeforeToolCall`)
AST = 'astCondition: "console.log($$$)"'
AW = M.script(M.call("write", path="a.ts", content="function f() {\n  console.log(1, 2);\n}\n"))
F.sc("ttsr-ast-write", [], AW, setup=rule("t", AST, "console.log 금지"))
F.sc("ttsr-ast-no-match", [], M.script(M.call("write", path="a.ts", content="console.warn(1);\n")), setup=rule("t", AST, "console.log 금지"))
F.sc("ttsr-ast-string-only", [], M.script(M.call("write", path="a.ts", content='const s = "console.log(1)";\n')), setup=rule("t", AST, "console.log 금지"))
F.sc("ttsr-ast-never", [], AW, setup=rule("t", AST + "\ninterruptMode: never", "알림만"))
F.sc("ttsr-ast-keep-mode", [], AW, setup=many(rule("t", AST, "console.log 금지"), cfg("ttsr:\n  contextMode: keep\n")))
F.sc("ttsr-ast-scope-miss", [], AW, setup=rule("t", AST + "\nscope: \"tool:edit\"", "edit만"))
F.sc("ttsr-ast-wrong-lang", [], M.script(M.call("write", path="a.rs", content="fn f() { console.log(1); }\n")), setup=rule("t", AST, "console.log 금지"))
F.sc("ttsr-ast-edit-replace", [], M.script(M.call("write", path="a.ts", content="let a = 1;\n"), M.call("edit", path="a.ts", edits=[{"old_text": "let a = 1;", "new_text": "console.log(a);"}])), setup=many(rule("t", AST, "console.log 금지"), cfg("edit:\n  mode: replace\n")))
# ── 컨텍스트 파일 ──
A = lambda text: (lambda c: put(c["work"], "AGENTS.md", text))
F.sc("ctx-cwd-agents", [], setup=A("작업 폴더 지침\n"))
F.sc("ctx-claude-only", [], setup=lambda c: put(c["work"], "CLAUDE.md", "클로드 지침\n"))
F.sc("ctx-mixed", [], setup=many(A("에이전트 지침\n"), lambda c: put(c["work"], "CLAUDE.md", "클로드 지침\n")))
F.sc("ctx-ancestor", [], setup=many(A("상위 지침\n"), lambda c: put(c["work"], "sub/deep/AGENTS.md", "깊은 지침\n")), cwd_rel="sub/deep")
F.sc("ctx-ancestor-chain", [], setup=many(lambda c: put(c["out"], "AGENTS.md", "out 지침\n"), A("work 지침\n"), lambda c: put(c["work"], "a/b/AGENTS.md", "b 지침\n"), lambda c: os.makedirs(c["work"] + "/a/b/c", exist_ok=True)), cwd_rel="a/b/c")
F.sc("ctx-descendant-ignored", [], setup=many(A("루트\n"), lambda c: put(c["work"], "sub/AGENTS.md", "하위 지침은 안 읽는다\n")))
F.sc("ctx-repo-root-stop", [], setup=many(lambda c: put(c["out"], "AGENTS.md", "저장소 위 지침\n"), A("저장소 지침\n"), lambda c: os.makedirs(c["work"] + "/.git", exist_ok=True), lambda c: put(c["work"], "pkg/AGENTS.md", "패키지 지침\n")), cwd_rel="pkg")
F.sc("ctx-home-boundary", [], setup=many(lambda c: put(c["out"], "AGENTS.md", "홈 위 지침\n"), lambda c: put(c["home"], "AGENTS.md", "홈 지침\n"), lambda c: put(c["home"], "proj/AGENTS.md", "프로젝트 지침\n")), cwd_rel="../home/proj")
F.sc("ctx-user-agents", [], setup=many(lambda c: put(c["home"], "agent/AGENTS.md", "사용자 전역 지침\n"), A("프로젝트 지침\n")))
F.sc("ctx-gjc-dir", [], setup=many(lambda c: put(c["work"], ".gjc/AGENTS.md", "gjc 지침\n"), A("agents-md 지침\n")))
F.sc("ctx-dot-agents", [], setup=many(lambda c: put(c["work"], ".agents/AGENTS.md", "dot-agents 지침\n"), A("agents-md 지침\n")))
F.sc("ctx-gemini", [], setup=lambda c: put(c["work"], ".gemini/GEMINI.md", "제미니 지침\n"))
F.sc("ctx-github", [], setup=lambda c: put(c["work"], ".github/copilot-instructions.md", "깃허브 지침\n"))
F.sc("ctx-same-content", [], setup=many(A("같은 내용\n"), lambda c: put(c["work"], "sub/AGENTS.md", "같은 내용\n")), cwd_rel="sub")
F.sc("ctx-oversize", [], setup=A("x" * (64 * 1024 + 1)))
F.sc("ctx-exact-limit", [], setup=A("y" * (64 * 1024)))
F.sc("ctx-empty", [], setup=A(""))
F.sc("ctx-hidden-parent", [], setup=many(lambda c: put(c["work"], ".hid/AGENTS.md", "숨김 폴더 지침\n"), lambda c: os.makedirs(c["work"] + "/.hid/in", exist_ok=True)), cwd_rel=".hid/in")
F.sc("ctx-dir-context", [], setup=many(A("루트\n"), lambda c: put(c["work"], "sub/AGENTS.md", "하위\n"), lambda c: put(c["work"], "sub/deeper/AGENTS.md", "더 하위\n")))
F.sc("ctx-none", [])


def events(out):
    """print 모드 json 출력의 이벤트 종류 순서(메시지 역할·정지 사유 포함, 갱신 이벤트는 뺀다)."""
    rows = []
    for line in open(f"{out}/stdout.txt", errors="replace"):
        try:
            e = json.loads(line)
        except Exception:
            rows.append("RAW")
            continue
        t = e.get("type")
        if t in ("message_update", "tool_execution_update"):
            continue
        m = e.get("message") or {}
        extra = ""
        if m:
            extra = f" {m.get('role')}" + (f"/{m.get('customType')}" if m.get("customType") else "") + (f" stop={m['stopReason']}" if m.get("stopReason") else "")
        rows.append(f"{t}{extra}")
    return rows


def compare(names):
    os.makedirs(OUT_DIR, exist_ok=True)
    only_orig, only_gjcn = os.environ.get("RULES_PROBE_ORIG_ONLY"), os.environ.get("RULES_PROBE_GJCN_ONLY")
    tally = []
    for name in names:
        for label, binary, skip in (("orig", M.ORIG, only_gjcn), ("gjcn", M.GJCN, only_orig)):
            if skip:
                continue
            work = f"/tmp/rules-probe/{label}/{name}"
            F.run(work, binary, name)
            text = F.dump_text(work, name) + "\n".join(M.section("print 모드 이벤트 순서", events(work))) + "\n"
            open(f"{OUT_DIR}/{name}-{label}.txt", "w").write(text.replace(work, "<OUT>"))
        a, b = f"{OUT_DIR}/{name}-orig.txt", f"{OUT_DIR}/{name}-gjcn.txt"
        if not (os.path.exists(a) and os.path.exists(b)):
            continue
        result = M.compare_dumps(a, b)
        open(f"{OUT_DIR}/{name}-compare.txt", "w").write(result)
        last = result.splitlines()[-1]
        tally.append((name, last))
        print(f"== {name}: {last}")
    same = sum(1 for _, l in tally if l == "전부 같음")
    print(f"일치 {same}/{len(tally)}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["compare"]:
        compare(sorted(n for n in F.SC if n.startswith(("rules-", "ttsr-", "ctx-"))) if sys.argv[2:] == ["all"] else sys.argv[2:])
    else:
        sys.exit(__doc__)
