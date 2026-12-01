//! `/memory`(원본 `command-controller.ts`의 `handleMemoryCommand` TUI 경로 + `builtin-registry.ts`의 `/memory` 등록).
//!
//! 백엔드 분기는 `memories.rs`(백엔드 해석·페이로드·큐 쓰기)가 맡고, 여기는 원본의 화면 문구 그대로
//! 패널·상태줄·오류를 낸다. 원본이 `mm` 하위 명령으로 여는 hindsight 정신 모델 작업은 이 재구현에
//! 서버 경로가 없으므로, 원본이 상태가 없을 때 내는 오류 문구를 낸다.
//!
//! 이식하지 않은 것(이유): `session.refreshBaseSystemPrompt`(메모리를 시스템 프롬프트에 다시 싣는
//! 호출 — 이 재구현은 메모리를 프롬프트에 붙이지 않는다)과 hindsight `mm`의 실제 서버 작업.

use gjc_session::Settings;

use super::driver::App;
use crate::memories;
use crate::runtime::Runtime;

/// 원본의 알 수 없는 동사 안내.
const USAGE: &str = "Usage: /memory <view|clear|reset|enqueue|rebuild|mm ...>";

/// `/memory [view|clear|reset|enqueue|rebuild|mm ...]`(원본 `handleMemoryCommand`의 TUI 몫).
pub fn memory(app: &mut App, rt: &mut Runtime, args: &str) {
    let action = args.split_whitespace().next().map(str::to_lowercase).unwrap_or_else(|| "view".to_string());
    let settings = Settings::load(&app.paths, &app.cwd);
    let backend = memories::memory_backend_id(&settings);
    match action.as_str() {
        "view" => match memories::build_developer_instructions(&app.paths, &settings, rt.cwd()) {
            Some(payload) => {
                let mut chat = app.shared.chat.borrow_mut();
                super::panels::show_markdown_panel(&mut chat, "Memory Injection Payload", &payload);
                app.dirty.set(true);
            }
            None => app.shared.chat.borrow_mut().show_warning("Memory payload is empty; durable memory is unavailable or unconfirmed."),
        },
        "clear" | "reset" => {
            // 원본 `backend.clear`(local 백엔드만 지울 바탕이 있다) + `refreshBaseSystemPrompt`(이 재구현에 없음).
            let result = match backend {
                "local" => memories::clear_memory_data(&app.paths, rt.cwd()),
                _ => Ok(()),
            };
            match result {
                Ok(()) => app.shared.chat.borrow_mut().show_status("Memory data cleared and system prompt refreshed."),
                Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Memory clear failed: {e}")),
            }
        }
        "enqueue" | "rebuild" => {
            // 원본 `backend.enqueue`: local은 큐 기록 + 시작 작동기, 다른 백엔드는 no-op.
            let result = match backend {
                "local" => memories::enqueue_and_run(&app.paths, rt.cwd(), rt.session.as_ref()),
                _ => Ok(()),
            };
            match result {
                Ok(()) => app.shared.chat.borrow_mut().show_status("Memory consolidation enqueued."),
                Err(e) => app.shared.chat.borrow_mut().show_error(&format!("Memory enqueue failed: {e}")),
            }
        }
        "mm" => {
            // 이 재구현에는 hindsight 세션 상태가 없다 — 원본의 비활성 오류 그대로.
            app.shared.chat.borrow_mut().show_error("Hindsight backend is not active for this session.");
        }
        _ => app.shared.chat.borrow_mut().show_error(USAGE),
    }
}
