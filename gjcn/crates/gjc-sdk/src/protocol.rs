//! SDK 프로토콜 3 연산 레지스트리 및 분류기.
//!
//! 원본 `sdk/protocol/operation-registry.ts`, `sdk/protocol/client-control-contracts.ts`,
//! `sdk/protocol/adapter-validation.ts`의 Rust 정본이다.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKind {
    Control,
    Global,
    Query,
    Reverse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Idempotency {
    Idempotent,
    Ordered,
    FastLane,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationSpec {
    pub id: &'static str,
    pub sdk_id: &'static str,
    pub kind: OperationKind,
    pub idempotency: Idempotency,
    pub declares_live_session: bool,
    pub secure_local: bool,
}

pub const TURN_RESULT_PROMPT_ALIAS: &str = "turn.prompt_status";
pub const TURN_RESULT_SKILL_ALIAS: &str = "skill.invoke_status";

pub const AUTHORIZATION_QUERY_OPERATIONS: &[&str] = &[
    "auth.providers.status",
    "auth.status",
    "auth.read",
    "auth.accounts.list",
];

pub const AUTHORIZATION_MUTATION_OPERATIONS: &[&str] = &[
    "auth.start",
    "auth.answer",
    "auth.cancel",
    "auth.apiKey.store",
    "auth.accounts.remove",
    "auth.import.discover",
    "auth.import.apply",
];

pub const PROVIDER_SETUP_QUERY_OPERATIONS: &[&str] = &[
    "provider.presets.list",
    "provider.endpoint.get",
];

pub const PROVIDER_SETUP_MUTATION_OPERATIONS: &[&str] = &[
    "provider.preset.add",
    "provider.custom.add",
    "provider.endpoint.set",
];

/// 보안 로컬 권한(`__sdkLocalGrant`)으로만 호출할 수 있는 연산(원본 `SECURE_LOCAL_OPERATIONS`).
pub const SECURE_LOCAL_OPERATIONS: &[&str] = &[
    "auth.login",
    "auth.providers.status",
    "auth.status",
    "auth.start",
    "auth.read",
    "auth.answer",
    "auth.cancel",
    "auth.apiKey.store",
    "auth.accounts.list",
    "auth.accounts.remove",
    "auth.import.discover",
    "auth.import.apply",
    "provider.presets.list",
    "provider.endpoint.get",
    "provider.preset.add",
    "provider.custom.add",
    "provider.endpoint.set",
];

pub const SDK_PREFERENCE_QUERY_OPERATIONS: &[&str] = &["model.roles.get"];
pub const SDK_PREFERENCE_CONTROL_OPERATIONS: &[&str] = &[
    "model.role.set",
    "model.select",
    "model.profile.select",
    "config.write",
];

pub const SIDE_CONVERSATION_MUTATIONS: &[&str] = &[
    "btw.open",
    "btw.submit",
    "btw.cancel",
    "btw.close",
];
pub const SIDE_CONVERSATION_QUERIES: &[&str] = &["btw.read"];

/// `enforce` 모드에서 다른 프로세스가 점유한 세션일 때 `live_session` 오류를 선언하는 제어 연산(원본 `operation-registry.ts`).
pub const LIVE_SESSION_CONTROL_IDS: &[&str] = &[
    "C01", "C03", "C05", "C09", "C10", "C15", "C16", "C21", "C25", "C37", "C41", "C42", "C47",
    "C48", "C77", "C78", "C79",
];

/// `fast_lane` 제어 연산 ID 목록(원본 `operation-registry.ts`).
pub const FAST_LANE_CONTROL_IDS: &[&str] = &[
    "C25", "C52", "C59", "C60", "C38", "C65", "C66", "C67", "C68", "C85", "C86", "C87", "C69",
    "C70", "C80", "C81", "C82", "C83", "C90", "C91", "C92",
];

/// 멱등 제어 연산 ID 목록(원본 `operation-registry.ts`).
pub const IDEMPOTENT_CONTROL_IDS: &[&str] = &["C04", "C24", "C26", "C43", "C51"];

const fn control(id: &'static str, sdk_id: &'static str, idempotency: Idempotency, declares_live_session: bool, secure_local: bool) -> OperationSpec {
    OperationSpec { id, sdk_id, kind: OperationKind::Control, idempotency, declares_live_session, secure_local }
}

const fn global(id: &'static str, sdk_id: &'static str) -> OperationSpec {
    OperationSpec { id, sdk_id, kind: OperationKind::Global, idempotency: Idempotency::Idempotent, declares_live_session: false, secure_local: false }
}

const fn query(id: &'static str, sdk_id: &'static str, secure_local: bool) -> OperationSpec {
    OperationSpec { id, sdk_id, kind: OperationKind::Query, idempotency: Idempotency::Idempotent, declares_live_session: false, secure_local }
}

const fn reverse(id: &'static str, sdk_id: &'static str) -> OperationSpec {
    OperationSpec { id, sdk_id, kind: OperationKind::Reverse, idempotency: Idempotency::Ordered, declares_live_session: false, secure_local: false }
}

/// 전체 SDK 프로토콜 3 연산 표(원본 `OPERATIONS`).
pub const OPERATIONS: &[OperationSpec] = &[
    // Controls (C01..C92, permanent IDs)
    control("C01", "turn.prompt", Idempotency::Ordered, true, false),
    control("C02", "turn.steer", Idempotency::Ordered, false, false),
    control("C03", "turn.follow_up", Idempotency::Ordered, true, false),
    control("C04", "turn.abort", Idempotency::Idempotent, false, false),
    control("C05", "turn.abort_and_prompt", Idempotency::Ordered, true, false),
    control("C06", "ask.answer", Idempotency::Ordered, false, false),
    control("C07", "workflow.gate_answer", Idempotency::Ordered, false, false),
    control("C08", "workflow.plan_approve", Idempotency::Ordered, false, false),
    control("C09", "skill.invoke", Idempotency::Ordered, true, false),
    control("C10", "mode.plan.set", Idempotency::Ordered, true, false),
    control("C11", "mode.goal.operate", Idempotency::Ordered, false, false),
    control("C12", "todo.replace", Idempotency::Ordered, false, false),
    control("C13", "model.set", Idempotency::Ordered, false, false),
    control("C14", "model.cycle", Idempotency::Ordered, false, false),
    control("C15", "thinking.set", Idempotency::Ordered, true, false),
    control("C16", "thinking.cycle", Idempotency::Ordered, true, false),
    control("C17", "permission_mode.set", Idempotency::Ordered, false, false),
    control("C18", "queue.steering_mode.set", Idempotency::Ordered, false, false),
    control("C19", "queue.follow_up_mode.set", Idempotency::Ordered, false, false),
    control("C20", "queue.tool_interrupt_policy.set", Idempotency::Ordered, false, false),
    control("C21", "compaction.run", Idempotency::Ordered, true, false),
    control("C22", "compaction.auto.set", Idempotency::Ordered, false, false),
    control("C23", "retry.auto.set", Idempotency::Ordered, false, false),
    control("C24", "retry.abort", Idempotency::Idempotent, false, false),
    control("C25", "bash.execute", Idempotency::FastLane, true, false),
    control("C26", "bash.abort", Idempotency::Idempotent, false, false),
    control("C27", "session.new", Idempotency::Ordered, false, false),
    control("C28", "session.fork", Idempotency::Ordered, false, false),
    control("C29", "session.resume", Idempotency::Ordered, false, false),
    control("C30", "session.close", Idempotency::Ordered, false, false),
    control("C31", "session.switch", Idempotency::Ordered, false, false),
    control("C32", "session.branch", Idempotency::Ordered, false, false),
    control("C33", "session.rename", Idempotency::Ordered, false, false),
    control("C34", "session.handoff", Idempotency::Ordered, false, false),
    control("C35", "session.export_html", Idempotency::Ordered, false, false),
    control("C36", "config.patch", Idempotency::Ordered, false, false),
    control("C37", "runtime.reload", Idempotency::Ordered, true, false),
    control("C38", "auth.login", Idempotency::FastLane, false, true),
    control("C39", "host_tools.register", Idempotency::Ordered, false, false),
    control("C40", "host_uri.register", Idempotency::Ordered, false, false),
    control("C41", "service_tier.set", Idempotency::Ordered, true, false),
    control("C42", "tools.active.set", Idempotency::Ordered, true, false),
    control("C43", "queue.message.remove", Idempotency::Idempotent, false, false),
    control("C44", "queue.message.move", Idempotency::Ordered, false, false),
    control("C45", "queue.message.update", Idempotency::Ordered, false, false),
    control("C46", "extension.set_enabled", Idempotency::Ordered, false, false),
    control("C47", "context.clear", Idempotency::Ordered, true, false),
    control("C48", "session.delete", Idempotency::Ordered, true, false),
    control("C49", "session.cwd.move", Idempotency::Ordered, false, false),
    control("C50", "retry.last", Idempotency::Ordered, false, false),
    control("C51", "retry.now", Idempotency::Idempotent, false, false),
    control("C52", "bash.background", Idempotency::FastLane, false, false),
    control("C53", "model.profile.set", Idempotency::Ordered, false, false),
    control("C54", "turn.image.begin", Idempotency::Ordered, false, false),
    control("C55", "turn.image.append", Idempotency::Ordered, false, false),
    control("C56", "turn.image.finish", Idempotency::Ordered, false, false),
    control("C57", "turn.image.discard", Idempotency::Ordered, false, false),
    control("C58", "permission.channel.set", Idempotency::Ordered, false, false),
    control("C59", "permission.respond", Idempotency::FastLane, false, false),
    control("C60", "btw.ask", Idempotency::FastLane, false, false),
    control("C61", "model.role.set", Idempotency::Ordered, false, false),
    control("C62", "model.select", Idempotency::Ordered, false, false),
    control("C63", "model.profile.select", Idempotency::Ordered, false, false),
    control("C64", "config.write", Idempotency::Ordered, false, false),
    control("C65", "auth.start", Idempotency::FastLane, false, true),
    control("C66", "auth.answer", Idempotency::FastLane, false, true),
    control("C67", "auth.cancel", Idempotency::FastLane, false, true),
    control("C68", "auth.apiKey.store", Idempotency::FastLane, false, true),
    control("C69", "operator.execute", Idempotency::FastLane, false, false),
    control("C70", "operator.cancel", Idempotency::FastLane, false, false),
    control("C72", "activity.cancel", Idempotency::Ordered, false, false),
    control("C73", "activity.pause", Idempotency::Ordered, false, false),
    control("C74", "activity.resume", Idempotency::Ordered, false, false),
    control("C75", "activity.delete", Idempotency::Ordered, false, false),
    control("C76", "activity.acknowledge", Idempotency::Ordered, false, false),
    control("C77", "mcp.suspend", Idempotency::Ordered, true, false),
    control("C78", "mcp.resume", Idempotency::Ordered, true, false),
    control("C79", "mcp.reconnect", Idempotency::Ordered, true, false),
    control("C80", "btw.open", Idempotency::FastLane, false, false),
    control("C81", "btw.submit", Idempotency::FastLane, false, false),
    control("C82", "btw.cancel", Idempotency::FastLane, false, false),
    control("C83", "btw.close", Idempotency::FastLane, false, false),
    control("C84", "session.revise", Idempotency::Ordered, false, false),
    control("C85", "auth.accounts.remove", Idempotency::FastLane, false, true),
    control("C86", "auth.import.discover", Idempotency::FastLane, false, true),
    control("C87", "auth.import.apply", Idempotency::FastLane, false, true),
    control("C90", "provider.preset.add", Idempotency::FastLane, false, true),
    control("C91", "provider.custom.add", Idempotency::FastLane, false, true),
    control("C92", "provider.endpoint.set", Idempotency::FastLane, false, true),
    // Globals (G01..G11)
    global("G01", "session.list"),
    global("G02", "session.get_endpoint"),
    global("G03", "session.create"),
    global("G04", "session.fork"),
    global("G05", "session.resume"),
    global("G06", "session.close"),
    global("G07", "session.delete"),
    global("G08", "session.reconcile_uncertain"),
    global("G09", "session.spawn"),
    global("G10", "session.lookup"),
    global("G11", "session.revise"),
    // Queries (Q01..Q56, Q28 vacant)
    query("Q01", "transcript.list", false),
    query("Q02", "transcript.body", false),
    query("Q03", "context.get", false),
    query("Q04", "goal.list/get", false),
    query("Q05", "todo.list", false),
    query("Q06", "diff.list_files", false),
    query("Q07", "diff.list_hunks", false),
    query("Q08", "diff.read_hunk", false),
    query("Q09", "usage.get", false),
    query("Q10", "models.list/current", false),
    query("Q11", "skill.list/state", false),
    query("Q12", "workflow.gates.list", false),
    query("Q13", "config.list/get", false),
    query("Q14", "session.metadata", false),
    query("Q15", "session.stats", false),
    query("Q16", "session.branch_candidates", false),
    query("Q17", "session.last_assistant", false),
    query("Q18", "runtime.capabilities", false),
    query("Q19", "auth.providers", false),
    query("Q20", "tools.list", false),
    query("Q21", "queue.messages.list", false),
    query("Q22", "extensions.list", false),
    query("Q23", "resource.body", false),
    query("Q24", "artifact.read", false),
    query("Q25", "runtime.jobs.list", false),
    query("Q26", "turn.result", false),
    query("Q27", "models.profiles.list", false),
    query("Q29", "providers.list/active", false),
    query("Q30", "session.checkpoint", false),
    query("Q31", "turn.steer_status", false),
    query("Q32", "session.progress", false),
    query("Q33", "permission.requests.list", false),
    query("Q34", "ask.requests.list", false),
    query("Q35", "model.roles.get", false),
    query("Q36", "auth.providers.status", true),
    query("Q37", "auth.status", true),
    query("Q38", "auth.read", true),
    query("Q39", "operator.read", false),
    query("Q40", "activity.snapshot", false),
    query("Q41", "activity.detail", false),
    query("Q42", "mcp.snapshot", false),
    query("Q43", "composer.catalog", false),
    query("Q44", "composer.complete", false),
    query("Q45", "session.info", false),
    query("Q46", "btw.read", false),
    query("Q47", "diff.scopes", false),
    query("Q48", "diff.summary", false),
    query("Q49", "diff.file", false),
    query("Q50", "auth.accounts.list", true),
    query("Q55", "provider.presets.list", true),
    query("Q56", "provider.endpoint.get", true),
    // Reverse (R01..R06)
    reverse("R01", "terminal.create/output/release/wait"),
    reverse("R02", "filesystem.read/write"),
    reverse("R03", "permission.request"),
    reverse("R04", "ui.select/confirm/input/editor/open_url"),
    reverse("R05", "host_tool.invoke/cancel/update/result"),
    reverse("R06", "host_uri.read/write/cancel/result"),
];

pub fn find_operation(kind: OperationKind, name_or_id: &str) -> Option<&'static OperationSpec> {
    if kind == OperationKind::Query && (name_or_id == TURN_RESULT_PROMPT_ALIAS || name_or_id == TURN_RESULT_SKILL_ALIAS) {
        return OPERATIONS.iter().find(|op| op.kind == OperationKind::Query && op.id == "Q26");
    }
    OPERATIONS.iter().find(|op| op.kind == kind && (op.sdk_id == name_or_id || op.id == name_or_id))
}

