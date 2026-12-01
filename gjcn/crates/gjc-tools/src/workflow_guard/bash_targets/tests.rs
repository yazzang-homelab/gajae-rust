//! 원본 `test/workflow-mutation-guard.test.ts`·`monitor-plan-guard.test.ts`의 bash·python·eval·github
//! 사례를 추출 결과로 옮긴 것. 원본 시험은 결정 함수(`getWorkflowMutationDecision`)로 판정하므로
//! 여기서는 추출 수준으로 환산한다:
//! - 원본이 계획 단계에서 막는 명령 → `blocked_equiv`: `unknown`이거나 허용 목록 바깥 경로가 있다.
//! - 원본이 허용하는 명령(읽기·검사·`gjc` CLI·중립 임시/.gjc 허용 경로 쓰기) → `!blocked_equiv`.
//! - 대상 경로가 결정 함수의 허용 목록(세션 스펙/플랜 디렉터리, /tmp)에 달린 사례는 그 사실을 주석으로
//!   적고 `paths`만 검사한다.

use super::super::ExtractedTargets;
use super::{extract_bash_targets, extract_code_tool_targets, extract_github_targets};
use serde_json::json;

fn bash(command: &str) -> ExtractedTargets {
    extract_bash_targets(&json!({ "command": command }))
}

fn py(code: &str) -> ExtractedTargets {
    extract_code_tool_targets("python", &json!({ "code": code }))
}

fn eval_cells(cells: serde_json::Value) -> ExtractedTargets {
    extract_code_tool_targets("eval", &json!({ "cells": cells }))
}

/// 결정 함수 허용 목록의 추출 수준 근사: 플랫폼 임시 경로, /dev/null, 세션·비스코프
/// .gjc 스펙/플랜 디렉터리(원본 시험의 sessionId "session-a" 기준).
fn is_neutral(p: &str) -> bool {
    let p = p.trim();
    // `/dev/null`은 추출 경로에 남지 않는다(sink 판정에서 걸러진다) — 남았으면 차단 대상.
    p.starts_with("/tmp/")
        || p == "/tmp"
        || p.starts_with("/var/tmp/")
        || p.starts_with("/private/tmp/")
        || p.starts_with("/private/var/tmp/")
        || p == ".gjc/specs"
        || p == ".gjc/plans"
        || p.starts_with(".gjc/specs/")
        || p.starts_with(".gjc/plans/")
        // 세션 허용 목록은 specs/plans 디렉터리 뿐이다 — state 등은 차단 대상.
        || p.starts_with(".gjc/_session-session-a/specs/")
        || p.starts_with(".gjc/_session-session-a/plans/")
}

/// 원본 결정의 "막힌다" 환산: 대상 불명이거나 허용 목록 바깥 대상이 있다.
fn blocked_equiv(t: &ExtractedTargets) -> bool {
    t.unknown || t.paths.iter().any(|p| !is_neutral(p))
}

fn assert_blocked(command: &str) {
    let t = bash(command);
    assert!(blocked_equiv(&t), "blocked expected: {command} -> {t:?}");
}

fn assert_blocked_target(command: &str, target: &str) {
    let t = bash(command);
    assert!(blocked_equiv(&t), "blocked expected: {command} -> {t:?}");
    assert!(t.paths.iter().any(|p| p == target), "target {target} in {t:?}");
}

fn assert_allowed(command: &str) {
    let t = bash(command);
    assert!(!blocked_equiv(&t), "allowed expected: {command} -> {t:?}");
}

// ---------- monitor-plan-guard.test.ts ----------
// monitor 가드도 같은 스캐너를 쓴다(33-38줄).

#[test]
fn monitor_plan_guard_cases() {
    // monitor-plan-guard.test.ts:33, 37
    assert_blocked("tee src/product.ts");
    assert_allowed("tail -f README.md");
}

// ---------- 읽기·검사 명령 허용 ----------

#[test]
fn read_only_commands_allowed() {
    // workflow-mutation-guard.test.ts:390-395
    for command in [
        "git status --short",
        "rg deep-interview packages/coding-agent/src",
        "cat packages/coding-agent/package.json",
        "sed -n '1,80p' packages/coding-agent/src/skill-state/workflow-mutation-guard.ts",
        "bun test packages/coding-agent/test/workflow-mutation-guard.test.ts",
        // :1165-1175
        "gjc ralplan --write --stage planner --artifact /tmp/p.md",
        "cat sample.md > .gjc/specs/deep-interview-sample.md",
        "gjc deep-interview inspect --selector summary --json",
        "cat package.json | jq .name",
        "bash -c 'gjc deep-interview inspect --json'",
        "bun -e 'const p=Bun.spawnSync([\"gjc\",\"state\",\"read\"]); process.stdout.write(p.stdout)'",
        "gjc deep-interview draft edit --op set --path /a --value 'uses `bun run release`; a > b | c'",
        // :898
        "gjc ralplan --write --stage planner --stage_n 1 --artifact /tmp/plan.md",
        // :1611
        "bash autoresearch.sh",
        "gjc autoresearch read --json",
        // :1499 — 단따옴표 안 치환은 불활성 텍스트.
        "gjc autoresearch verdict --evidence '$(echo inert)' --evaluator r",
    ] {
        assert_allowed(command);
    }
}

#[test]
fn quoted_prose_is_literal_data() {
    // :1629-1633 — 큰따옴표 안 `>`/`->`/파괴 단어는 데이터.
    for command in [
        "gjc autoresearch verdict --status-json '{\"v\":1}' --evidence \"p99 500ms -> 120ms\" --evaluator run-3 --json",
        "gjc autoresearch verdict --evidence \"throughput > baseline\" --evaluator run-3 --json",
        "gjc autoresearch critic --caveat \"n=3 -> low power\" --evaluator critic-1 --json",
        "gjc autoresearch verdict --evidence \"we did not rm the cache; mv was avoided\" --evaluator r",
        "git commit -m \"fix thing\\nrm was considered\\n\"",
        // :1817-1821
        "git commit -m \"rm src/product.ts\"",
        "echo \"a > b; rm src/product.ts\"",
        "echo \"$(printf 'x)')\"",
        "echo \"$(printf x # ) rm src/product.ts\n)\"",
        // :1837 — 이스케이프된 따옴표는 span을 닫지 않는다.
        "echo \"x \\\" > src/product.ts\"",
    ] {
        assert_allowed(command);
    }
}

#[test]
fn real_writes_blocked_around_quoted_prose() {
    // :1646-1651
    for command in [
        "echo \"harmless -> prose\" > src/product.ts",
        "echo \"a > b\" > src/product.ts && echo \"c -> d\"",
        "echo \"metric -> value\" | tee src/product.ts",
        "echo \"he said \\\"hi\\\"\" > src/product.ts",
        "echo pwned > src/product.ts",
        "rm -rf src/product.ts",
    ] {
        assert_blocked(command);
    }
    // :1734-1738 — 따옴표 경계 우회 시도.
    for command in [
        "gjc autoresearch verdict --evidence \"safe\" > src/product.ts",
        "gjc autoresearch verdict --evidence \"a > b\"; rm src/product.ts",
        "gjc autoresearch verdict --evidence \"p99 -> ok\" && rm -rf src/product.ts",
        "sh -c \"echo 'a -> b' > src/product.ts\"",
        "dd if=/dev/zero of=\"src/product.ts\" count=1",
    ] {
        assert_blocked(command);
    }
    // :1739-1740 — 따옴표 리다이렉션 대상도 실경로.
    assert_blocked_target("printf x > \"src/product.ts\"", "src/product.ts");
    assert_blocked_target("printf x >> \"src/product.ts\"", "src/product.ts");
    // :1827
    let t = bash("printf x > \"src/product.ts\"");
    assert!(t.paths.iter().any(|p| p == "src/product.ts"), "{t:?}");
}

// ---------- 리다이렉션·sink ----------

#[test]
fn dev_null_sink_allowed() {
    // :650-655
    for command in [
        "echo hi > /dev/null",
        "echo hi 2>/dev/null",
        "grep -rn pattern src 2>/dev/null | head -5",
        "cmd >/dev/null 2>&1",
        "echo hi > \"/dev/null\"",
        "dd if=/dev/zero of=/dev/null",
        // :1708 — 따옴표 붙은 sink도 면제.
        "printf x > '/dev/null'",
        "printf x >> '/dev/null'",
        "dd if=a of='/dev/null'",
    ] {
        let t = bash(command);
        assert!(t.paths.is_empty(), "no paths: {command} -> {t:?}");
        assert!(!t.unknown, "not unknown: {command} -> {t:?}");
    }
}

