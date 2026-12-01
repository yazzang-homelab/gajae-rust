//! 도구 스키마. 원본 `coordinator-mcp/server.ts` `toolSchema`(583-1039)를 키 순서까지 옮겼다.
//! 답 스키마는 `question-gate-codec.ts` `buildCoordinatorAskAnswerSchema()`의 기본 인자 모양이다.
//! 모든 설명 문구는 Linux 기준이다(`read_artifact`는 신원 검사가 되는 플랫폼의 문구).

use serde_json::{Value, json};

use crate::contract::{EVENT_KINDS, TOOL_NAMES};

fn allow_mutation() -> Value {
    json!({"type": "boolean", "description": "Required and must be true for mutating tools."})
}

fn cwd() -> Value {
    json!({"type": "string", "description": "Canonicalized GJC worktree or project directory inside configured roots."})
}

fn session_id() -> Value {
    json!({"type": "string", "description": "GJC coordinator bridge session id."})
}

fn mpreset() -> Value {
    json!({
        "type": "string",
        "description": "Optional GJC model profile (`gjc --mpreset <profile>`). Unknown names are rejected with the available-profile listing."
    })
}

fn model_pin() -> Value {
    json!({
        "type": "string",
        "description": "Optional explicit model pin (`gjc --model <provider/model>`, e.g. cursor/claude-fable-5-xhigh). Unknown ids are rejected with the same not-found error as the CLI; when both model and mpreset are given, the explicit model wins exactly like `gjc --mpreset <p> --model <m>`."
    })
}

fn worktree() -> Value {
    json!({
        "type": "string",
        "description": "Name this session's git worktree and branch instead of the configured default, so concurrent sessions in one repository get isolated checkouts. Requires GJC_COORDINATOR_MCP_SESSION_COMMAND to select worktree mode. Without it every session in a repository shares one worktree derived from the repository's current branch."
    })
}

fn common() -> Value {
    json!({"type": "object", "properties": {}})
}

fn idempotency_key() -> Value {
    json!({"type": "string", "description": "Caller-provided idempotency key for durable coordinator mutation replay."})
}