pub fn is_secure_local_operation(operation: &str) -> bool {
    SECURE_LOCAL_OPERATIONS.contains(&operation)
}

pub fn is_authorization_control_operation(operation: &str) -> bool {
    AUTHORIZATION_QUERY_OPERATIONS.contains(&operation) || AUTHORIZATION_MUTATION_OPERATIONS.contains(&operation)
}

pub fn is_provider_setup_operation(operation: &str) -> bool {
    PROVIDER_SETUP_QUERY_OPERATIONS.contains(&operation) || PROVIDER_SETUP_MUTATION_OPERATIONS.contains(&operation)
}

pub fn is_sdk_operator_operation(operation: &str) -> bool {
    matches!(operation, "operator.execute" | "operator.read" | "operator.cancel")
}

pub fn is_activity_control_query_operation(operation: &str) -> bool {
    matches!(operation, "activity.snapshot" | "activity.detail" | "mcp.snapshot")
}

pub fn is_activity_control_operation(operation: &str) -> bool {
    is_activity_control_query_operation(operation)
        || matches!(
            operation,
            "activity.cancel"
                | "activity.pause"
                | "activity.resume"
                | "activity.delete"
                | "activity.acknowledge"
                | "mcp.suspend"
                | "mcp.resume"
                | "mcp.reconnect"
        )
}