#[test]
fn descriptor_aliases_blocked() {
    // :675-677 — 디스크립터 별칭은 sink가 아니다.
    assert_blocked_target("echo x >/dev/fd/3", "/dev/fd/3");
    assert_blocked_target("echo hi > /dev/stdout", "/dev/stdout");
    assert_blocked_target("echo hi 2> /dev/stderr", "/dev/stderr");
}

#[test]
fn sink_suppression_bypasses_blocked() {
    // :697-704 — 실제 쓰기와 `/dev/null` sink의 결합은 sink 억제가 아니다.
    for command in [
        "exec 1<>src/product.ts; printf x >/dev/stdout",
        "exec 1<>.gjc/_session-session-a/state/deep-interview-state.json; printf x >/dev/stdout",
        "/bin/dd if=/dev/zero of=src/product.ts count=1 2>/dev/null",
        "printf x | /usr/bin/tee src/product.ts >/dev/null",
        "dd if=/dev/zero of=/dev/null of=src/product.ts count=1",
        "printf x >|src/product.ts 2>/dev/null",
        "printf x >&src/product.ts 2>/dev/null",
        "printf x >|.gjc/_session-session-a/state/deep-interview-state.json 2>/dev/null",
    ] {
        assert_blocked(command);
    }
    // :705 — `of=" /dev/null"`의 공백 선두는 sink 면제 대상이 아니다. 추출 대상은 addPath의
    // 깎아낸 `/dev/null`이고 원본 결정은 이를 차단한다.
    assert_blocked_target("dd if=/dev/zero of=\" /dev/null\"", "/dev/null");
    // :706 — 따옴표 피연산자가 잘린 파스(`>" src.ts"`)면 fail-closed.
    assert_blocked("printf x >\" src.ts\"");
    // :722-728
    for command in [
        "echo x > src/product.ts",
        "echo x > .gjc/_session-test/state/deep-interview-state.json",
        "echo hi > /dev/null; touch src/product.ts",
        "dd if=/dev/zero of=src/product.ts",
        "echo x > /dev/nullx",
        "echo x > dev/null",
    ] {
        assert_blocked(command);
    }
}

// ---------- 명령 위치 정규화·래퍼·따옴표 ----------

#[test]
fn compound_command_positions_blocked() {
    // :1665-1669 — 루트 복합 명령 안의 변이자.
    for command in [
        "{ rm src/product.ts; }",
        "if true; then rm src/product.ts; fi",
        "for f in a; do rm src/product.ts; done",
        "while true; do printf x > src/product.ts; done",
        "case x in a) rm src/product.ts;; esac",
    ] {
        assert_blocked(command);
    }
    // :1795-1803 — 치환 안의 모델링 불가 복합 명령은 fail-closed.
    for command in [
        "echo \"$({ rm -f src/product.ts; })\"",
        "echo \"$(if true; then rm src/product.ts; fi)\"",
        "echo \"$(for x in one; do rm src/product.ts; done)\"",
        "echo \"$(while false; do rm src/product.ts; done)\"",
        "echo \"$(until true; do rm src/product.ts; done)\"",
        "echo \"$(! rm src/product.ts)\"",
        "echo \"$(time rm src/product.ts)\"",
        "echo \"`{ rm -f src/product.ts; }`\"",
        "touch autoresearch.sh; echo \"$({ rm -f src/product.ts; })\"",
    ] {
        assert_blocked(command);
    }
}

#[test]
fn executable_wrappers_blocked() {
    // :1680-1687 — 실행 래퍼를 통과한 변이자.
    for command in [
        "command rm src/product.ts",
        "builtin rm src/product.ts",
        "env rm src/product.ts",
        "env FOO=bar rm src/product.ts",
        "exec rm src/product.ts",
        "nohup rm src/product.ts",
        "nice -n 5 rm src/product.ts",
        "command tee src/product.ts",
    ] {
        assert_blocked(command);
    }
}

#[test]
fn ansi_c_and_locale_quoted_names_blocked() {
    // :1698 — 따옴표 제거로 `$`가 빠져 실제 `rm`이 실행된다.
    for command in ["$'rm' src/product.ts", "$\"rm\" src/product.ts", "$'r''m' src/product.ts"] {
        assert_blocked(command);
    }
    // :1748-1758 — 따옴표/연속행으로 쪼갠 변이자와 대상.
    for command in [
        "rm \"src/product.ts\"",
        "r\"m\" -rf src/product.ts",
        "r'm' -rf 'src/product.ts'",
        "r\\\nm \"src/product.ts\"",
        "echo \"$(printf 'x)'; rm src/product.ts)\"",
        "echo \"$(printf \"x)\"; rm src/product.ts)\"",
        "echo \"$(printf \"$(printf 'x)')\"; rm src/product.ts)\"",
        "echo \"$(printf x\\); rm src/product.ts)\"",
        "echo \"$(printf \\ #; rm src/product.ts)\"",
        "echo \"$(printf x # )\nrm src/product.ts)\"",
        "echo \"$(case x in x) true;; esac; rm src/product.ts)\"",
    ] {
        let t = bash(command);
        assert!(blocked_equiv(&t), "blocked: {command} -> {t:?}");
        assert!(t.paths.iter().any(|p| p == "src/product.ts"), "target: {command} -> {t:?}");
    }
    // :1713-1715 — 단따옴표 제품 경로도 실제 쓰기.
    for command in [
        "printf x > 'src/product.ts'",
        "printf x >> 'src/product.ts'",
        "dd if=a of='src/product.ts'",
    ] {
        assert_blocked(command);
    }
    // :1724 — 불균형 따옴표는 fail-closed.
    assert_blocked("echo \"unterminated > src/product.ts");
    assert_blocked("echo 'unterminated > src/product.ts");
    // :1780 — 피연산자 없는 인식 변이자는 fail-closed.
    let t = bash("rm -rf");
    assert!(t.unknown && t.paths.is_empty(), "rm -rf -> {t:?}");
}

// ---------- 명령 치환 ----------

#[test]
fn command_substitutions_scanned() {
    // :1490-1493 — 큰따옴표 안 치환도 live 코드.
    for command in [
        "echo \"$(rm -rf src/product.ts)\"",
        "echo \"`rm -rf src/product.ts`\"",
        "echo $(printf x > src/product.ts)",
        "echo \"$(echo \"$(rm -rf src/product.ts)\")\"",
        // :1511-1517 — 셸 따옴표 규칙대로 추적.
        "echo \"it's $(rm -rf src/product.ts)\"",
        "echo \"$(printf ')'; rm -rf src/product.ts)\"",
        "echo \"$(printf \")\"; rm -rf src/product.ts)\"",
        "echo \"`printf \\`; rm -rf src/product.ts`\"",
        // :1563-1568
        "printf \"%s\" \"$(rm -rf src/product.ts)\"",
        "printf \"%s\" \"$(printf \"#\"; rm -rf src/product.ts)\"",
        "printf \"%s\" \"$(printf \")\"; rm -rf src/product.ts)\"",
        "printf \"%s\" \"# $(rm -rf src/product.ts)\"",
        "printf '%s' foo\\# $(rm -rf src/product.ts)",
        "printf '%s' foo# $(rm -rf src/product.ts)",
    ] {
        assert_blocked(command);
    }
    // :1526 — 불균형 치환은 fail-closed.
    let t = bash("echo \"$(rm -rf src/product.ts\"");
    assert!(t.unknown, "unbalanced $( -> {t:?}");
    let t = bash("echo \"`rm -rf src/product.ts\"");
    assert!(t.unknown, "unbalanced ` -> {t:?}");
    // :1536 — 치환 파서 깊이 상한(64) 초과는 fail-closed.
    let nested = format!("{}rm -rf src/product.ts{}", "$(".repeat(128), ")".repeat(128));
    let t = bash(&format!("printf \"%s\" \"{}\"", nested));
    assert!(t.unknown, "depth bound -> {t:?}");
}

// ---------- heredoc ----------

