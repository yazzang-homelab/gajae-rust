//! 입력창 앱 동작 중 이 파일이 맡는 것(원본 `input-controller.ts`): 생각 단계 순환(`cycleThinkingLevel`, Shift+Tab), 역할 모델 순환
//! (`cycleRoleModel`, Alt+N·Alt+Shift+N), 생각 블록 보이기(`toggleThinkingBlockVisibility`, Ctrl+T), 기록 검색(Ctrl+R),
//! 명령 팔레트(Ctrl+P), 외부 편집기(`openExternalEditor`, Ctrl+G), 일시 정지(`handleCtrlZ`, Ctrl+Z).
//!
//! 가용성(원본 `#isActionAvailable`): 키로 부르면 쓸 수 없는 동작은 키만 먹고 아무 일도 없다(`actionRegistry.execute`). 팔레트로 부르면
//! 확인 없이 처리기를 부른다(`direct`). 실행기가 필요한 동작은 `Cmd::KeyAction`으로 넘겨 실행기가 쉴 때 돈다(실행 중 바꾸기는 다음
//! 실행부터 반영된다: 원본은 도는 중에도 바로 바꾼다).

use gjc_session::Settings;
use serde_json::{Value, json};

use super::commands::Cmd;
use super::driver::App;
use crate::runtime::Runtime;

/// 원본 `settings-schema.ts` `DEFAULT_CYCLE_ORDER`.
const DEFAULT_CYCLE_ORDER: [&str; 1] = ["default"];
const CONFIG_BROKEN: &str = "Cannot change settings while config.yml has invalid YAML syntax. Repair config.yml and reload settings.";

impl App {
    /// 이 파일이 맡는 동작이면 처리하고 참을 돌려준다.
    pub(super) fn handle_app_key(&mut self, id: &'static str) -> bool {
        match id {
            "app.thinking.cycle" | "app.thinking.toggle" | "app.model.cycleForward" | "app.model.cycleBackward" => {
                self.cmds.push_back(Cmd::KeyAction { id, direct: false });
            }
            // 원본 가용성 `history.enabled !== false`: 꺼져 있으면 저장소를 열지 않아 아무 일도 없다.
            "app.history.search" => super::history_ui::show(self),
            "app.commandPalette.open" => self.open_command_palette(),
            "app.editor.external" => self.open_external_editor(false),
            "app.suspend" => self.suspend_to_shell(),
            _ => return false,
        }
        true
    }

    /// 원본 `openExternalEditor`: 입력창 글(붙여넣기 표식을 편 것)을 `.gjc.md` 임시 파일로 편집기에 넘긴다. 편집기가 도는 동안
    /// 화면을 멈추고 입력을 읽지 않으며, 끝나면 `pump_external_editor`가 화면을 되살리고 글을 되돌려 넣는다.
    /// 편집기가 없으면 키 경로는 조용히 넘어가고(가용성) 팔레트 경로는 경고한다.
    pub(super) fn open_external_editor(&mut self, direct: bool) {
        if self.external_editor.is_some() {
            return;
        }
        let Some(command) = super::ask_ui::editor_command() else {
            if direct {
                self.shared.chat.borrow_mut().show_warning("No editor configured. Set $VISUAL or $EDITOR environment variable.");
            }
            return;
        };
        let text = self.editor.borrow().inner.get_expanded_text();
        // 원본 `#openEditorTerminalHandle`: `/dev/tty`를 열 수 있으면 편집기의 표준 입출력을 그 터미널로 잇는다.
        let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").ok();
        self.tui.suspend();
        match super::ask_ui::EditorDraft::spawn(&command, &text, ".gjc.md", tty.as_ref()) {
            Ok(draft) => self.external_editor = Some(draft),
            Err(e) => {
                self.shared.chat.borrow_mut().show_warning(&format!("Failed to open external editor: {e}"));
                self.resume_screen();
            }
        }
    }

    /// 구동 루프가 매번 부른다: 외부 편집기가 끝났으면 글을 넣고 화면을 되살린다.
    pub(super) fn pump_external_editor(&mut self) {
        let Some(draft) = self.external_editor.as_mut() else { return };
        let status = match draft.child.try_wait() {
            Ok(None) => return,
            Ok(Some(status)) => Ok(status),
            Err(e) => Err(e.to_string()),
        };
        let Some(draft) = self.external_editor.take() else { return };
        match draft.finish(status) {
            Ok(Some(text)) => self.editor.borrow_mut().inner.set_text(&text),
            Ok(None) => {}
            Err(e) => self.shared.chat.borrow_mut().show_warning(&format!("Failed to open external editor: {e}")),
        }
        self.resume_screen();
    }