pub fn is_side_conversation_operation(operation: &str) -> bool {
    SIDE_CONVERSATION_MUTATIONS.contains(&operation) || SIDE_CONVERSATION_QUERIES.contains(&operation)
}

pub fn is_sdk_diff_observation_operation(operation: &str) -> bool {
    matches!(operation, "diff.scopes" | "diff.summary" | "diff.file")
}

pub fn is_sdk_preference_operation(operation: &str) -> bool {
    SDK_PREFERENCE_QUERY_OPERATIONS.contains(&operation) || SDK_PREFERENCE_CONTROL_OPERATIONS.contains(&operation)
}

pub fn is_sdk_composer_observation_operation(operation: &str) -> bool {
    matches!(operation, "composer.catalog" | "composer.complete" | "session.info")
}

pub fn is_live_session_control(operation: &str) -> bool {
    find_operation(OperationKind::Control, operation).is_some_and(|op| op.declares_live_session)
}

pub fn is_fast_lane_control(operation: &str) -> bool {
    find_operation(OperationKind::Control, operation).is_some_and(|op| op.idempotency == Idempotency::FastLane)
}

/// 원본 `isSessionLifecycleMutationOperation`: `session.revise`는 생명주기 변이가 아니다.
pub fn is_session_lifecycle_mutation(operation: &str) -> bool {
    matches!(
        operation,
        "session.create"
            | "session.fork"
            | "session.resume"
            | "session.close"
            | "session.delete"
            | "session.reconcile_uncertain"
            | "session.spawn"
    )
}