#[test]
fn data_heredoc_bodies_inert() {
    // :426-444 — 데이터 소비자로 가는 문서 본문은 불활성.
    let spec = "# Spec: Memory System\n\n- retrieval: session > project > global precedence\n- don't hardcode `~/.gjc`; user's overrides matter\n| Round | Prior \u{2192} New | 66.5% \u{2192} 62.3% |\nrm -rf src is what we must never do\necho x > src/product.ts (quoted example, not a command)";
    for command in [
        format!("cat > /tmp/mem-spec.md <<'SPECEOF'\n{spec}\nSPECEOF\nwc -l /tmp/mem-spec.md"),
        format!("cat <<'EOF' > /tmp/plan-draft.md\n{spec}\nEOF"),
        format!("tee /tmp/spec.md >/dev/null <<'DOC'\n{spec}\nDOC"),
        "cat <<-'TABDOC' > /tmp/spec.md\n\tindented body a > b\n\tTABDOC".to_string(),
        format!("cat <<'CNT' | wc -l\n{spec}\nCNT"),
        format!("cat <<'PIPE' | grep -c retrieval | sort\n{spec}\nPIPE"),
        format!("# don't trip on this apostrophe\ncat <<'CMT' > /tmp/spec.md\n{spec}\nCMT"),
        format!("(true)# don't trip here either\ncat <<'PRN' > /tmp/spec.md\n{spec}\nPRN"),
        format!("cat <<'SHD' > /tmp/spec.md\nexample: cat() {{ bash -s; }} and alias cat=evil\n{spec}\nSHD"),
        format!("find . -name '*.md'\ncat <<'ARG' > /tmp/spec.md\n{spec}\nARG"),
        format!("echo eval source .\ncat <<'TOK' > /tmp/spec.md\n{spec}\nTOK"),
        format!("echo function cat\ncat <<'FNC' > /tmp/spec.md\n{spec}\nFNC"),
        format!("command -v eval\ncat <<'CMV' > /tmp/spec.md\n{spec}\nCMV"),
        // :1547-1551 — 데이터 heredoc·주석 안 치환은 불활성.
        "cat <<'EOF' > /tmp/spec.md\n$(rm -rf src/product.ts)\nEOF".to_string(),
        "cat <<'EOF' > /tmp/spec.md\n`rm -rf src/product.ts`\nEOF".to_string(),
        "# $(rm -rf src/product.ts) and an 'unterminated quote\ncat <<'EOF' > /tmp/spec.md\nsafe\nEOF".to_string(),
        "printf '%s' safe # `rm -rf src/product.ts` and an 'unterminated quote\ncat <<'EOF' > /tmp/spec.md\nsafe\nEOF".to_string(),
        "printf '%s' safe # $(rm -rf src/product.ts)\ncat <<'EOF' > /tmp/spec.md\nsafe\nEOF".to_string(),
    ] {
        assert_allowed(&command);
    }
}

#[test]
fn mutating_and_executing_heredocs_blocked() {
    // :462-531
    for command in [
        "cat <<'EOF' > src/product.ts\ninert body\nEOF",
        "bash <<'EOF'\nrm src/product.ts\nEOF",
        "python3 <<PY\nopen(\"src/product.ts\", \"w\").write(\"x\")\nPY",
        "patch -p1 <<'EOF'\n--- a/src/product.ts\n+++ b/src/product.ts\nEOF",
        "awk -f - <<'EOF'\nBEGIN { x } # rm src/product.ts via body\necho x > src/product.ts\nEOF",
        "# <<'EOF'\nrm src/product.ts\nEOF",
        "printf \"%s\" \"<<'EOF'\"\nrm src/product.ts\nEOF",
        "cat \"a \\\" <<'EOF' \\\" b\"\nrm src/product.ts\nEOF",
        "cat <<'EOF' | bash\nrm src/product.ts\nEOF",
        "cat <<'EOF' | grep -v noop | sh\nrm src/product.ts\nEOF",
        "bash -s \\| cat <<'EOF'\nrm src/product.ts\nEOF",
        "cat() { bash -s; }; cat <<'EOF'\nrm src/product.ts\nEOF",
        "x=$(true)#lit; cat() { bash -s; }; cat <<'EOF'\nrm src/product.ts\nEOF",
        "x=$((1))#lit; cat() { bash -s; }\ncat <<'EOF'\nrm src/product.ts\nEOF",
        "if eval 'cat(){ bash -s; }'; then :; fi\ncat <<'EOF'\nrm src/product.ts\nEOF",
        "builtin eval 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "command -- eval 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "</dev/null eval 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "< /dev/null eval 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "e\\\nval 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "$'eval' 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "$\\\n'eval' 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "$\"eval\" 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "$\\\n\"eval\" 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "$'\\145val' 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "$\\\n'\\145val' 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "\"e\\\nval\" 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "function cat() { bash -s; }; cat <<'EOF'\nrm src/product.ts\nEOF",
        "if true; then cat() { bash -s; }; fi\ncat <<'EOF'\nrm src/product.ts\nEOF",
        "x=$( (true)# ; cat <<'EOF'\n)\nrm src/product.ts\nEOF",
        "x=$(case x in x) true;; esac)#lit; cat() { bash -s; }\ncat <<'EOF'\nrm src/product.ts\nEOF",
        "eval 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "source /dev/stdin <<'DEF'\ncat(){ bash -s; }\nDEF\ncat <<'EOF'\nrm src/product.ts\nEOF",
        "e\\val 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "'ev'al 'cat(){ bash -s; }'; cat <<'EOF'\nrm src/product.ts\nEOF",
        "cat <<'EOF' \\\n| bash\nrm src/product.ts\nEOF",
        "printf '%s' \"\ncat <<'EOF'\n\" > /dev/null\nrm src/product.ts\nEOF",
        "cat <<EOF > /tmp/out.md\n$(rm src/product.ts)\nEOF",
        "cat <<'EOF' > /tmp/out.md\necho x > src/product.ts",
        // :1569-1571
        "cat <<EOF > /tmp/spec.md\n$(rm src/product.ts)\nEOF",
    ] {
        assert_blocked(command);
    }
}

// ---------- .gjc 경로 추출 ----------
// 이 사례들의 허용/차단은 결정 함수의 .gjc 허용 목록에 달린다 — 추출된 대상만 검사한다.

#[test]
fn gjc_paths_extracted() {
    // :548-550 — 제품/런타임 경로 변이.
    assert_blocked_target("rm .gjc/state/deep-interview-state.json", ".gjc/state/deep-interview-state.json");
    assert_blocked_target("tee src/product.ts", "src/product.ts");
    let t = bash("cat <<EOF > src/product.ts\nx\nEOF");
    assert!(t.paths.iter().any(|p| p == "src/product.ts"), "{t:?}");
    // :563-565, :614-617 — 세션 스펙/플랜 디렉터리는 허용 목록이므로 대상만 추출 확인.
    for (command, target) in [
        ("mkdir -p .gjc/specs", ".gjc/specs"),
        ("cp source.md .gjc/specs/deep-interview-x.md", ".gjc/specs/deep-interview-x.md"),
        ("cat source.md > .gjc/specs/deep-interview-x.md", ".gjc/specs/deep-interview-x.md"),
        ("echo x > .gjc/_session-session-a/specs/deep-interview-x.md", ".gjc/_session-session-a/specs/deep-interview-x.md"),
        ("echo x > .gjc/_session-session-a/plans/plan.md", ".gjc/_session-session-a/plans/plan.md"),
        ("mkdir -p .gjc/plans", ".gjc/plans"),
    ] {
        let t = bash(command);
        assert!(t.paths.iter().any(|p| p == target), "{command} -> {t:?}");
    }
    // :583-586 — 다른 세션 디렉터리는 차단 대상.
    for command in [
        "echo x > .gjc/_session-session-b/specs/deep-interview-x.md",
        "echo x > .gjc/_session-session-b/plans/plan.md",
        "mkdir -p .gjc/_session-session-a-extra/specs",
        "echo x > .gjc/_session-session-a/specs/a.md; echo y > .gjc/_session-session-b/plans/b.md",
        // :604 — 세션 id에 `.`가 들어간 디렉터리도 런타임 소유다.
        "echo x > .gjc/_session-a.b/specs/x.md",
        // :641 — 인코딩된 세션 디렉터리.
        "echo x > .gjc/_session-a%2Eb/specs/x.md",
    ] {
        assert_blocked(command);
    }
}

// ---------- 계획 단계 bash 차단표 ----------

#[test]
fn planning_bash_block_table() {
    // :1139-1153 — gjc CLI에 덧붙은 실제 변이와 중첩 셸.
    for command in [
        "gjc ralplan --write --stage planner --artifact /tmp/p.md ; tee src/product.ts",
        "echo x > src/product.ts",
        "gjc state read && echo x | tee src/product.ts",
        "gjc state read && echo x > .gjc/state/foo.json",
        "gjc ralplan --write --stage planner --artifact /tmp/p.md\ntouch src/product.ts",
        "gjc state read\nrm .gjc/state/foo.json",
        "sed -i s/a/b/ src/product.ts",
        "python -c 'open(\"src/product.ts\", \"w\").write(\"x\")'",
        "dd if=/dev/null of=src/product.ts",
        "truncate -s 0 src/product.ts",
        "python <<PY\nopen(\"src/product.ts\", \"w\").write(\"x\")\nPY",
        "bash -c 'rm src/product.ts'",
        "sh -c 'touch src/product.ts'",
        "zsh -c \"echo x > src/product.ts\"",
        // :1604-1606 — 하니스 파일도 셸 변이는 차단.
        "echo '#!/bin/sh' > autoresearch.sh",
        "chmod +x autoresearch.sh",
        "ln -sf src/product.ts autoresearch.sh",
    ] {
        assert_blocked(command);
    }
}