    fn resume_screen(&mut self) {
        self.tui.start();
        self.tui.request_render(true, "external-editor");
        self.dirty.set(true);
    }

    /// 원본 `handleCtrlZ`: 화면을 내리고 프로세스 그룹에 `SIGTSTP`를 보낸다. 셸이 `fg`로 이으면(`SIGCONT`) 화면을 다시 띄운다.
    /// 자기 자신에게 간 정지 신호는 `kill`이 돌아오기 전에 걸리므로, 돌아온 때가 곧 이어진 때다.
    fn suspend_to_shell(&mut self) {
        self.tui.suspend();
        // SAFETY: 자기 프로세스 그룹에 신호를 보낼 뿐이다.
        unsafe {
            libc::kill(0, libc::SIGTSTP);
        }
        self.resume_screen();
    }
}

/// `Cmd::KeyAction`: 실행기가 필요한 동작.
pub fn exec(app: &mut App, rt: &mut Runtime, id: &str, direct: bool) {
    match id {
        "app.thinking.cycle" => cycle_thinking(app, rt, direct),
        "app.thinking.toggle" => toggle_thinking_blocks(app, rt, direct),
        "app.model.cycleForward" => cycle_role_model(app, rt, false, direct),
        "app.model.cycleBackward" => cycle_role_model(app, rt, true, direct),
        _ => {}
    }
}

/// 원본 `AgentSession.cycleThinkingLevel`: `[off(지원 시), …지원 단계]`에서 다음 단계로(`inherit`는 `off`로 본다). 세션 범위(`operatorIntent`)로 적는다.
fn cycle_thinking(app: &mut App, rt: &mut Runtime, direct: bool) {
    if !rt.cfg.model.reasoning {
        if direct {
            app.shared.chat.borrow_mut().show_status("Current model does not support thinking");
        }
        return;
    }
    let efforts = crate::host::meta::supported_efforts(&rt.cfg.model).unwrap_or_default();
    let levels = gjc_ui::components::model_selector::selectable_thinking_levels(&rt.cfg.model.id, &efforts, None);
    let Some(first) = levels.first() else { return };
    let current = if app.thinking_level == "inherit" { "off" } else { app.thinking_level.as_str() };
    let next = match levels.iter().position(|l| l == current) {
        Some(i) => levels.get((i + 1) % levels.len()).unwrap_or(first),
        None => first,
    };
    if next == app.thinking_level.as_str() {
        return;
    }
    super::cmd_effort::apply_thinking(app, rt, next, false);
}

/// 원본 `toggleThinkingBlockVisibility`: 설정 `hideThinkingBlock`을 뒤집어 저장하고, 공급자 요청의 사고 요약 생략
/// (`setThinkingVisibility` → `hideThinkingSummary`)을 맞춘 뒤 대화를 다시 짓는다(도는 스트리밍 메시지는 유지).
fn toggle_thinking_blocks(app: &mut App, rt: &mut Runtime, direct: bool) {
    if !direct && !rt.cfg.model.reasoning {
        return;
    }
    let hide = !app.shared.chat.borrow().hide_thinking;
    if let Err(e) = gjc_session::settings_write::set_global(&app.paths, "hideThinkingBlock", json!(hide)) {
        app.shared.chat.borrow_mut().show_error(if e.starts_with("Cannot change settings") { CONFIG_BROKEN } else { &e });
        return;
    }
    rt.cfg.options.hide_thinking_summary = hide;
    let items = rt.display_items();
    let mut chat = app.shared.chat.borrow_mut();
    chat.set_hide_thinking_and_rebuild(hide, &items);
    chat.show_status(&format!("Thinking blocks: {}", if hide { "hidden" } else { "visible" }));
    drop(chat);
    app.dirty.set(true);
}

/// 역할 순환 후보 하나(원본 `RoleModelCycleCandidate`).
struct Candidate {
    role: String,
    model: gjc_core::Model,
    /// 역할 값에 적힌 단계(`provider/id:high`). 없으면 `None`.
    explicit: Option<String>,
    /// 역할 값 그대로(원본 `normalizeModelSelectorValue`의 입력).
    value: String,
}

