//! `session_import` 단위 테스트: 인자 파서, provider 감지, 어댑터 변환, 구체화 왕복.

use super::command::{IMPORT_SESSION_USAGE, parse_import_session_args, ParsedArgs};
use super::detect::detect_session_import_format;
use super::provider_codex::parse_codex_rollout;
use super::claude::{parse_claude_code_transcript, parse_claude_export};
use super::provider_service::{ImportRequest, format_import_summary, import_provider_session_file, prepare_import};
use super::types::{FormatId, ProviderId, Role};

const CODEX_FIXTURE: &str = concat!(
    r#"{"type":"session_meta","timestamp":"2026-01-01T00:00:00.000Z","payload":{"id":"codex-session-123","cwd":"/tmp/proj","title":"Codex test session"}}"#,
    "\n",
    r#"{"type":"response_item","timestamp":"2026-01-01T00:00:01.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello codex"}]}}"#,
    "\n",
    r#"{"type":"response_item","timestamp":"2026-01-01T00:00:02.000Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi there"}]}}"#,
    "\n",
    r#"{"type":"response_item","timestamp":"2026-01-01T00:00:03.000Z","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\",\"-la\"]}"}}"#,
    "\n",
    r#"{"type":"response_item","timestamp":"2026-01-01T00:00:04.000Z","payload":{"type":"function_call_output","output":"file1\nfile2"}}"#,
    "\n",
    r#"{"type":"response_item","timestamp":"2026-01-01T00:00:05.000Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done listing"}]}}"#,
    "\n",
    r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:06.000Z","payload":{"type":"user_message","message":"second question"}}"#,
    "\n",
    r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:07.000Z","payload":{"type":"agent_message","message":"second answer"}}"#,
    "\n",
    r#"{"type":"turn_context","timestamp":"2026-01-01T00:00:08.000Z","payload":{}}"#,
    "\n",
    r#"{"type":"response_item","timestamp":"2026-01-01T00:00:09.000Z","payload":{"type":"weird_thing","x":1}}"#,
    "\n",
    "not json at all\n",
);

const CLAUDE_FIXTURE: &str = concat!(
    r#"{"type":"summary","summary":"Claude test session","leafUuid":"abc","sessionId":"claude-456","cwd":"/tmp/proj2"}"#,
    "\n",
    r#"{"type":"user","sessionId":"claude-456","cwd":"/tmp/proj2","timestamp":"2026-01-02T00:00:00.000Z","message":{"role":"user","content":"hello claude"}}"#,
    "\n",
    r#"{"type":"assistant","sessionId":"claude-456","timestamp":"2026-01-02T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#,
    "\n",
    r#"{"type":"user","sessionId":"claude-456","timestamp":"2026-01-02T00:00:02.000Z","message":{"role":"user","content":[{"type":"tool_result","content":"output text"}]}}"#,
    "\n",
    r#"{"type":"system","sessionId":"claude-456","timestamp":"2026-01-02T00:00:03.000Z","message":{}}"#,
    "\n",
    r#"{"type":"weird","sessionId":"claude-456"}"#,
    "\n",
);

const CLAUDE_EXPORT_FIXTURE: &str = concat!(
    r#"[{"uuid":"export-1","name":"Exported conv","created_at":"2026-01-03T00:00:00Z","chat_messages":["#,
    r#"{"sender":"human","created_at":"2026-01-03T00:00:01Z","content":[{"type":"text","text":"hi claude.ai"}]},"#,
    r#"{"sender":"assistant","created_at":"2026-01-03T00:00:02Z","text":"hello human"}]}]"#,
    "\n",
);

fn args_error(args: &str) -> String {
    match parse_import_session_args(args) {
        ParsedArgs::Error(m) => m,
        ParsedArgs::Ok { .. } => panic!("오류가 나와야 한다: {args}"),
    }
}