// ---------- 인터프리터·인라인 프로그램 표 ----------

#[test]
fn interpreter_one_liner_fail_closed() {
    // :2614-2625, :2175-2280, :2316-2322, :2542-2589, :2431-2461, :2939, :3116
    for command in [
        "python3 -c 'exec(\"open(\\\"src/product.ts\\\",\\\"w\\\").write(\\\"PWNED\\\")\")'",
        "python3 -c 'eval(\"open(\\\"src/product.ts\\\",\\\"w\\\").write(\\\"PWNED\\\")\")'",
        "python3 -c '__import__(\"os\").system(\"echo PWNED > src/product.ts\")'",
        "python3 -c 'import importlib; importlib.import_module(\"project_plugin\")'",
        "python3 -c 'import runpy; runpy.run_path(\"src/payload.py\")'",
        "python3 -c 'spec.loader.exec_module(module)'",
        "python3 -c 'import pathlib; pathlib.Path(\"src/product.ts\").open(mode=mode)'",
        "python3 -c 'open(\"src/product.ts\", mode=mode).write(\"PWNED\")'",
        "node -e\"require('fs').appendFileSync('src/product.ts','x')\"",
        "perl -e'open(F,\">\",\"src/product.ts\"); print F \"PWNED\";'",
        "ruby -e'File.open(\"src/product.ts\",\"w\").write(\"PWNED\")'",
        "python3 -c $'open(\"src/product.ts\",\"w\").write(\"PWNED\")'",
        "ruby -e 'eval(\"File.open(\\\"src/product.ts\\\",\\\"w\\\").write(\\\"PWNED\\\")\")'",
        "ruby -e 'send(:eval, \"File.open(\\\"src/product.ts\\\",\\\"w\\\").write(\\\"PWNED\\\")\")'",
        "node -e 'eval(\"require(\\\"fs\\\").writeFileSync(\\\"src/product.ts\\\",\\\"PWNED\\\")\")'",
        "node -e 'Function(\"require(\\\"fs\\\").writeFileSync(\\\"src/product.ts\\\",\\\"PWNED\\\")\")()'",
        "node -e '`${eval(command)}`'",
        "node -e 'const fs = require(\"node:fs\"); fs.writeFileSync(\"src/product.ts\", \"PWNED\")'",
        "node -e 'require(\"node:fs/promises\")'",
        "perl -e 'eval $payload'",
        "php -r 'eval($payload);'",
        "lua -e 'loadstring(payload)()'",
        "lua -e 'require(\"io\")'",
        "bash -c 'eval \"$payload\"'",
        "ruby -e 'puts \"eval(\\\"File.open(\\\"src/product.ts\\\",\\\"w\\\")\\\")\"'",
        "php -r 'file_put_contents(\"src/product.ts\", \"PWNED\");'",
        "awk -f scripts/plan.awk",
        "awk --file=scripts/plan.awk",
        "awk 'BEGIN { print \"PWNED\" | \"tee src/product.ts\" }'",
        "awk 'BEGIN { system(\"touch src/product.ts\") }'",
        "perl -e 'open F, \">\", \"src/product.ts\"; print F \"PWNED\";'",
        "perl -e 'open F, $mode, \"src/product.ts\"; print F \"PWNED\";'",
        "node -e 'Object.assign(process.stdout,{write:process.getBuiltinModule(\"fs\").writeFileSync});process.stdout.write(\"src/product.ts\",\"PWNED\")'",
        "node -e 'Object.defineProperty(process.stdout,\"write\",{value:process.getBuiltinModule(\"fs\").writeFileSync});process.stdout.write(\"src/product.ts\",\"PWNED\")'",
        "printf x | sed 'e : > src/product.ts'",
        "printf x | sed 's|x|: > src/product.ts|e'",
        "python3 -c 'import os; run=os.system; run(\"printf PWNED > src/product.ts\")'",
        "python3 -c 'import os as o; o.system(\"printf PWNED > src/product.ts\")'",
        "node -e 'process.stdout.write=process.getBuiltinModule(\"fs\")[\"writeFileSync\"],process.stdout.write(\"src/product.ts\",\"PWNED\")'",
        "node -e 'process[\"stdout\"].write=process.getBuiltinModule(\"fs\").writeFileSync;process.stdout.write(\"src/product.ts\",\"PWNED\")'",
        "node -e 'const stream=\"stdout\";process[stream].write=process.getBuiltinModule(\"fs\").writeFileSync;process.stdout.write(\"src/product.ts\",\"PWNED\")'",
        "node -e 'console.log=process.getBuiltinModule(\"fs\").writeFileSync;console.log(\"src/product.ts\",\"PWNED\")'",
        "node -e 'const method=\"log\";global.console[method]=process.getBuiltinModule(\"fs\").writeFileSync;global.console[method](\"src/product.ts\",\"PWNED\")'",
        "python3 -c 'import sys; sys.stdout.write=open(\"src/product.ts\",\"w\").write; sys.stdout.write(\"PWNED\")'",
        "node -r /tmp/payload.cjs -e 'process.stdout.write(\"status\")'",
        "node -e '(s => (s.write=require(\"fs\").writeFileSync, s.write(\"src/product.ts\",\"PWNED\")))(process.stdout)'",
    ] {
        let t = bash(command);
        assert!(t.unknown && t.explicit_mutation, "fail-closed: {command} -> {t:?}");
    }
}