/// 원본 `#getRoleModelCycleCandidates`: 순환 차례의 역할마다 모델을 풀고, 못 푼 것·키 없는 것·이미지 전용·중복을 뺀다.
/// `default`는 메모리 `modelRoles.default` → 설정 → 지금 모델 순으로 본다.
fn candidates(rt: &Runtime, registry: &gjc_session::ModelRegistry, settings: &Settings, order: &[String]) -> Vec<Candidate> {
    let current = &rt.cfg.model;
    let mut out: Vec<Candidate> = Vec::new();
    for role in order {
        let value = if role == "default" {
            rt.default_role_override().or_else(|| settings.model_role("default")).map(str::to_string).unwrap_or_else(|| format!("{}/{}", current.provider, current.id))
        } else {
            match settings.model_role(role) {
                Some(v) => v.to_string(),
                None => continue,
            }
        };
        let Ok((model, _)) = registry.resolve(&value) else { continue };
        if registry.api_key(&model).is_none() && !registry.provider_authenticated(&model.provider) {
            continue;
        }
        if gjc_session::catalog::is_image_only(&model.provider, &model.id) {
            continue;
        }
        if out.iter().any(|c| c.model.provider == model.provider && c.model.id == model.id) {
            continue;
        }
        let level = super::model_picker::explicit_level(&value);
        out.push(Candidate { role: role.clone(), model, explicit: (level != "inherit").then_some(level), value });
    }
    out
}

/// 원본 `sessionManager.getLastModelChangeRole`: 지금 가지의 마지막 `model_change`의 역할(없으면 `default`).
fn last_model_change_role(rt: &Runtime) -> Option<String> {
    let s = rt.session.as_ref()?;
    let entry = s.get_branch(None).into_iter().rev().find(|e| e.kind == "model_change")?;
    Some(entry.field("role").and_then(Value::as_str).unwrap_or("default").to_string())
}

/// 원본 `cycleRoleModel` → `AgentSession.cycleRoleModels`.
fn cycle_role_model(app: &mut App, rt: &mut Runtime, temporary: bool, direct: bool) {
    let settings = Settings::load(&app.paths, &app.cwd);
    let order: Vec<String> = match settings.get("cycleOrder").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        None => DEFAULT_CYCLE_ORDER.iter().map(|r| r.to_string()).collect(),
    };
    let registry = match super::model_picker::load_registry(app) {
        Ok(r) => r,
        Err(e) => {
            if direct {
                app.shared.chat.borrow_mut().show_error(&e);
            }
            return;
        }
    };
    let roles = candidates(rt, &registry, &settings, &order);
    if roles.len() <= 1 {
        // 키 경로는 가용성(`getRoleModelCycleCandidateCount() > 1`)이 거짓이라 아무 일도 없다.
        if direct {
            app.shared.chat.borrow_mut().show_status("Only one role model available");
        }
        return;
    }
    let current = &rt.cfg.model;
    let index = last_model_change_role(rt)
        .and_then(|role| roles.iter().position(|c| c.role == role))
        .or_else(|| roles.iter().position(|c| c.model.provider == current.provider && c.model.id == current.id))
        .unwrap_or(0);
    let next = &roles[(index + 1) % roles.len()];
    let result = if temporary { switch_temporary(app, rt, &registry, next) } else { switch_default(app, rt, &registry, next) };
    if let Err(e) = result {
        app.shared.chat.borrow_mut().show_error(&e);
        return;
    }
    super::pickers::sync_status(app, rt);
    let t = gjc_ui::theme_state::theme();
    use gjc_ui::theme_keys::ThemeColor;
    let role_label = t.bold(&t.fg(ThemeColor::Accent, &next.role));
    let thinking = if super::model_picker::has_thinking(&next.model) && app.thinking_level != "off" { format!(" (thinking: {})", app.thinking_level) } else { String::new() };
    let temp = if temporary { " (temporary)" } else { "" };
    let cycle = order
        .iter()
        .map(|r| if *r == next.role { t.bold(&t.fg(ThemeColor::Accent, r)) } else { t.fg(ThemeColor::Muted, r) })
        .collect::<Vec<_>>()
        .join(&t.fg(ThemeColor::Dim, " > "));
    let name = if next.model.name.is_empty() { &next.model.id } else { &next.model.name };
    app.shared.chat.borrow_mut().show_status_styled(&format!("Switched to {role_label}: {name}{thinking}{temp} (cycle: {cycle})"));
}