/// 원본 `isSecretConfigKey`: `/(?:secret|token|password|credential|authorization|api[_-]?key)/i`.
pub fn is_secret_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("secret")
        || lower.contains("token")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("authorization")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("api-key")
}

/// 원본 `containsSecretConfigKey`: 객체·배열을 재귀 탐색해 비밀키 모양의 키가 있으면 `true`.
pub fn contains_secret_config_key(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(contains_secret_config_key),
        Value::Object(map) => map.iter().any(|(k, v)| is_secret_config_key(k) || contains_secret_config_key(v)),
        _ => false,
    }
}

/// 원본 `containsUltrafastServiceTier`.
pub fn contains_ultrafast_service_tier(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(contains_ultrafast_service_tier),
        Value::Object(map) => map.iter().any(|(k, v)| {
            ((k == "serviceTier" || k.ends_with(".serviceTier")) && v.as_str() == Some("ultrafast"))
                || contains_ultrafast_service_tier(v)
        }),
        _ => false,
    }
}

/// 원본 `validateAdapterSecretFields`: 모델 대면 어댑터에서 `config.patch`의 비밀 필드·ultrafast tier를 거부한다.
pub fn validate_adapter_secret_fields(operation: &str, input: &Value) -> Option<(&'static str, &'static str)> {
    if operation == "config.patch" {
        if contains_secret_config_key(input) {
            return Some((
                "secret_field_forbidden",
                "config.patch secret fields are not available through this adapter.",
            ));
        }
        if contains_ultrafast_service_tier(input) {
            return Some((
                "ultrafast_tier_forbidden",
                "config.patch serviceTier ultrafast is restricted to trusted local sources.",
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_session_and_fast_lane_tables_match_upstream_registry() {
        for id in LIVE_SESSION_CONTROL_IDS {
            let op = find_operation(OperationKind::Control, id).unwrap_or_else(|| panic!("missing {id}"));
            assert!(op.declares_live_session, "{id} ({}) must declare live_session", op.sdk_id);
        }
        let declared_count = OPERATIONS.iter().filter(|op| op.declares_live_session).count();
        assert_eq!(declared_count, LIVE_SESSION_CONTROL_IDS.len());
        assert!(!is_live_session_control("turn.steer"));
        assert!(!is_live_session_control("activity.cancel"));
        assert!(is_live_session_control("mcp.suspend"));
        assert!(is_live_session_control("compaction.run"));
        assert!(is_live_session_control("context.clear"));
        assert!(is_live_session_control("tools.active.set"));

        for id in FAST_LANE_CONTROL_IDS {
            let op = find_operation(OperationKind::Control, id).unwrap_or_else(|| panic!("missing {id}"));
            assert_eq!(op.idempotency, Idempotency::FastLane, "{id} must be fast_lane");
        }
        assert!(is_fast_lane_control("auth.apiKey.store"));
        assert!(is_fast_lane_control("operator.execute"));
        assert!(is_fast_lane_control("btw.open"));
        assert!(is_fast_lane_control("provider.endpoint.set"));
        assert!(!is_session_lifecycle_mutation("session.revise"));
        assert!(is_session_lifecycle_mutation("session.create"));
    }

    #[test]
    fn secret_config_key_and_aliases_match_upstream() {
        assert!(contains_secret_config_key(&json!({"nested": [{"api_key": "x"}]})));
        assert!(contains_secret_config_key(&json!({"authToken": "x"})));
        assert!(contains_secret_config_key(&json!({"API-Key": "x"})));
        assert!(!contains_secret_config_key(&json!({"model": "sonnet", "thinking": "high"})));
        assert_eq!(
            validate_adapter_secret_fields("config.patch", &json!({"serviceTier": "ultrafast"})).map(|e| e.0),
            Some("ultrafast_tier_forbidden")
        );
        assert_eq!(find_operation(OperationKind::Query, TURN_RESULT_PROMPT_ALIAS).map(|o| o.id), Some("Q26"));
        assert_eq!(find_operation(OperationKind::Query, TURN_RESULT_SKILL_ALIAS).map(|o| o.id), Some("Q26"));
        assert!(is_secure_local_operation("provider.endpoint.set"));
        assert!(is_secure_local_operation("auth.login"));
        assert!(!is_secure_local_operation("session.revise"));
    }
}