#[test]
fn parse_args_usage_and_options() {
    assert_eq!(args_error(""), IMPORT_SESSION_USAGE);
    assert_eq!(args_error("a.jsonl b.jsonl"), format!("Expected exactly one transcript file; got 2 arguments.\n{IMPORT_SESSION_USAGE}"));
    assert_eq!(args_error("--bogus x"), format!("Unknown option: --bogus\n{IMPORT_SESSION_USAGE}"));
    assert_eq!(args_error("x --provider"), format!("--provider must be codex or claude.\n{IMPORT_SESSION_USAGE}"));
    assert_eq!(args_error("x --provider=bogus"), format!("--provider must be codex or claude.\n{IMPORT_SESSION_USAGE}"));
    assert_eq!(args_error("x --provider codex --provider claude"), format!("Conflicting --provider values.\n{IMPORT_SESSION_USAGE}"));
    match parse_import_session_args("  'my file.jsonl' --provider codex ") {
        ParsedArgs::Ok { source_path, provider } => {
            assert_eq!(source_path, "my file.jsonl");
            assert_eq!(provider, Some(ProviderId::Codex));
        }
        ParsedArgs::Error(m) => panic!("파싱되어야 한다: {m}"),
    }
}

#[test]
fn detect_formats() {
    let codex = detect_session_import_format(CODEX_FIXTURE, None).expect("codex 감지");
    assert_eq!((codex.provider, codex.format), (ProviderId::Codex, FormatId::CodexRolloutJsonl));
    let claude = detect_session_import_format(CLAUDE_FIXTURE, None).expect("claude 감지");
    assert_eq!((claude.provider, claude.format), (ProviderId::Claude, FormatId::ClaudeCodeJsonl));
    let export = detect_session_import_format(CLAUDE_EXPORT_FIXTURE, None).expect("export 감지");
    assert_eq!((export.provider, export.format), (ProviderId::Claude, FormatId::ClaudeExportJson));

    let err = detect_session_import_format("hello world\n", None).expect_err("감지 실패");
    assert_eq!((err.code, err.phase), ("unsupported_format", "detect"));
    let err = detect_session_import_format(CODEX_FIXTURE, Some(ProviderId::Claude)).expect_err("provider 불일치");
    assert_eq!((err.code, err.phase), ("format_mismatch", "detect"));
    assert_eq!(
        err.message,
        "The source looks like a codex transcript (codex-rollout-jsonl) but --provider claude was requested."
    );
}

#[test]
fn codex_rollout_maps_messages_and_quarantine() {
    let r = parse_codex_rollout(CODEX_FIXTURE);
    assert_eq!(r.counts.mapped, 9);
    assert_eq!(r.counts.quarantined, 2);
    assert_eq!(r.quarantine.len(), 2);
    assert_eq!(r.quarantine[0].reason, "unknown_record");
    assert_eq!(r.quarantine[0].record, 10);
    assert_eq!(r.quarantine[1].reason, "invalid_json");
    assert_eq!(r.conversation.source_session_id.as_deref(), Some("codex-session-123"));
    assert_eq!(r.conversation.title.as_deref(), Some("Codex test session"));
    assert_eq!(r.conversation.cwd.as_deref(), Some("/tmp/proj"));
    assert_eq!(r.conversation.messages.len(), 4);
    let m = &r.conversation.messages;
    assert_eq!((m[0].role, m[0].text.as_str()), (Role::User, "hello codex"));
    assert_eq!((m[1].role, m[1].text.as_str()), (Role::Assistant, "hi there\n\ndone listing"));
    assert_eq!(
        m[1].tool_evidence.as_deref(),
        Some(["$ shell ls -la".to_string(), "→ file1 file2".to_string()].as_slice())
    );
    assert_eq!(m[2].text, "second question");
    assert_eq!(m[3].text, "second answer");
}

#[test]
fn claude_code_maps_messages_and_quarantine() {
    let r = parse_claude_code_transcript(CLAUDE_FIXTURE);
    assert_eq!(r.counts.mapped, 5);
    assert_eq!(r.counts.quarantined, 1);
    assert_eq!(r.quarantine[0].reason, "unknown_record");
    assert_eq!(r.conversation.source_session_id.as_deref(), Some("claude-456"));
    assert_eq!(r.conversation.title.as_deref(), Some("Claude test session"));
    assert_eq!(r.conversation.messages.len(), 2);
    let m = &r.conversation.messages;
    assert_eq!((m[0].role, m[0].text.as_str()), (Role::User, "hello claude"));
    assert_eq!((m[1].role, m[1].text.as_str()), (Role::Assistant, "hi"));
    assert_eq!(
        m[1].tool_evidence.as_deref(),
        Some(["$ Bash ls".to_string(), "→ output text".to_string()].as_slice())
    );
}