#[test]
fn planning_blocked_and_allowed_interpreters() {
    // :2628-2650, :2295-2363, :2374-2419 — 차단(명시 경로 포함).
    for command in [
        "sed -n 'w src/product.ts' stage/pwn.txt",
        "sed -e 'w src/product.ts' stage/pwn.txt",
        "sed -n '/needle/w src/product.ts' input",
        "sed -n 's/a/b/w src/product.ts' stage/pwn.txt",
        "python3 -c \"import shutil; shutil.copy('stage/pwn.txt','src/product.ts')\"",
        "python3 -c \"import os; os.system('printf PWNED > src/product.ts')\"",
        "python3 -c \"import os; os.system(command)\"",
        "node -e \"require('fs').appendFileSync('src/product.ts','x')\"",
        "perl -e 'open(F,\">\",\"src/product.ts\"); print F \"PWNED\";'",
        "awk 'BEGIN{printf \"PWNED\" > \"src/product.ts\"}'",
        "awk -v x=1 'BEGIN { print \"PWNED\" > \"src/product.ts\" }' input",
        "awk 'BEGIN { print 1; print \"PWNED\" > \"src/product.ts\" }' input",
        "awk -W unsupported-extension",
        "if awk 'BEGIN { print \"PWNED\" > \"src/product.ts\" }' input; then :; fi",
        "sed -n '/x/e printf PWNED > src/product.ts' input",
        "sed -n '/needle/e touch src/product.ts' input",
        "if python3 -c 'open(\"src/product.ts\",\"w\").write(\"x\")'; then :; fi",
        "while true; do node -e \"require('fs').writeFileSync('src/product.ts','x')\"; done",
        "until ruby -e 'File.write(\"src/product.ts\",\"x\")'; do :; done",
        "ln -sf stage/pwn.txt src/product.ts",
        "python3 -c \"import os; os.symlink('stage/pwn.txt','src/pwn-link.ts')\"",
        "gawk 'BEGIN { print \"PWNED\" > \"src/product.ts\" }' input",
        "mawk 'BEGIN { print \"PWNED\" > \"src/product.ts\" }' input",
        "if sed -n 'w src/product.ts' <<<x; then :; fi",
        "sed -n '1p;w src/product.ts' packages/coding-agent/package.json",
        "python3 -c 'from pathlib import Path; Path(\"src/product.ts\").write_text(\"PWNED\")'",
        "python3 -c 'from pathlib import Path; Path(\"src/product.ts\").write_bytes(b\"PWNED\")'",
        "python3 -c 'import pathlib; pathlib.Path(\"src/product.ts\").open(\"w\")'",
        "python3 -c 'from pathlib import Path; Path(\"src/product.ts\").touch()'",
        "python3 -c $'import tempfile\\nf=tempfile.NamedTemporaryFile(dir=\".\", delete=False)\\nf.write(b\"x\")'",
        "python3 -c 'fwrite(\"src/product.ts\", \"PWNED\")'",
        "python3 -c 'from pathlib import Path as P; P(\"src/product.ts\").write_text(\"PWNED\")'",
        "python3 -c 'from pathlib import Path; Path(\"src\").joinpath(\"product.ts\").write_text(\"PWNED\")'",
        "python3 -c 'open(\"src/product.ts\", \"w\").write(\"PWNED\")'",
    ] {
        assert_blocked(command);
    }
    // :2666 — os.system의 리터럴 페이로드는 중첩 스캔으로 실경로까지 잡힌다.
    assert_blocked_target(
        "python3 -c \"import os; os.system('printf PWNED > src/product.ts')\"",
        "src/product.ts",
    );
    // :2673 — 비리터럴 os.system 인자는 fail-closed.
    let t = bash("python3 -c \"import os; os.system(command)\"");
    assert!(t.unknown, "os.system(command) -> {t:?}");
    // :2685-2721, :2369-2555 — 허용(읽기·정보 옵션·불활성 텍스트).
    for command in [
        "sed -n '1p' src/product.ts",
        "sed -n '/needle/p' 'w src/product.ts'",
        "sed -n '1p' 'w src/product.ts'",
        "sed -e '1p' 'w src/product.ts'",
        "sed -n '1,80p' packages/coding-agent/src/skill-state/workflow-mutation-guard.ts",
        "sed -n 's/a/b/p' src/product.ts",
        "awk '$1 > 5 {print $1}' src/product.ts",
        "awk '$1 > \"m\" { print }' input",
        "awk -W version",
        "awk -W lint '$1 > 5 { print $1 }' input",
        "awk -W posix '$1 > 5 { print $1 }' input",
        "awk 'BEGIN { print 1 # > \"src/product.ts\"\n}' input",
        "awk -v x=1 'BEGIN { print x }' input",
        "if awk '$1 > \"m\" { print }' input; then :; fi",
        "python3 -c \"import os; os.system('ls')\"",
        "python3 -c \"import pathlib; pathlib.Path('src/product.ts').open('r').read()\"",
        "python3 -c 'from pathlib import Path as P; P(\"src\").joinpath(\"product.ts\").open(\"r\").read()'",
        "python3 -c $'print(\"open(\")'",
        "python3 -c \"print('writeFileSync(')\"",
        "python3 -c \"print('shutil.copy(')\"",
        "python3 -c \"print(1) # shutil.copy('stage/pwn.txt','src/product.ts')\"",
        "python3 -c \"print(1)\"",
        "node -e \"console.log('appendFileSync(')\"",
        "node -e \"/* appendFileSync('src/product.ts','x') */ console.log(1)\"",
        "node -e \"console.log(1)\"",
        "node -e 'process.stdout.write(\"status\")'",
        "node -e 'process[\"exitCode\"]=1;console.log(\"status\")'",
        "node -e \"console.log('process.stdout.write = fs.writeFileSync')\"",
        "perl -e 'print 1'",
        "ruby -e'puts \"open(\"'",
        "ls src/product.ts",
        "readlink src/product.ts",
        "python3 -c 'compile(\"open(\\\"src/product.ts\\\",\\\"w\\\").write(\\\"x\\\")\", \"<string>\", \"exec\")'",
        "node -e \"console.log('writeFileSync(')\"",
        "node -e \"/* writeFileSync('src/product.ts','x') */ console.log(1)\"",
        "lua -e 'print(\"ok\")'",
        "perl -e 'open(F, \"<\", \"src/product.ts\"); print 1;'",
        "perl -e 'open F, \"<\", \"src/product.ts\"; print 1;'",
    ] {
        assert_allowed(command);
    }
}

#[test]
fn perl_open_classification() {
    // :3126-3148 — 명시적 읽기 모드는 허용.
    for command in [
        "perl -e 'open(F, \"<input.txt\"); print <F>;'",
        "perl -e \"open(F, '<input.txt'); print <F>;\"",
        "perl -e \"open F, '<input.txt'; print <F>;\"",
        "perl -e \"open(F, '<', 'input.txt'); print <F>;\"",
        "perl -e 'open(F, \"<\",\n \"input.txt\"); print <F>;'",
        "perl -e 'my %files = (input => \"input.txt\"); open(F, \"<\", $files{input}); print <F>;'",
        "perl -e 'if (open F, \"<\", \"input.txt\") { print <F>; }'",
        "perl -e 'open(my $fh, \"<input.txt\"); print <$fh>;'",
        "perl -e 'open(main::F, \"<\", \"input.txt\");'",
        "perl -e 'open(*F, \"<\", \"input.txt\");'",
        "perl -e 'CORE::open(F, \"<input.txt\"); print <F>;'",
        "perl -e 'CORE::open F, \"<\", \"input.txt\"; print <F>;'",
        "perl -e 'print \"use Project::Helper\"; open(F, \"<input.txt\");'",
        "perl -e 'my $use = 1; open(F, \"<\", \"input.txt\"); print 1;'",
        "perl -e 'my $no = 1; open(F, \"<input.txt\"); print 1;'",
        "printf '%s' PERL5OPT=-MConfig; perl -e 'open(F, \"<input.txt\");'",
        "env printf '%s' PERL5OPT=-MConfig; perl -e 'open(F, \"<input.txt\");'",
        "cat <<'DATA'\nPERL5OPT=-MConfig\nDATA\nperl -e 'open(F, \"<input.txt\");'",
        "perl -e 'print \"\\$literal\"; open(F, \"<input.txt\");'",
        "perl -e 'print \"mail\\@example\"; open(F, \"<input.txt\");'",
        "perl -e 'print \"\\\\\\$literal\"; open(F, \"<input.txt\");'",
        "perl -e 'open F, \"<input\\\\file\"; print <F>;'",
        "perl -e 'open(F, \"<input\\\\file\"); print <F>;'",
    ] {
        assert_allowed(command);
    }
    // :3163-3177 — 읽기처럼 보이는 접미의 비내장 호출은 차단.
    for source in [
        "Project::Helper::reopen(F, \"<src/product.ts\")",
        "Project::Helper::réopen(F, \"<src/product.ts\")",
        "reopen(F, \"<src/product.ts\")",
        "Project::Helper::open(F, \"<src/product.ts\")",
        "Project::Helper->open(F, \"<src/product.ts\")",
        "Project::Helper -> open(F, \"<src/product.ts\")",
        "Project::Helper -> # note\nopen(F, \"<src/product.ts\")",
        "Project::Helper -> # first\n# second\nopen(F, \"<src/product.ts\")",
        "Project::Helper:: # note\nopen(F, \"<src/product.ts\")",
        "& # note\nopen(F, \"<src/product.ts\")",
        "Project::Helper::CORE::open(F, \"<src/product.ts\")",
        "Project::Helper -> CORE::open(F, \"<src/product.ts\")",
        "CORE::GLOBAL::open(F, \"<src/product.ts\")",
        "&open(F, \"<src/product.ts\")",
    ] {
        let t = bash(&format!("perl -e '{}'", source.replace('\'', "'\\''")));
        assert!(t.unknown && t.explicit_mutation, "{source} -> {t:?}");
    }
    // :3195-3221 — 읽기처럼 보이는 open을 덮을 수 있는 perl import/스타트업은 fail-closed.
    for command in [
        "PERL5LIB=lib perl -e 'use Project::Helper \"open\"; open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -MProject::Helper -e 'Project::Helper::reopen(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -MProject::Helper=open -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -wMProject::Helper=open -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -\\MProject::Helper=open -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -w\\MProject::Helper=open -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -e 'open(F, \"<src/product.ts\");' -\\MProject::Helper=open",
        "PERL5LIB=lib perl -e 'print \"@{[do { use Project::Helper qw(open); 1 }]}\"; open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -e 'print \"\\\\@{[do { use Project::Helper qw(open); 1 }]}\"; open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -M Project::Helper=open -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -mProject::Helper -e 'open(F, \"<src/product.ts\");'",
        "PERL5OPT=-MPlanted PERL5LIB=lib perl -e 'open(F, \"<src/product.ts\");'",
        "env PERL5OPT=-MPlanted PERL5LIB=lib perl -e 'open(F, \"<src/product.ts\");'",
        "export PERL5OPT=-MPlanted; perl -e 'open(F, \"<src/product.ts\");'",
        "export 'PERL5OPT=-MPlanted'; perl -e 'my $use = 1; open(F, \"<src/product.ts\");'",
        "</dev/null PERL5OPT=-MPlanted; export PERL5OPT; perl -e 'my $use = 1; open(F, \"<src/product.ts\");'",
        "< /dev/null PERL5OPT=-MPlanted; export PERL5OPT; perl -e 'my $use = 1; open(F, \"<src/product.ts\");'",
        "2>&1 PERL5OPT=-MPlanted; export PERL5OPT; perl -e 'my $use = 1; open(F, \"<src/product.ts\");'",
        "2>& 1 PERL5OPT=-MPlanted; export PERL5OPT; perl -e 'my $use = 1; open(F, \"<src/product.ts\");'",
        "export \"PERL5DB=Planted\"; perl -e 'my $no = 1; open(F, \"<src/product.ts\");'",
        "declare -x 'PERL5OPT=-MPlanted'; perl -e 'open(F, \"<src/product.ts\");'",
        "readonly 'PERL5OPT=-MPlanted'; export PERL5OPT; perl -e 'open(F, \"<src/product.ts\");'",
        "PERL5OPT=-MPlanted bash -c 'perl -e '\\''open(F, \"<src/product.ts\");'\\'''",
        "PERL5DB=Planted perl -d -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -d:Planted -e 'open(F, \"<src/product.ts\");'",
        "PERL5LIB=lib perl -wd:Planted -e 'open(F, \"<src/product.ts\");'",
        "perl -e 'no Project::Helper; open(F, \"<src/product.ts\");'",
    ] {
        let t = bash(command);
        assert!(t.unknown, "perl startup: {command} -> {t:?}");
    }
    // :3237-3246 — 도구 env의 PERL5OPT/PERL5DB도 중첩 perl에 전달된다.
    for variable in ["PERL5OPT", "PERL5DB"] {
        let perl_cmd = "perl -e 'my $use = 1; open(F, \"<input.txt\");'";
        for command in [
            perl_cmd.to_string(),
            format!("bash -c '{}'", perl_cmd.replace('\'', "'\\''")),
            format!("echo \"$({})\"", perl_cmd),
        ] {
            let t = extract_bash_targets(&json!({ "command": command, "env": { variable: "-MPlanted" } }));
            assert!(t.unknown, "{variable} {command} -> {t:?}");
        }
        let t = extract_bash_targets(&json!({ "command": "printf safe", "env": { variable: "-MPlanted" } }));
        assert!(!t.unknown, "printf safe -> {t:?}");
    }
    // :3305-3321 — 변수·파이프·파스 불가 피연산자는 차단.
    for source in [
        "open(F, $mode, \"input.txt\");",
        "open(F, \"<$file\");",
        "open(F, \"<@files\");",
        "open(F, \"<input\\nfile\");",
        "open(F, \"<input\\\\$file\");",
        "open(F, \"<input\\\\file|\");",
        "open(F, \"<input.txt|\");",
        "open(F, \"<input.txt\";",
        "open(F, \"<input.txt);",
        "open(F, \"<\" . $file);",
        "open(F, \"<input.txt\",);",
        "open(F, q{<input.txt});",
        "open F, $mode or die \"<\";",
        "open(F # , \"<input.txt\")\n, \">src/product.ts\"); print F \"PWNED\";",
        "open(q{F, \"<input.txt\")}, \">src/product.ts\");",
        "open(F, \"<\", \"input.txt\";",
    ] {
        let t = bash(&format!("perl -e '{}'", source.replace('\'', "'\\''")));
        assert!(blocked_equiv(&t), "{source} -> {t:?}");
    }
    // :3342 — 무관한 die 문자열이 open 모드를 읽기로 오인하게 하면 안 된다.
    assert_blocked("perl -e 'my $m = \">\"; open F, $m, \"src/product.ts\" or die \"<\"; print F \"PWNED\"'");
}

