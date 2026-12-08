//! 원본 `sdk/protocol/operation-registry.ts`의 연산 표 중 `sdk session raw`(`daemonCli`)와 `mcp-serve sdk`(`mcp`)가 쓰는 부분
//! (종류, SDK id, 별칭, `daemonCli` 처분, `mcp` 처분).

/// 어댑터 처분(원본 `AdapterDisposition`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disposition {
    GenericSafe,
    MachineOnly,
    Prohibited,
}

/// 연산 종류. 역방향(`reverse`)은 `raw`·`mcp`가 받지 않으므로 싣지 않는다.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Control,
    Query,
    Global,
}

/// `(종류, id, 별칭, daemonCli 처분, mcp 처분)`.
pub const OPERATIONS: &[(Kind, &str, &[&str], Disposition, Disposition)] = &[
    // Controls (C01..C92, permanent IDs)
    (Kind::Control, "turn.prompt", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "turn.steer", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "turn.follow_up", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "turn.abort", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "turn.abort_and_prompt", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "ask.answer", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "workflow.gate_answer", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "workflow.plan_approve", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "skill.invoke", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "mode.plan.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "mode.goal.operate", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "todo.replace", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "model.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "model.cycle", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "thinking.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "thinking.cycle", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "permission_mode.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "queue.steering_mode.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "queue.follow_up_mode.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "queue.tool_interrupt_policy.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "compaction.run", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "compaction.auto.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "retry.auto.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "retry.abort", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "bash.execute", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "bash.abort", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.new", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.fork", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.resume", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.close", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.switch", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.branch", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.rename", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "session.handoff", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.export_html", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "config.patch", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "runtime.reload", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "auth.login", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "host_tools.register", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "host_uri.register", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "service_tier.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "tools.active.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "queue.message.remove", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "queue.message.move", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "queue.message.update", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "extension.set_enabled", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "context.clear", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "session.delete", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "session.cwd.move", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "retry.last", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "retry.now", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "bash.background", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "model.profile.set", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "turn.image.begin", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "turn.image.append", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "turn.image.finish", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "turn.image.discard", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "permission.channel.set", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "permission.respond", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "btw.ask", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Control, "model.role.set", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "model.select", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "model.profile.select", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "config.write", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "auth.start", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "auth.answer", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "auth.cancel", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "auth.apiKey.store", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "operator.execute", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "operator.cancel", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "activity.cancel", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "activity.pause", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "activity.resume", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "activity.delete", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "activity.acknowledge", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "mcp.suspend", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "mcp.resume", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "mcp.reconnect", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "btw.open", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "btw.submit", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "btw.cancel", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "btw.close", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Control, "session.revise", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "auth.accounts.remove", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "auth.import.discover", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "auth.import.apply", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "provider.preset.add", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "provider.custom.add", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Control, "provider.endpoint.set", &[], Disposition::Prohibited, Disposition::Prohibited),
    // Globals (G01..G11)
    (Kind::Global, "session.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.get_endpoint", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Global, "session.create", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.fork", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.resume", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.close", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.delete", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.reconcile_uncertain", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Global, "session.spawn", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Global, "session.lookup", &[], Disposition::GenericSafe, Disposition::Prohibited),
    (Kind::Global, "session.revise", &[], Disposition::MachineOnly, Disposition::Prohibited),
    // Queries (Q01..Q56, Q28 vacant)
    (Kind::Query, "transcript.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "transcript.body", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "context.get", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "goal.list/get", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "todo.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "diff.list_files", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "diff.list_hunks", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "diff.read_hunk", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "usage.get", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "models.list/current", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "skill.list/state", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "workflow.gates.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "config.list/get", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "session.metadata", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "session.stats", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "session.branch_candidates", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "session.last_assistant", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "runtime.capabilities", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "auth.providers", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "tools.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "queue.messages.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "extensions.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "resource.body", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "artifact.read", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "runtime.jobs.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "turn.result", &["turn.prompt_status", "skill.invoke_status"], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "models.profiles.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "providers.list/active", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "session.checkpoint", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "turn.steer_status", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "session.progress", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "permission.requests.list", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "ask.requests.list", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "model.roles.get", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "auth.providers.status", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Query, "auth.status", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Query, "auth.read", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Query, "operator.read", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "activity.snapshot", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "activity.detail", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "mcp.snapshot", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "composer.catalog", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "composer.complete", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "session.info", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "btw.read", &[], Disposition::GenericSafe, Disposition::GenericSafe),
    (Kind::Query, "diff.scopes", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "diff.summary", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "diff.file", &[], Disposition::MachineOnly, Disposition::Prohibited),
    (Kind::Query, "auth.accounts.list", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Query, "provider.presets.list", &[], Disposition::Prohibited, Disposition::Prohibited),
    (Kind::Query, "provider.endpoint.get", &[], Disposition::Prohibited, Disposition::Prohibited),
];

/// 원본 `findOperation`의 `daemonCli` 처분: id 또는 별칭이 맞는 연산의 처분.
pub fn find(kind: Kind, id: &str) -> Option<Disposition> {
    OPERATIONS.iter().find(|(k, sdk_id, aliases, _, _)| *k == kind && (*sdk_id == id || aliases.contains(&id))).map(|(_, _, _, d, _)| *d)
}

/// 원본 `findOperation`의 `mcp` 처분: id 또는 별칭이 맞는 연산의 처분.
pub fn find_mcp(kind: Kind, id: &str) -> Option<Disposition> {
    OPERATIONS.iter().find(|(k, sdk_id, aliases, _, _)| *k == kind && (*sdk_id == id || aliases.contains(&id))).map(|(_, _, _, _, m)| *m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_sdk::protocol::{OPERATIONS as PROTOCOL_OPERATIONS, OperationKind};

    #[test]
    fn covers_every_non_reverse_protocol_v3_operation() {
        for spec in PROTOCOL_OPERATIONS {
            let kind = match spec.kind {
                OperationKind::Control => Kind::Control,
                OperationKind::Global => Kind::Global,
                OperationKind::Query => Kind::Query,
                OperationKind::Reverse => continue,
            };
            assert!(
                find(kind, spec.sdk_id).is_some(),
                "missing {:?} {} ({}) in sdk_ops::OPERATIONS",
                kind,
                spec.sdk_id,
                spec.id
            );
            assert!(
                find_mcp(kind, spec.sdk_id).is_some(),
                "missing MCP disposition for {:?} {}",
                kind,
                spec.sdk_id
            );
        }
        let non_reverse = PROTOCOL_OPERATIONS.iter().filter(|op| op.kind != OperationKind::Reverse).count();
        assert_eq!(OPERATIONS.len(), non_reverse);
    }

    #[test]
    fn key_dispositions_match_upstream_registry() {
        // C38 auth.login moved to prohibited on both daemonCli and mcp
        assert_eq!(find(Kind::Control, "auth.login"), Some(Disposition::Prohibited));
        assert_eq!(find_mcp(Kind::Control, "auth.login"), Some(Disposition::Prohibited));
        // G11 session.revise is machine_only on daemonCli and prohibited on mcp; C84 is prohibited on both
        assert_eq!(find(Kind::Global, "session.revise"), Some(Disposition::MachineOnly));
        assert_eq!(find_mcp(Kind::Global, "session.revise"), Some(Disposition::Prohibited));
        assert_eq!(find(Kind::Control, "session.revise"), Some(Disposition::Prohibited));
        assert_eq!(find_mcp(Kind::Control, "session.revise"), Some(Disposition::Prohibited));
        // Secure-local operations are prohibited on both adapters
        for (kind, op) in [
            (Kind::Control, "auth.apiKey.store"),
            (Kind::Control, "auth.accounts.remove"),
            (Kind::Control, "provider.endpoint.set"),
            (Kind::Query, "auth.providers.status"),
            (Kind::Query, "provider.presets.list"),
        ] {
            assert_eq!(find(kind, op), Some(Disposition::Prohibited), "{op}");
            assert_eq!(find_mcp(kind, op), Some(Disposition::Prohibited), "{op}");
        }
        // Diff & activity controls/queries are machine_only on daemonCli and prohibited on mcp
        for (kind, op) in [
            (Kind::Query, "diff.scopes"),
            (Kind::Query, "diff.summary"),
            (Kind::Query, "diff.file"),
            (Kind::Query, "operator.read"),
            (Kind::Control, "operator.execute"),
            (Kind::Control, "mcp.suspend"),
            (Kind::Control, "btw.open"),
        ] {
            assert_eq!(find(kind, op), Some(Disposition::MachineOnly), "{op}");
            assert_eq!(find_mcp(kind, op), Some(Disposition::Prohibited), "{op}");
        }
        // Q35, Q43, Q46 are generic_safe on both adapters per upstream operation-registry.ts
        for op in ["model.roles.get", "composer.catalog", "btw.read"] {
            assert_eq!(find(Kind::Query, op), Some(Disposition::GenericSafe), "{op}");
            assert_eq!(find_mcp(Kind::Query, op), Some(Disposition::GenericSafe), "{op}");
        }
    }
}
