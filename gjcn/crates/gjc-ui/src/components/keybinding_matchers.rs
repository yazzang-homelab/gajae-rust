//! 선택기·대화상자가 쓰는 키 대조(원본 `modes/utils/keybinding-matchers.ts`): 전역 바인딩 표를 거친다.

use gjc_tui::key_input::matches_key;
use gjc_tui::keybindings::with_keybindings;

fn matches_action(data: &str, action: &str) -> bool {
    with_keybindings(|kb| kb.matches(data, action))
}

/// 원본 `matchesAppInterrupt`: 앱 전역 관리자가 없는(키가 비는) 경우에만 Esc로 되돌린다.
pub fn matches_app_interrupt(data: &str) -> bool {
    if !with_keybindings(|kb| kb.get_keys("app.interrupt")).is_empty() {
        return matches_action(data, "app.interrupt");
    }
    matches_key(data, "escape") || matches_key(data, "esc")
}

/// 원본 `matchesAppClear`.
pub fn matches_app_clear(data: &str) -> bool {
    matches_action(data, "app.clear")
}

/// 원본 `matchesSelectCancel`.
pub fn matches_select_cancel(data: &str) -> bool {
    matches_action(data, "tui.select.cancel")
}

/// 원본 `matchesAppExternalEditor`.
pub fn matches_app_external_editor(data: &str) -> bool {
    if !with_keybindings(|kb| kb.get_keys("app.editor.external")).is_empty() {
        return matches_action(data, "app.editor.external");
    }
    matches_key(data, "ctrl+g")
}