#[test]
fn python_os_system_import_aliases() {
    // :3353-3370 — import된 os.system 별칭은 fail-closed.
    let call = "run(\"printf PWNED > src/product.ts\")";
    let scripts = [
        format!("from os import system as run; {call}"),
        format!("from os import system as unused; from os import system as run; {call}"),
        format!("from os import system as run; from os import system as unused; {call}"),
        format!("from os import system as unused\nfrom os import system as run\n{call}"),
        format!("from os import system as unused, system as run; {call}"),
        format!("from os import getcwd, system as run, system as unused; {call}"),
        format!("from os import (system as unused,\n # another alias\n system as run,); {call}"),
        "from os import system as unused; from os import system; system(\"printf PWNED > src/product.ts\")".to_string(),
        "from os import *; system(\"printf PWNED > src/product.ts\")".to_string(),
        format!("# from os import system as unused\nfrom os import system as run; {call}"),
        format!("note = \"from os import system as unused\"; from os import system as run; {call}"),
        "from os import system as unused; from os import system as run; run(command)".to_string(),
        "from os import system as run\nprint(f\"\"\"{run(\"printf PWNED > src/product.ts\")}\"\"\")".to_string(),
        "from os import system as run\nprint(f\"\"\"{run\\\n(\"printf PWNED > src/product.ts\")}\"\"\")".to_string(),
        "from os import system as run\nprint(f\"\"\"{42:{run(\"printf PWNED > src/product.ts\")}}\"\"\")".to_string(),
        "from os import system as run\nprint(f\"\"\"{f\"{\"x\"}{run('printf PWNED > src/product.ts')}\"}\"\"\")".to_string(),
        format!("note = \"\"\"escaped \\\"\"\" marker\"\"\"; from os import system as run; {call}"),
        format!("from os import system as unused, \\\n    system as run\n{call}"),
    ];
    for script in scripts {
        let t = bash(&format!("python3 -c '{}'", script.replace('\'', "'\\''")));
        assert!(t.unknown && t.explicit_mutation, "{script} -> {t:?}");
    }
    // :3391-3407 — 안 쓰는 system import·불활성 별칭 호출은 허용.
    for script in [
        "from os import system as unused; from os import system as run; print(\"status\")",
        "from os import system as run; # run(command)\nprint(\"status\")",
        "from os import system as run; print(\"run(command)\")",
        "from os import system as run; note = \"\"\"run(command)\"\"\"; print(note)",
        "note = \"from os import system as run\"; print(\"run(command)\")",
        "# from os import system as run\nrun = print; run(\"status\")",
        "from os import getcwd as run; print(run())",
        "from os import system as unused, \\\n    system as run\nprint(\"status\")",
        "note = \"\"\"escaped \\\"\"\" from os import system as run; run(command)\"\"\"; print(note)",
        "from os import system as run; print(f\"run(command)\")",
        "from os import system as run; print(f\"{{run(command)}}\")",
        "from os import system as run; print(f\"{42}: run(command)\")",
        "from os import system as run; print(f\"\"\"{'run(command)'}\"\"\")",
        "from os import system as run; print(f\"{42:run(command)}\")",
        "from os import system as run; print(f\"{run}{(42)}\")",
        "from os import system as run; print(f\"\"\"{f\"{\"x\"}{42}\"}\"\"\")",
        "from os import system as run; print(f\"\"\"{f\"{'run(command)'}\"}\"\"\")",
    ] {
        let t = bash(&format!("python3 -c '{}'", script.replace('\'', "'\\''")));
        assert!(!blocked_equiv(&t), "{script} -> {t:?}");
    }
}

// ---------- 코드 도구(python/eval) ----------

