//! 할 일 완료 알림(원본 `AgentSession.#checkTodoCompletion`, `agent-session.ts`).
//!
//! 어시스턴트가 도구 호출 없이 끝났는데 `todo_write` 목록에 끝나지 않은 일이 남았으면 `todo_reminder` 이벤트를 내고
//! `<system-reminder>` developer 메시지를 붙여 이어 간다. 이어 가기는 앞 실행의 `agent_end`를 내지 않고(원본
//! `suppressPredecessorAgentEnd`), 관리형 폴백·세션 재시도를 끈다(원본 `disableManagedFallback`·`isReminderContinuationError`).
//! 원본의 `user-force` 건너뛰기는 그 라벨을 쓰는 `setForcedToolChoice`를 부르는 곳이 원본에 없어 옮기지 않았다.

use gjc_core::AgentEvent;
use gjc_session::Settings;
use serde_json::{Value, json};

use crate::goal::GoalHandle;

/// 알림에 실을 끝나지 않은 일(단계 이름, `(content, status)` 목록)과 상한.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub by_phase: Vec<(String, Vec<(String, String)>)>,
    pub max: u64,
}

/// 검사 결과. `Reset`은 원본이 `#todoReminderCount = 0`으로 되돌리는 갈래다.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    Skip,
    Reset,
    Remind(Plan),
}

/// 원본 `#checkTodoCompletion`의 판정(도구 호출 없이 정상으로 끝난 응답, `goal::settled_assistant`에만 부른다). `phases`는 `TodoWriteTool::phases_value()`, `count`는 이 프롬프트에서 낸 알림 수다.
pub fn check(phases: &Value, settings: &Settings, goal: &GoalHandle, count: u64) -> Check {
    if goal.is_paused() {
        return Check::Skip;
    }
    let reminders = settings.get_bool("todo.reminders").unwrap_or(true);
    let enabled = settings.get_bool("todo.enabled").unwrap_or(true);
    if !reminders || !enabled {
        return Check::Reset;
    }
    let max = settings.get("todo.reminders.max").and_then(Value::as_u64).unwrap_or(3);
    if count >= max {
        return Check::Skip;
    }
    let phases = phases.as_array().map(Vec::as_slice).unwrap_or_default();
    if phases.is_empty() {
        return Check::Reset;
    }
    let by_phase: Vec<(String, Vec<(String, String)>)> = phases
        .iter()
        .map(|phase| {
            let name = phase.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let tasks = phase
                .get("tasks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(|task| {
                    let status = task.get("status").and_then(Value::as_str)?;
                    matches!(status, "pending" | "in_progress").then(|| (task.get("content").and_then(Value::as_str).unwrap_or_default().to_string(), status.to_string()))
                })
                .collect::<Vec<_>>();
            (name, tasks)
        })
        .filter(|(_, tasks)| !tasks.is_empty())
        .collect();
    if by_phase.is_empty() {
        return Check::Reset;
    }
    Check::Remind(Plan { by_phase, max })
}

impl Plan {
    fn incomplete(&self) -> impl Iterator<Item = &(String, String)> {
        self.by_phase.iter().flat_map(|(_, tasks)| tasks)
    }

    /// 원본 알림 문구(`attempt`는 이번 알림 번호).
    pub fn reminder_text(&self, attempt: u64) -> String {
        let list = self
            .by_phase
            .iter()
            .map(|(name, tasks)| format!("- {name}\n{}", tasks.iter().map(|(content, _)| format!("  - {content}")).collect::<Vec<_>>().join("\n")))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "<system-reminder>\nYou stopped with {} incomplete todo item(s):\n{list}\n\nPlease continue working on these tasks or mark them complete if finished.\n(Reminder {attempt}/{})\n</system-reminder>",
            self.incomplete().count(),
            self.max
        )
    }

    /// 원본 `todo_reminder` 이벤트.
    pub fn event(&self, attempt: u64) -> AgentEvent {
        AgentEvent::TodoReminder {
            todos: self.incomplete().map(|(content, status)| json!({"content": content, "status": status})).collect(),
            attempt,
            max_attempts: self.max,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        Plan {
            by_phase: vec![
                ("준비".into(), vec![("읽기".into(), "in_progress".into()), ("쓰기".into(), "pending".into())]),
                ("검사".into(), vec![("시험".into(), "pending".into())]),
            ],
            max: 3,
        }
    }

    #[test]
    fn 알림_문구와_이벤트는_원본과_같다() {
        // 원본 실측(`parity/todo_probe.py` init, 두 번째 요청의 마지막 메시지).
        assert_eq!(
            plan().reminder_text(1),
            "<system-reminder>\nYou stopped with 3 incomplete todo item(s):\n- 준비\n  - 읽기\n  - 쓰기\n- 검사\n  - 시험\n\nPlease continue working on these tasks or mark them complete if finished.\n(Reminder 1/3)\n</system-reminder>"
        );
        let event = serde_json::to_value(plan().event(2)).unwrap();
        assert_eq!(
            event,
            json!({"type": "todo_reminder", "todos": [{"content": "읽기", "status": "in_progress"}, {"content": "쓰기", "status": "pending"}, {"content": "시험", "status": "pending"}], "attempt": 2, "maxAttempts": 3})
        );
    }
}