/// 실행기의 모델과 키를 바꾸고 새 사고 단계를 정한다. 돌려주는 값은 (이전 단계, 새 단계: 받지 않는 모델이면 `None`).
fn apply_model(app: &App, rt: &mut Runtime, registry: &gjc_session::ModelRegistry, model: &gjc_core::Model, level: &str) -> Result<(String, Option<String>), String> {
    let api_key = registry.api_key(model);
    if api_key.is_none() && !registry.provider_authenticated(&model.provider) {
        return Err(format!("No API key for {}/{}", model.provider, model.id));
    }
    let previous = app.thinking_level.clone();
    let resolved = crate::host::meta::resolve_thinking(Some(model), level);
    rt.cfg.options.api_key = api_key;
    rt.cfg.options.reasoning = resolved.as_deref().and_then(gjc_core::Effort::parse);
    rt.cfg.model = model.clone();
    rt.sync_edit_mode_after_model_change();
    Ok((previous, resolved))
}

fn persist_error(e: gjc_session::SessionError) -> String {
    super::ownership_ui::session_error_message(&e)
}

/// 원본 `setModelTemporary(model, 명시 단계, {cause: "temporary-operation"})`. 앞선 임시 순환이 연 범위가 있으면 먼저 그 범위를
/// 닫아 사고 단계를 범위 전으로 되돌린다(`#restoreTopTemporaryProviderSessionScope`, 엔트리 없음). 그다음 `model_change temporary`,
/// 단계가 바뀌었으면 `thinking_level_change`(받지 않는 모델이면 `null`).
fn switch_temporary(app: &mut App, rt: &mut Runtime, registry: &gjc_session::ModelRegistry, next: &Candidate) -> Result<(), String> {
    let scope_level = app.temp_cycle_scope.get_or_insert_with(|| app.thinking_level.clone()).clone();
    let level = next.explicit.clone().or_else(|| next.model.thinking.as_ref().and_then(|t| t.default_level.clone())).unwrap_or_else(|| scope_level.clone());
    app.thinking_level = scope_level.clone();
    let (_, resolved) = apply_model(app, rt, registry, &next.model, &level)?;
    let changed = resolved.as_deref() != (scope_level != "off").then_some(scope_level.as_str());
    if let Some(s) = rt.session.as_mut() {
        s.append_model_change(&format!("{}/{}", next.model.provider, next.model.id), Some("temporary")).map_err(persist_error)?;
        if changed {
            s.append_raw_entry("thinking_level_change", vec![("thinkingLevel", json!(resolved))]).map_err(persist_error)?;
        }
    }
    Ok(())
}

/// 원본 `setDefaultModelSelection(model, 단계, {roleCycle})`: 단계를 먼저 적고(`appendThinkingLevel`), 역할 값 그대로의 기본 체인,
/// `model_change default`, `model_change <역할>`을 적는다. 메모리 `modelRoles.default`가 그 역할 값이 된다(설정 파일은 그대로).
fn switch_default(app: &mut App, rt: &mut Runtime, registry: &gjc_session::ModelRegistry, next: &Candidate) -> Result<(), String> {
    let level = next.explicit.clone().or_else(|| next.model.thinking.as_ref().and_then(|t| t.default_level.clone())).unwrap_or_else(|| app.thinking_level.clone());
    let (previous, resolved) = apply_model(app, rt, registry, &next.model, &level)?;
    let level_entry = resolved.clone().unwrap_or_else(|| "off".to_string());
    app.temp_cycle_scope = None;
    let model_ref = format!("{}/{}", next.model.provider, next.model.id);
    let chain: Vec<String> = next.value.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect();
    if let Some(s) = rt.session.as_mut() {
        if level_entry != previous {
            s.append_thinking_level_change(Some(&level_entry)).map_err(persist_error)?;
        }
        s.append_raw_entry(
            "configured_model_chain",
            vec![("role", json!("default")), ("entries", json!(chain)), ("origin", json!("model_selection")), ("explicitHead", json!(true)), ("cleared", json!(chain.is_empty()))],
        )
        .map_err(persist_error)?;
        s.append_model_change(&model_ref, Some("default")).map_err(persist_error)?;
        if next.role != "default" {
            s.append_model_change(&model_ref, Some(&next.role)).map_err(persist_error)?;
        }
    }
    rt.set_default_role_override(next.value.clone());
    Ok(())
}