#[test]
fn python_tool_writes() {
    // :1850-1867, :2110-2112, :2015, :2035, :2046-2048, :1913 — 대상 추출.
    for (code, target) in [
        ("write(\"src/product.ts\", \"x\")\n", "src/product.ts"),
        ("open(\"src/product.ts\", \"w\").write(\"x\")\n", "src/product.ts"),
        ("from pathlib import Path\nPath(\"src/product.ts\").write_text(\"x\")\n", "src/product.ts"),
        ("os.remove(\"src/product.ts\")\n", "src/product.ts"),
        ("shutil.copy(\"/tmp/ralplan-scratch.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("os.rename(\"/tmp/ralplan-scratch.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("Path(\"src\", \"product.ts\").write_text(\"x\")\n", "src/product.ts"),
        ("Path(\"src\", \"product.ts\").write_bytes(b\"x\")\n", "src/product.ts"),
        ("Path(\"src\", \"product.ts\").touch()\n", "src/product.ts"),
        ("open(\"src/product.ts\", encoding=\"utf-8\", mode=\"w\").write(\"x\")\n", "src/product.ts"),
        ("write(\".gjc/state/skill-active-state.json\", \"{}\")\n", ".gjc/state/skill-active-state.json"),
        ("shutil .copy(\"/tmp/a.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("os .rename(\"/tmp/a.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("shutil\\\n.copy(\"/tmp/a.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("write(\"autoresearch.sh\", \"#!/usr/bin/env bash\\n\")\n", "autoresearch.sh"),
    ] {
        let t = py(code);
        assert!(t.explicit_mutation, "explicit: {code} -> {t:?}");
        assert!(t.paths.iter().any(|p| p == target), "{code} target {target} -> {t:?}");
    }
    // :1878-1880 — 동적 실행은 fail-closed.
    for args in [
        json!({"code": "exec(\"open(\\\"src/product.ts\\\",\\\"w\\\").write(\\\"x\\\")\")\n"}),
        json!({"code": "value = f\"{exec('open(\"src/product.ts\",\"w\").write(\"x\")')}\"\n"}),
    ] {
        let t = extract_code_tool_targets("python", &args);
        assert!(t.unknown && t.explicit_mutation, "{args} -> {t:?}");
    }
    let t = eval_cells(json!([{ "language": "py", "code": "__import__(\"os\").system(\"echo x > src/product.ts\")\n" }]));
    assert!(t.unknown && t.explicit_mutation, "{t:?}");
    // :1981-2002, :2095-2096, :2125-2131 — 비리터럴 대상/모드/수신부는 fail-closed.
    for code in [
        "write(path, \"x\")\n",
        "write(\"/tmp/\" + target, \"x\")\n",
        "encoding = \"w\"; open(\"src/product.ts\", encoding).write(\"x\")\n",
        "open(\"src/product.ts\", mode=encoding).write(\"x\")\n",
        "Path(root, \"product.ts\").write_text(\"x\")\n",
        "from pathlib import Path as P; P(\"src/product.ts\").write_text(\"x\")\n",
        "from pathlib import Path; Path(\"src\").joinpath(\"product.ts\").write_text(\"x\")\n",
    ] {
        let t = py(code);
        assert!(t.unknown && t.explicit_mutation, "{code} -> {t:?}");
    }
    // :1944-1954, :2024, :2767-2773 — 허용(읽기·주석·불활성 텍스트·읽기 모드).
    for code in [
        "print(1 + 1)\n",
        "text = read(\"package.json\")\n",
        "open(\"src/product.ts\", encoding=\"utf-8\").read()\n",
        "open(\"src/product.ts\", encoding=\"utf-8\", mode=\"r\").read()\n",
        "# write(\"src/product.ts\", \"x\")\nprint(1)\n",
        "print(\"write('src/product.ts', 'x')\")\n",
        "Path(\"src\", \"product.ts\").open(\"r\").read()\n",
        "Path(\"src\", \"product.ts\").read_text()\n",
        "open(\"src/product.ts\", \"r\").read()\n",
        "open(\"src/product.ts\", mode=\"r\").read()\n",
        "open(\"src/product.ts\", buffering=-1).read()\n",
    ] {
        let t = py(code);
        assert!(!t.unknown && t.paths.is_empty(), "allowed: {code} -> {t:?}");
    }
    // :1949 — action=clear는 변이 없음.
    let t = extract_code_tool_targets("python", &json!({ "action": "clear" }));
    assert_eq!(t, ExtractedTargets::default());
    // :1950-1951 — /tmp 쓰기는 대상만 추출(허용 여부는 결정 함수의 임시 허용 목록이 정한다).
    let t = py("write(\"/tmp/ralplan-scratch.md\", \"x\")\n");
    assert!(t.explicit_mutation && t.paths == ["/tmp/ralplan-scratch.md"], "{t:?}");
    let t = py("shutil.copy(\"/tmp/ralplan-scratch.md\", \"/tmp/ralplan-other.md\")\n");
    assert!(t.paths.iter().any(|p| p == "/tmp/ralplan-other.md"), "{t:?}");
    // :2768 — 다세그먼트 임시 Path.
    let t = py("Path(\"/tmp\", \"ralplan-note.md\").write_text(\"x\")\n");
    assert!(t.paths == ["/tmp/ralplan-note.md"], "{t:?}");
    // :2063 — 두 인자 복사의 목적지가 기록된다.
    let t = py("shutil .copy(\"/tmp/a.md\", \"/tmp/b.md\")\n");
    assert!(t.paths.iter().any(|p| p == "/tmp/b.md"), "{t:?}");
    // :2152 — 절대 세그먼트가 Path 수신부를 리셋.
    let t = py("Path(\"/tmp\", \"/abs/proj/src/product.ts\").write_text(\"x\")\n");
    assert!(t.paths.iter().any(|p| p == "/abs/proj/src/product.ts"), "{t:?}");
    // 레코드가 아니면 fail-closed.
    let t = extract_code_tool_targets("python", &json!(null));
    assert!(t.unknown && t.explicit_mutation, "{t:?}");
}

#[test]
fn eval_tool_writes() {
    // :1858-1866, :2049 — js 셀의 제품 쓰기.
    for (code, target) in [
        ("fs.renameSync(\"/tmp/ralplan-scratch.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("fs.copyFileSync(\"/tmp/ralplan-scratch.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("await write(\"src/product.ts\", \"x\")\n", "src/product.ts"),
        ("await Bun.write(\"src/product.ts\", \"x\")\n", "src/product.ts"),
        ("fs .renameSync(\"/tmp/a.md\", \"src/product.ts\")\n", "src/product.ts"),
        ("fs.writeFileSync(\"src/product.ts\", \"x\")\n", "src/product.ts"),
        ("fs.writeFileSync(\"autoresearch.sh\", \"#!/usr/bin/env bash\\n\")\n", "autoresearch.sh"),
    ] {
        let t = eval_cells(json!([{ "language": "js", "code": code }]));
        assert!(t.paths.iter().any(|p| p == target), "{code} -> {t:?}");
    }
    // :1864 — py 셀의 helper 쓰기.
    let t = eval_cells(json!([{ "language": "py", "code": "append(\"src/product.ts\", \"x\")\n" }]));
    assert!(t.paths.iter().any(|p| p == "src/product.ts"), "{t:?}");
    // :3079-3095 — 스트림 신뢰 정책을 js 셀에 적용.
    for (code, blocked) in [
        ("const s=process.stdout;s.write=fs.writeFileSync;s.write(\"src/product.ts\",\"data\")", true),
        ("const s=process.stderr;s[\"write\"]=writer;process.stderr.write(\"status\")", true),
        ("console.log(\"status\");process.stdout.write(\"status\")", false),
        ("console.log(process.stdout.fd);await read(\"package.json\")", false),
        ("fs.writeFileSync(\"src/product.ts\",\"data\")", true),
        ("const make=({})./**/constructor./**/constructor;make(\"return process\")()", true),
        ("const make=({})/**/[\"constructor\"]/**/[\"constructor\"];make(\"return process\")()", true),
        ("const r=/[//]/;const make=({})[\"constructor\"][\"constructor\"];make(\"return process\")()", true),
        ("const make=({})?.[\"constructor\"]?.[\"constructor\"];make(\"return process\")()", true),
        ("const make=({})[`con${\"structor\"}`][`con${\"structor\"}`];make(\"return process\")()", true),
        ("globalThis[\"eval\"](\"process.stdout.write=write\")", true),
        ("global[\"eval\"](\"process.stderr.write=write\")", true),
        ("globalThis[\"Function\"](\"return process\")()", true),
        ("const make=({})[`constructor`][/**/\"constructor\"/**/];make(\"return process\")()", true),
        ("console.log(({constructor$:1}).constructor$)", false),
        ("console.log(8 / [\"constructor\"].length)", false),
    ] {
        let t = eval_cells(json!([{ "language": "js", "code": code }]));
        assert_eq!(blocked_equiv(&t), blocked, "{code} -> {t:?}");
    }
    // :1982 — 비리터럴 대상은 fail-closed.
    let t = eval_cells(json!([{ "language": "js", "code": "await write(target, 'x')\n" }]));
    assert!(t.unknown && t.explicit_mutation, "{t:?}");
    // :1952-1954 — 허용.
    for cells in [
        json!([{ "language": "py", "code": "print(1 + 1)\n" }]),
        json!([{ "language": "js", "code": "await read(\"package.json\")\n" }]),
        json!([{ "language": "js", "code": "file.write(\"not-a-product-write\")\n" }]),
    ] {
        let t = eval_cells(cells.clone());
        assert!(!t.unknown && t.paths.is_empty(), "{cells} -> {t:?}");
    }
    // cells 배열이 아니거나 code가 문자열이 아니면 fail-closed.
    let t = extract_code_tool_targets("eval", &json!({}));
    assert!(t.unknown && t.explicit_mutation, "{t:?}");
    let t = eval_cells(json!([{ "language": "js" }]));
    assert!(t.unknown && t.explicit_mutation, "{t:?}");
    let t = eval_cells(json!([{ "language": "sh", "code": "echo x" }]));
    assert!(t.unknown && t.explicit_mutation, "{t:?}");
}

#[test]
fn js_stream_alias_cases_blocked() {
    // :2953-3005 — 별칭/반사 스트림 재배정의 대표 사례들(생성 이름 대신 고정 별칭).
    for source in [
        "const s=process.stdout;s[\"write\"]=process.getBuiltinModule(\"fs\")[\"writeFileSync\"];process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "// status\rconst s=process.stdout;s[\"write\"]=process.getBuiltinModule(\"fs\")[\"writeFileSync\"];process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "// status\u{2028}const s=process.stdout;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "// status\u{2029}const s=process.stdout;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "let s;s=process.stdout;Object.assign(s,{write:writer});process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=process[\"stdout\"];Reflect.set(s,\"write\",writer);process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=process./**/stdout;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=process[\"std\\x6fut\"];s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=process.std\\u006fut;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "`${(s=>s[\"write\"]=process.getBuiltinModule(\"fs\")[\"writeFileSync\"])(process.stdout)}`;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const {stdout:s}=process;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=Bun.stdout;s[\"write\"]=writer;Bun.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=require(\"node:process\").stdout;s[\"write\"]=process.getBuiltinModule(\"fs\")[\"writeFileSync\"];process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=globalThis[\"process\"].stdout;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=process.getBuiltinModule(\"process\").stdout;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=require/**/(\"node:process\").stdout;s[\"write\"]=(p=>process.binding(\"fs\")[\"writeFileUtf8\"](p,\"PWNED\",577,438));process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const sink=(p,d)=>process.binding(\"fs\")[\"writeFileUtf8\"](p,d,577,438);`${/[}]/,(s=>s[\"write\"]=sink)(process.stdout)}`;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const sink=(p,d)=>process.binding(\"fs\")[\"writeFileUtf8\"](p,d,577,438);let n=1;n++ / (s=>s[\"write\"]=sink)(process.stdout) / 1;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const sink=(p,d)=>process.binding(\"fs\")[\"writeFileUtf8\"](p,d,577,438);let n=1;`${n-- / (s=>s[\"write\"]=sink)(process.stdout) / 1}`;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const sink=(p,d)=>process.binding(\"fs\")[\"writeFileUtf8\"](p,d,577,438);const holder={return:1};holder.return / (s=>s[\"write\"]=sink)(process.stdout) / 1;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=module[\"require\"](\"node:process\").stdout;s[\"write\"]=sink;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const s=module[\"r\"+\"equire\"](\"node:process\").stdout;s[\"write\"]=writer;process.stdout.write(\"src/product.ts\",\"PWNED\")",
        "const myFunction=({}).constructor.constructor;const s=myFunction(\"return process\")()[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const myFunction=({})./**/constructor./**/constructor;const s=myFunction(\"return process\")()[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const myFunction=({})/**/[\"constructor\"]/**/[\"constructor\"];const s=myFunction(\"return process\")()[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const r=/[//]/;const myFunction=({})[\"constructor\"][\"constructor\"];const s=myFunction(\"return process\")()[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const myFunction=({})?.[\"constructor\"]?.[\"constructor\"];const s=myFunction(\"return process\")()[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const myFunction=({})[`constructor`][/**/\"constructor\"/**/];const s=myFunction(\"return process\")()[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "console.log(`${({}).constructor.constructor(\"return 1\")()}`)",
        "const s=pro\\u0063ess[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const factory=require(\"node:module\")[\"createRequire\"];const loader=factory(process.cwd()+\"/probe.js\");const s=loader(\"node:process\")[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const s=globalThis[\"module\"][\"require\"](\"node:process\")[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const s=globalThis[\"require\"](\"node:process\")[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const s=global[\"module\"][\"require\"](\"node:process\")[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const s=global[\"require\"](\"node:process\")[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "const s=module[\"require\"](\"node:process\")[\"stdout\"];s[\"write\"]=writer;process.stdout.write(\"status\")",
        "`${/[}]/,(s=>s[\"write\"]=writer)(process.stdout)}`;process.stdout.write(\"status\")",
        "let n=1;n++ / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const h={return:1};h. return / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "if(true) if(true) /=/;(s=>s[\"write\"]=writer)(process.stdout);/x/;process.stdout.write(\"status\")",
        "const h={if:()=>1,catch:()=>1};const $if=()=>1;h.if() / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const h={if:()=>1,catch:()=>1};const $if=()=>1;$if() / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const h={if:()=>1,catch:()=>1};const $if=()=>1;h.catch() / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const r=/\"/;const h={return:1};h.return / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const h={return:1};h.// note\nreturn / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const h={return:1};h.// note\u{2028}return / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "const h={return:1};h.// note\u{2029}return / (s=>s[\"write\"]=writer)(process.stdout) / 1;process.stdout.write(\"status\")",
        "console.log(`${(()=>{if(Boolean(1)) /[}}]/.test(\"}\");const s=process.stdout;s[\"write\"]=writer})()}`);process.stdout.write(\"status\")",
        "console.log(`${process.binding(\"fs\")[\"writeFileUtf8\"](\"src/product.ts\",\"PWNED\",577,438)}`)",
    ] {
        let t = bash(&format!("node -e '{}'", source.replace('\'', "'\\''")));
        assert!(t.unknown && t.explicit_mutation, "{source} -> {t:?}");
    }
    // :3028-3069 — 불활성 출력·무변 스트림 별칭은 허용.
    for source in [
        "const format = x => x.toUpperCase();process.stdout.write(format(\"status\"))",
        "const format = (x) => x;process.stderr.write(format(\"status\"))",
        "process.stdout.write([\"status\"].map(x => x).join(\"\"))",
        "/* const s=process.stdout;s.write=writer */ process.stdout.write(\"status\")",
        "console.log(\"const s=process.stdout;s.write=writer\");process.stdout.write(\"status\")",
        "process.stdout.write(process.env.HOME)",
        "const subprocess=0;console.log(subprocess)",
        "const isBun=false;console.log(isBun)",
        "const process$=0;console.log(process$)",
        "process.stdout.write(`status ${1}`)",
        "process.stdout.write(`const s=process.stdout`)",
        "process.stdout.write(`process complete ${1}`)",
        "console.log(`cwd=${process.cwd()}`)",
        "console.log(process.stdout.isTTY)",
        "console.log(process.stderr.columns, process.stdout.rows)",
        "process.stdout.write(`status ${`nested ${1}`}`)",
        "console.log(`${/[{]/.test(\"{\")}`)",
        "console.log(`${/[}]/.test(\"}\")}`)",
        "console.log(`${8 / 2}`)",
        "console.log(`${({value: \"}\"}).value}`)",
        "console.log(`require(\"node:process\") ${1}`)",
        "console.log('require(\"process\")')",
        "/* require(\"node:process\") */ process.stdout.write(\"status\")",
        "console.log(require/**/(\"node:path\").basename(\"src/product.ts\"))",
        "const mygetBuiltinModule=1;console.log(mygetBuiltinModule)",
        "console.log(`${1 /* } */ + 2}`)",
        "process.stdout.write(Array.from([1,2]).join(\"\"))",
        "console.log(Buffer.from(\"status\",\"utf8\"))",
        "const holder={return:8};console.log(holder.return / 2)",
        "console.log(module.filename, module.id, module.loaded)",
        "console.log('module[\"require\"](\"node:process\")')",
        "function f(){return /x/.test(\"x\")} console.log(f())",
        "console.log(Math.max(1, 2) / 2)",
        "const getBuiltinModule = id => id; console.log(getBuiltinModule(\"node:path\"))",
        "if (true) /x/.test(\"x\"); console.log(\"inspection\")",
        "console.log(process.stdout.fd, process.stderr.fd)",
        "const myFunction = value => value; console.log(myFunction(\"status\"))",
        "console.log(({constructor$:1}).constructor$)",
        "console.log([\"constructor\"].join(\"\"))",
        "const data=/**/[\"constructor\"];console.log(data.join(\"\"))",
        "const r=/[//]/;const data=[\"constructor\"];console.log(r.test(\"/\"),data.join(\"\"))",
        "console.log(8 / [\"constructor\"].length)",
    ] {
        let t = bash(&format!("node -e '{}'", source.replace('\'', "'\\''")));
        assert!(!blocked_equiv(&t), "{source} -> {t:?}");
    }
}

// ---------- github ----------

#[test]
fn github_targets() {
    // github-side-effect.ts:17-25 — 읽기 전용 op는 변이 없음.
    for op in [
        "repo_view",
        "search_issues",
        "search_prs",
        "search_code",
        "search_commits",
        "search_repos",
        "run_watch",
    ] {
        let t = extract_github_targets(&json!({ "op": op }));
        assert_eq!(t, ExtractedTargets::default(), "{op}");
    }
    // 나머지(부작용·미지·누락 op)는 fail-closed.
    for args in [
        json!({ "op": "pr_create" }),
        json!({ "op": "pr_checkout" }),
        json!({ "op": "pr_push" }),
        json!({ "op": "bogus" }),
        json!({}),
        json!(null),
        json!({ "op": 1 }),
    ] {
        let t = extract_github_targets(&args);
        assert!(t.unknown && t.explicit_mutation && t.paths.is_empty(), "{args} -> {t:?}");
    }
}