/// `buildCoordinatorAskAnswerSchema()`(기본 인자: optionIds 없음, multi, allowEmpty).
pub fn ask_answer_schema() -> Value {
    let selected_items = json!({"type": "string", "pattern": "^opt_(?:[0-9]|[12][0-9]|3[01])$"});
    let selected_base = json!({"type": "array", "items": selected_items, "uniqueItems": true});
    let selected_only = json!({"type": "array", "items": selected_items, "uniqueItems": true, "minItems": 0});
    let selected_with_other = json!({"type": "array", "items": selected_items, "uniqueItems": true, "maxItems": 0});
    let bounded = |description: &str| {
        json!({"type": "string", "minLength": 1, "maxLength": 4096, "pattern": "\\S", "description": description, "x-maxUtf8Bytes": 4096})
    };
    let detail = "At least one non-whitespace character; maxLength counts Unicode code points and x-maxUtf8Bytes counts UTF-8 bytes.";
    json!({
        "title": "CoordinatorQuestionAnswerV1",
        "type": "object",
        "properties": {
            "selected": selected_base,
            "other": {"type": "boolean", "description": "set true to provide a free-text answer in `custom`"},
            "custom": bounded("free-text answer; required when `other` is true"),
            "action": {"type": "string", "enum": ["answer", "clarify"], "description": "set to `clarify` to ask about the choices without answering the round"},
            "question": bounded("clarification question; required when action is `clarify`"),
        },
        "additionalProperties": false,
        "oneOf": [
            {
                "type": "object",
                "properties": {"selected": selected_only, "other": {"const": false}, "action": {"const": "answer"}},
                "required": ["selected"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "properties": {
                    "selected": selected_with_other,
                    "other": {"const": true},
                    "custom": bounded(detail),
                    "action": {"const": "answer"},
                },
                "required": ["selected", "other", "custom"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "properties": {"action": {"const": "clarify"}, "question": bounded(detail)},
                "required": ["action", "question"],
                "additionalProperties": false,
            },
        ],
    })
}

fn delegate_description(plan: bool) -> &'static str {
    if plan {
        "Delegate consensus planning to GJC: start or reuse a session and submit /skill:ralplan. Return durable admission by default; await_completion=true additionally returns bounded completion observation, stopping at terminal, waiting_for_answer, or timeout. Replay remains subject to current authorization, path, model, mpreset, and worktree validation."
    } else {
        "Delegate execution to GJC: start or reuse a session and submit /skill:ultragoal. Return durable admission by default; await_completion=true additionally returns bounded completion observation, stopping at terminal, waiting_for_answer, or timeout. Replay remains subject to current authorization, path, model, mpreset, and worktree validation."
    }
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({"name": name, "description": description, "inputSchema": input_schema})
}

/// 원본 `toolSchema(name, "linux")`. 이름이 23개 밖이면 `None`(원본은 마지막 기본 줄로 떨어지지만 호출부가 23개만 넘긴다).
pub fn tool_schema(name: &str) -> Option<Value> {
    if !TOOL_NAMES.contains(&name) {
        return None;
    }
    Some(match name {
        "gjc_coordinator_register_session" => tool(
            name,
            "Re-register a broker-indexed GJC session with an established sidecar authority; use start_session for a new runtime. Tmux identifiers are advisory process metadata only.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "cwd": cwd(),
                    "tmux_session": {"type": "string"},
                    "tmux_target": {"type": "string"},
                    "visible": {"type": "boolean"},
                    "warp_attached": {"type": "boolean"},
                    "source": {"type": "string"},
                    "model": {"type": "string"},
                    "allow_mutation": allow_mutation(),
                    "idempotency_key": idempotency_key(),
                },
                "required": ["session_id", "cwd", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_start_session" => tool(
            name,
            "Start a broker-managed GJC session through canonical SDK lifecycle control. Set prepare_existing_thread to hold the session at prepared (endpoint-addressable, readiness withheld) so an existing chat thread can be bound before activation.",
            json!({
                "type": "object",
                "properties": {
                    "cwd": cwd(),
                    "prompt": {"type": "string"},
                    "prepare_existing_thread": {
                        "type": "boolean",
                        "description": "Create the session prepared instead of ready: no readiness is published and no initial prompt is accepted until gjc_coordinator_activate_session proves activation.",
                    },
                    "mpreset": mpreset(),
                    "model": model_pin(),
                    "worktree": worktree(),
                    "idempotency_key": idempotency_key(),
                    "allow_mutation": allow_mutation(),
                },
                "required": ["cwd", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_retire_start_session" => tool(
            name,
            "Retire a stranded start_session idempotency intent only after the exact indexed terminal-uncertain session identity has been proven exited and its endpoint is absent. This never signals or deletes a live process.",
            json!({
                "type": "object",
                "properties": {
                    "cwd": cwd(),
                    "session_id": session_id(),
                    "state_root": {"type": "string", "description": "Exact indexed SDK state root."},
                    "endpoint_generation": {"type": "number"},
                    "endpoint_mtime_ms": {"type": "number"},
                    "process_incarnation": {"type": "string"},
                    "host_incarnation": {"type": "string"},
                    "lifecycle_request_id": {"type": "string"},
                    "remote_create_key": {"type": "string"},
                    "creation_idempotency_key": {"type": "string"},
                    "request_digest": {"type": "string", "description": "SHA-256 of the original canonical start request."},
                    "idempotency_key": idempotency_key(),
                    "allow_mutation": allow_mutation(),
                },
                "required": [
                    "cwd", "session_id", "state_root", "endpoint_generation", "endpoint_mtime_ms", "process_incarnation",
                    "host_incarnation", "lifecycle_request_id", "remote_create_key", "creation_idempotency_key",
                    "request_digest", "idempotency_key", "allow_mutation",
                ],
            }),
        ),
        "gjc_coordinator_activate_session" => tool(
            name,
            "Activate a prepared session so it publishes the readiness it withheld. Requires the session's own proof at the exact endpoint generation, so it fails closed while no existing-thread binding has been applied.",
            json!({
                "type": "object",
                "properties": {"session_id": session_id(), "idempotency_key": idempotency_key(), "allow_mutation": allow_mutation()},
                "required": ["session_id", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_stop_session" => tool(
            name,
            "Close and reap a coordinator-created (ephemeral) SDK session through broker lifecycle control. Non-ephemeral user-registered sessions require both force and the force-stop capability.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "force": {"type": "boolean", "description": "Close a non-ephemeral session; requires the GJC_COORDINATOR_MCP_FORCE_STOP capability."},
                    "reason": {"type": "string", "description": "Optional audit reason recorded on the session.reaped event."},
                    "allow_mutation": allow_mutation(),
                },
                "required": ["session_id", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_send_prompt" => tool(
            name,
            "Create a durable turn, or set steer:true with the active turn_id to deliver requested input to that running turn. queue:true is only for a separate later task; it is not consumption acknowledgement.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "prompt": {"type": "string"},
                    "queue": {"type": "boolean"},
                    "steer": {"type": "boolean"},
                    "turn_id": {"type": "string", "description": "Required with steer:true; the existing active coordinator turn."},
                    "force": {"type": "boolean"},
                    "idempotency_key": idempotency_key(),
                    "allow_mutation": allow_mutation(),
                },
                "required": ["session_id", "prompt", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_read_turn" => tool(
            name,
            "Read authoritative durable turn state without terminal-pane inspection.",
            json!({"type": "object", "properties": {"session_id": session_id(), "turn_id": {"type": "string"}}, "required": ["turn_id"]}),
        ),
        "gjc_coordinator_await_turn" => tool(
            name,
            "Poll a durable turn for a bounded time. Observation expiry returns wait_expired:true (legacy ok:false, reason:timeout) without an MCP error. Inspect turn.status for completion; await again without resending the prompt.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "turn_id": {"type": "string"},
                    "timeout_ms": {"type": "number", "description": "Bounded await timeout in milliseconds, capped at 30 minutes."},
                    "poll_interval_ms": {"type": "number", "description": "Bounded polling interval in milliseconds, capped at 10 seconds."},
                },
                "required": ["turn_id"],
            }),
        ),
        "gjc_coordinator_submit_question_answer" => tool(
            name,
            "Submit a bounded structured answer by question id.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "turn_id": {"type": "string"},
                    "question_id": {"type": "string"},
                    "answer_binding": {"type": "string"},
                    "answer": ask_answer_schema(),
                    "idempotency_key": idempotency_key(),
                    "allow_mutation": allow_mutation(),
                },
                "required": ["session_id", "turn_id", "question_id", "answer_binding", "answer", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_report_status" => tool(
            name,
            "Write a bounded coordinator coordination status report.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "turn_id": {"type": "string"},
                    "status": {"type": "string"},
                    "summary": {"type": "string"},
                    "blocker": {"type": "string"},
                    "pr_url": {"type": "string"},
                    "evidence_paths": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Evidence must be inside configured artifact roots. Agent session logs are not automatically allowed.",
                    },
                    "idempotency_key": idempotency_key(),
                    "allow_mutation": allow_mutation(),
                },
                "required": ["status", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_read_artifact" => tool(
            name,
            "Read one bounded artifact from configured safe roots.",
            json!({"type": "object", "properties": {"path": {"type": "string", "description": "Artifact path inside configured safe roots."}}, "required": ["path"]}),
        ),
        "gjc_coordinator_read_status" => tool(
            name,
            "Read selected broker-indexed GJC session status from SDK discovery.",
            json!({"type": "object", "properties": {"session_id": session_id()}}),
        ),
        "gjc_coordinator_read_tail" => tool(
            name,
            "Read bounded last-assistant output through the session SDK, never terminal scrollback.",
            json!({"type": "object", "properties": {"session_id": session_id(), "lines": {"type": "number"}}}),
        ),
        "gjc_coordinator_list_questions" => tool(
            name,
            "List bounded structured questions for coordinator coordination.",
            json!({
                "type": "object",
                "properties": {"session_id": session_id(), "turn_id": {"type": "string"}, "status": {"type": "string"}},
                "required": ["session_id"],
            }),
        ),
        "gjc_coordinator_list_artifacts" => tool(name, "List known safe artifact roots for coordinator coordination.", common()),
        "gjc_coordinator_read_coordination_status" => tool(
            name,
            "Read coordinator coordination status. Omit session_id for an all-session namespace snapshot, or provide it to scope sessions, turns, questions, reports, and event summaries.",
            json!({"type": "object", "properties": {"session_id": session_id()}}),
        ),
        "gjc_coordinator_watch_events" => tool(
            name,
            "Long-poll the durable coordinator event journal for new bounded event records.",
            json!({
                "type": "object",
                "properties": {
                    "after_seq": {"type": "integer", "minimum": 0},
                    "session_id": session_id(),
                    "event_types": {"type": "array", "items": {"type": "string", "enum": EVENT_KINDS}},
                    "timeout_ms": {"type": "number", "description": "Bounded event long-poll timeout in milliseconds, capped at 30 seconds."},
                    "limit": {"type": "number"},
                },
            }),
        ),
        "gjc_coordinator_register_codex_handoff" => tool(
            name,
            "Register a Codex app-server resume handoff using only unix or loopback TCP endpoints.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": session_id(),
                    "thread_id": {"type": "string"},
                    "endpoint": {"type": "object", "description": "Codex app-server unix socket path or loopback TCP endpoint only."},
                    "token_file": {
                        "type": "string",
                        "description": "Token file under the configured Codex token root only; it must be an owner-only regular file of 1–4096 bytes with no CR or LF. Raw tokens are rejected and never persisted.",
                    },
                    "allow_mutation": allow_mutation(),
                    "idempotency_key": idempotency_key(),
                },
                "required": ["session_id", "thread_id", "endpoint", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_coordinator_read_codex_handoff" => tool(
            name,
            "Read a Codex app-server resume handoff and durable wake events.",
            json!({"type": "object", "properties": {"session_id": session_id()}, "required": ["session_id"]}),
        ),
        "gjc_coordinator_ack_codex_handoff" => tool(
            name,
            "Acknowledge a durable Codex app-server resume wake event.",
            json!({
                "type": "object",
                "properties": {"session_id": session_id(), "wake_key": {"type": "string"}, "allow_mutation": allow_mutation(), "idempotency_key": idempotency_key()},
                "required": ["session_id", "wake_key", "idempotency_key", "allow_mutation"],
            }),
        ),
        "gjc_delegate_plan" | "gjc_delegate_execute" => tool(name, delegate_description(name == "gjc_delegate_plan"), delegate_input_schema()),
        "gjc_coordinator_list_sessions" => tool(
            name,
            "Enumerate GJC sessions discovered on the broker under the allowed roots. Each entry reports `registered`: only sessions with `registered: true` can be used with the other coordinator tools. Calling read_status, read_tail, or send_prompt on an entry with `registered: false` returns not_found, and stop_session reports unknown_session; register it with gjc_coordinator_register_session first. The marker is a hint at listing time and can change between listing and use.",
            common(),
        ),
        _ => return None,
    })
}

fn delegate_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "cwd": cwd(),
            "task": {"type": "string", "description": "Delegated task or objective to run through the selected GJC workflow."},
            "prompt": {"type": "string", "description": "Alias for task; accepted when task is absent."},
            "allow_mutation": allow_mutation(),
            "idempotency_key": idempotency_key(),
            "session_id": {"type": "string", "description": "Optional existing GJC coordinator bridge session id to reuse; omitted starts a fresh session."},
            "codex_host_session_id": {
                "type": "string",
                "description": "Optional Codex resume-bridge correlation: the session_id previously passed to gjc_coordinator_register_codex_handoff. When set, the new delegate session auto-binds to that registration's Codex thread; ambient host-context inference is skipped.",
            },
            "queue": {"type": "boolean", "description": "When reusing a session with an active turn, queue instead of failing."},
            "force": {"type": "boolean", "description": "When reusing a session with an active turn, supersede it before sending."},
            "mpreset": mpreset(),
            "model": model_pin(),
            "worktree": worktree(),
            "await_completion": {
                "type": "boolean",
                "description": "Defaults to false: return after durable admission without completion observation. If true, observe until terminal, waiting_for_answer, or timeout. Once a complete response is committed, an identical admitted retry replays it instead of observing again.",
            },
            "timeout_ms": {"type": "number", "description": "Bounded await timeout in milliseconds, capped at 30 minutes like gjc_coordinator_await_turn."},
            "poll_interval_ms": {"type": "number", "description": "Bounded await polling interval."},
        },
        "required": ["cwd", "idempotency_key", "allow_mutation"],
    })
}

/// `tools/list`의 `result.tools`: 도구 23개 스키마를 계약 순서대로.
pub fn tools_list() -> Vec<Value> {
    TOOL_NAMES.iter().filter_map(|name| tool_schema(name)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 원본 `gjc-0.20.0`의 `tools/list` 응답 줄(0단계 실측). 바이트까지 같아야 한다.
    const GOLDEN: &str = include_str!("../tests/golden/tools-list.orig.json");

    #[test]
    fn tools_list_matches_original_bytes() {
        let response = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": tools_list()}});
        assert_eq!(serde_json::to_string(&response).unwrap(), GOLDEN.trim_end_matches('\n'));
    }

    #[test]
    fn every_contract_tool_has_a_schema_and_unknown_has_none() {
        assert_eq!(tools_list().len(), 23);
        assert!(tool_schema("gjc_coordinator_nope").is_none());
    }
}