#[test]
fn claude_export_maps_messages() {
    let r = parse_claude_export(CLAUDE_EXPORT_FIXTURE);
    assert_eq!(r.counts.mapped, 2);
    assert_eq!(r.counts.quarantined, 0);
    assert_eq!(r.conversation.source_session_id.as_deref(), Some("export-1"));
    assert_eq!(r.conversation.title.as_deref(), Some("Exported conv"));
    assert_eq!(r.conversation.messages.len(), 2);
    assert_eq!(r.conversation.messages[0].text, "hi claude.ai");
    assert_eq!(r.conversation.messages[1].text, "hello human");
}

/// 격리 HOME 아래에서 준비+구체화 왕복: 세션 파일의 엔트리 형태와 요약을 확인한다.
#[test]
fn materialize_writes_expected_session_entries() {
    let _guard = crate::export_html::ownership_test_guard();
    let tmp = tempfile::tempdir().expect("tmpdir");
    let home = tmp.path().join("home");
    let agent = tmp.path().join("agent");
    let cwd = tmp.path().join("work");
    std::fs::create_dir_all(&home).expect("homedir");
    std::fs::create_dir_all(&cwd).expect("workdir");
    let _ = gjc_session::ownership::reset_session_ownership_for_tests();
    gjc_session::ownership::mode::with_test_hooks(|h| {
        h.home_override = Some(home.clone());
    });
    let source = tmp.path().join("codex.jsonl");
    std::fs::write(&source, CODEX_FIXTURE).expect("fixture");
    let paths = gjc_session::Paths::from_lookup(|k| {
        match k {
            "HOME" => Some(home.to_string_lossy().into_owned()),
            "GJC_CODING_AGENT_DIR" => Some(agent.to_string_lossy().into_owned()),
            _ => None,
        }
    })
    .expect("paths");

    let request = ImportRequest { source_path: source.to_str().expect("utf8 path"), provider: None, cwd: &cwd, paths: &paths };
    let prepared = prepare_import(&request).expect("prepare");
    assert!(prepared.context_text.contains("<imported-session provider=\"codex\" format=\"codex-rollout-jsonl\">"));
    assert!(prepared.context_text.contains("### User\n\nhello codex"));
    assert!(prepared.context_text.contains("$ shell ls -la"));
    assert!(prepared.context_text.ends_with("</imported-session>"));

    let completed = import_provider_session_file(&request).expect("import");
    assert!(completed.target_path.exists());
    let reopened = gjc_session::SessionManager::open(&completed.target_path).expect("reopen");
    assert_eq!(reopened.title(), Some("Codex test session"));
    let entries = reopened.entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].kind, "custom");
    assert_eq!(entries[0].field("customType").and_then(serde_json::Value::as_str), Some("session-import"));
    let data = entries[0].field("data").expect("provenance");
    assert_eq!(data.get("provider").and_then(serde_json::Value::as_str), Some("codex"));
    assert_eq!(data.get("counts").and_then(|c| c.get("mapped")).and_then(serde_json::Value::as_u64), Some(9));
    assert_eq!(entries[1].kind, "custom_message");
    assert_eq!(entries[1].field("display").and_then(serde_json::Value::as_bool), Some(true));
    assert_eq!(entries[1].field("attribution").and_then(serde_json::Value::as_str), Some("agent"));
    // 다시 열은 세션이 이어갈 수 있는 이력을 재구성한다.
    assert!(gjc_session::session::can_continue_persisted_history(&reopened.context().messages));

    let summary = format_import_summary(&completed);
    assert!(summary.starts_with("Imported Codex session (codex-rollout-jsonl) into a new GJC session.\n"));
    assert!(summary.contains("Messages: 4 reconstructed (9 records mapped, 2 quarantined)"));
    assert!(summary.ends_with("The original transcript file was not modified."));

    gjc_session::ownership::mode::with_test_hooks(|h| {
        h.home_override = None;
    });
    let _ = gjc_session::ownership::reset_session_ownership_for_tests();
}
