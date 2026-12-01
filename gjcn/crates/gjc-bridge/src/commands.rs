//! 명령: 전송 계층이 등록할 명세, 받은 입력을 명령으로 푸는 규칙, 답으로 보낼 카드. 여기에는 입출력이 없다.

use crate::card::{Card, MenuOption, Style, Tone};
use crate::folder::Folder;
use crate::launch::Past;
use crate::text::preview;
use serde_json::Value;

/// 메뉴 하나에 넣는 선택지 수 상한(디스코드 선택 메뉴 한도).
pub const MENU_LIMIT: usize = 25;
/// 카드 하나에 다는 메뉴 수 상한(디스코드는 메시지에 컴포넌트 줄 5개까지).
const MENUS_PER_CARD: usize = 5;
/// 카드 본문 길이 상한(디스코드 임베드 설명 한도 4096자보다 조금 작게).
const BODY_LIMIT: usize = 4000;

pub struct OptionSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
    /// 입력 중에 후보를 제안할 수 있는 옵션인지([`crate::engine::Bridge::suggest`]).
    pub suggest: bool,
}

pub struct Spec {
    pub name: &'static str,
    pub description: &'static str,
    pub options: &'static [OptionSpec],
}

/// 쓸 수 있는 명령. 이름은 소문자 ASCII이고 설명은 100자 이하다(디스코드·텔레그램 공통 제약).
pub const SPECS: &[Spec] = &[
    Spec { name: "status", description: "세션 상태: 모델, 추론 강도, 진행 여부, 컨텍스트 사용량", options: &[] },
    Spec { name: "model", description: "모델을 보거나 바꿉니다", options: &[OptionSpec { name: "name", description: "바꿀 모델 (비우면 현재 모델을 보여 줍니다)", required: false, suggest: true }] },
    Spec { name: "effort", description: "추론 강도를 보거나 바꿉니다", options: &[OptionSpec { name: "level", description: "바꿀 강도 (비우면 현재 강도를 보여 줍니다)", required: false, suggest: true }] },
    Spec { name: "skills", description: "쓸 수 있는 스킬 목록", options: &[] },
    Spec {
        name: "skill",
        description: "스킬을 실행합니다",
        options: &[OptionSpec { name: "name", description: "스킬 이름", required: true, suggest: true }, OptionSpec { name: "args", description: "스킬에 넘길 글", required: false, suggest: false }],
    },
    Spec { name: "usage", description: "이 세션이 쓴 토큰과 비용", options: &[] },
    Spec { name: "todo", description: "세션의 할 일 목록과 진행 상황", options: &[] },
    Spec { name: "diff", description: "작업 폴더에서 바뀐 파일과 그 내용", options: &[OptionSpec { name: "file", description: "볼 파일 (경로의 일부만 적어도 됩니다. 비우면 전부)", required: false, suggest: false }] },
    Spec { name: "last", description: "세션의 마지막 답을 다시 봅니다", options: &[] },
    Spec { name: "jobs", description: "세션이 뒤에서 돌리는 작업 (명령·서브에이전트)", options: &[] },
    Spec { name: "export", description: "대화 전체를 HTML 파일로 받습니다", options: &[] },
    Spec { name: "rename", description: "세션 이름을 바꿉니다", options: &[OptionSpec { name: "name", description: "새 이름", required: true, suggest: false }] },
    Spec { name: "btw", description: "작업을 끊지 않고 곁질문을 합니다 (대화 기록에 남지 않습니다)", options: &[OptionSpec { name: "question", description: "물을 것", required: true, suggest: false }] },
    Spec { name: "goal", description: "목표를 정해 끝날 때까지 이어서 일하게 합니다 (비우면 현재 목표)", options: &[OptionSpec { name: "goal", description: "목표, 또는 show · pause · resume · drop", required: false, suggest: true }] },
    Spec { name: "approve", description: "명령을 실행하기 전에 이 창에서 허락을 받게 합니다 (비우면 지금 상태)", options: &[OptionSpec { name: "mode", description: "on 또는 off", required: false, suggest: true }] },
    Spec { name: "plan", description: "계획 모드: 읽기만 하며 계획을 세우고 이 창에서 승인을 받습니다 (비우면 지금 상태)", options: &[OptionSpec { name: "mode", description: "on 또는 off", required: false, suggest: true }] },
    Spec { name: "retry", description: "실패했거나 중단된 마지막 턴을 다시 시도합니다", options: &[] },
    Spec { name: "stop", description: "진행 중인 작업을 멈춥니다", options: &[] },
    Spec { name: "compact", description: "대화를 요약해 컨텍스트를 줄입니다", options: &[] },
    Spec { name: "clear", description: "이 세션의 대화 내용을 비웁니다", options: &[] },
    Spec { name: "cd", description: "작업 폴더를 보거나 옮깁니다 (그 폴더의 세션에 붙습니다)", options: &[OptionSpec { name: "path", description: "옮길 폴더 (비우면 지금 폴더와 최근에 쓴 폴더를 보여 줍니다)", required: false, suggest: true }] },
    Spec { name: "move", description: "지금 세션을 다른 폴더로 옮깁니다 (기록을 옮기고, 도구가 그 폴더에서 돕니다)", options: &[OptionSpec { name: "path", description: "세션을 옮길 폴더", required: true, suggest: true }] },
    Spec { name: "new", description: "새 세션을 시작하고 그 세션으로 옮깁니다", options: &[] },
    Spec { name: "resume", description: "지난 세션을 이어서 합니다", options: &[OptionSpec { name: "session", description: "이어서 할 세션 (비우면 목록을 보여 줍니다)", required: false, suggest: true }] },
    Spec { name: "exit", description: "지금 세션을 끝냅니다", options: &[] },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Model(Option<String>),
    Effort(Option<String>),
    Skills,
    Skill { name: String, args: Option<String> },
    Usage,
    Todo,
    /// 바뀐 파일. 값이 있으면 경로에 그 글이 든 파일만 본다.
    Diff(Option<String>),
    /// 세션의 마지막 답을 다시 본다(원본 TUI의 `/copy`에 해당한다).
    Last,
    /// 뒤에서 도는 작업 목록.
    Jobs,
    /// 대화를 HTML 파일로 받는다.
    Export,
    /// 세션 이름 바꾸기. 글로 친 명령에 이름이 없으면 `None`이고, 쓰는 법을 알려 준다.
    Rename(Option<String>),
    /// 곁질문. 글로 친 명령에 질문이 없으면 `None`이고, 쓰는 법을 알려 준다.
    Btw(Option<String>),
    Goal(Goal),
    /// 도구 실행 허락 받기를 보거나 켜고 끈다.
    Approve(crate::permit::Switch),
    /// 계획 모드를 보거나 켜고 끈다.
    Plan(crate::permit::Switch),
    Retry,
    Stop,
    Compact,
    Clear,
    /// 작업 폴더를 보거나 옮긴다([`crate::folder`]).
    Cd(Option<String>),
    /// 붙어 있는 세션을 다른 폴더로 옮긴다(원본 TUI의 `/move`). 글로 친 명령에 폴더가 없으면 `None`이고, 쓰는 법을 알려 준다.
    Move(Option<String>),
    New,
    Resume(Option<String>),
    Exit,
}

/// `/goal`이 할 일.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Goal {
    /// 지금 목표를 보여 준다.
    Show,
    /// 목표를 정하고 그 목표로 턴을 시작한다. 빈 글이면 쓰는 법을 알려 준다.
    Set(String),
    Pause,
    Resume,
    Drop,
}

/// `/goal` 뒤의 글을 푼다. 원본 TUI(`modes/controllers/goal-mode-controller.ts:52-63, 509-522`)와 같다:
/// 첫 낱말이 `set`·`show`·`pause`·`resume`·`drop`이면(대소문자 무시) 하위 명령이고, 아니면 글 전체가 목표다.
/// 글이 없으면 원본은 고르는 창을 띄우지만 여기서는 지금 목표를 보여 준다.
pub fn goal_action(arg: Option<&str>) -> Goal {
    let trimmed = arg.unwrap_or_default().trim();
    let (first, rest) = trimmed.split_once(char::is_whitespace).map_or((trimmed, ""), |(f, r)| (f, r.trim()));
    match first.to_lowercase().as_str() {
        "" | "show" => Goal::Show,
        "set" => Goal::Set(rest.to_string()),
        "pause" => Goal::Pause,
        "resume" => Goal::Resume,
        "drop" => Goal::Drop,
        _ => Goal::Set(trimmed.to_string()),
    }
}

/// `/goal`의 입력 중 제안 `(보이는 글, 값)`.
pub fn goal_suggestions() -> Vec<(String, String)> {
    [("show — 지금 목표 보기", "show"), ("pause — 목표 멈추기", "pause"), ("resume — 멈춘 목표 잇기", "resume"), ("drop — 목표 버리기", "drop")]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// `/plan`의 입력 중 제안 `(보이는 글, 값)`.
pub fn plan_suggestions() -> Vec<(String, String)> {
    [("on — 읽기만 하며 계획을 세우고 승인을 받기", "on"), ("off — 바로 일하기", "off")].into_iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
}

/// `/approve`의 입력 중 제안 `(보이는 글, 값)`.
pub fn approve_suggestions() -> Vec<(String, String)> {
    [("on — 명령을 실행하기 전에 이 창에서 허락 받기", "on"), ("off — 묻지 않고 실행", "off")].into_iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
}

/// 명령 이름과 옵션 조회 함수로 명령을 만든다. 모르는 이름이거나 필수 옵션이 없으면 `None`. 빈 옵션 값은 안 준 것으로 본다.
pub fn from_options(name: &str, option: impl Fn(&str) -> Option<String>) -> Option<Command> {
    let get = |key: &str| option(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    Some(match name {
        "status" => Command::Status,
        "model" => Command::Model(get("name")),
        "effort" => Command::Effort(get("level")),
        "skills" => Command::Skills,
        "skill" => Command::Skill { name: get("name")?, args: get("args") },
        "usage" => Command::Usage,
        "todo" => Command::Todo,
        "diff" => Command::Diff(get("file")),
        "last" => Command::Last,
        "jobs" => Command::Jobs,
        "export" => Command::Export,
        "rename" => Command::Rename(get("name")),
        "btw" => Command::Btw(get("question")),
        "goal" => Command::Goal(goal_action(get("goal").as_deref())),
        "approve" => Command::Approve(crate::permit::switch(get("mode").as_deref())),
        "plan" => Command::Plan(crate::permit::switch(get("mode").as_deref())),
        "retry" => Command::Retry,
        "stop" => Command::Stop,
        "compact" => Command::Compact,
        "clear" => Command::Clear,
        "cd" => Command::Cd(get("path")),
        "move" => Command::Move(get("path")),
        "new" => Command::New,
        "resume" => Command::Resume(get("session")),
        "exit" => Command::Exit,
        _ => return None,
    })
}

/// 글로 친 명령(`/model provider/id`, `/skill 이름 넘길 글`, `/status@봇이름`)을 푼다. 슬래시 명령을 글로 받는 전송 계층(텔레그램)이 쓴다.
/// 이 목록에 없는 `/…`는 `None`이다. 호출자는 그 글을 세션에 그대로 넘긴다(원본이 `/skill:이름` 같은 프롬프트 명령을 직접 푼다).
pub fn parse_text(text: &str) -> Option<Command> {
    let rest = text.trim().strip_prefix('/')?;
    let (head, tail) = rest.split_once(char::is_whitespace).map_or((rest, ""), |(h, t)| (h, t.trim()));
    // 텔레그램은 여러 봇이 있는 방에서 `/명령@봇이름`으로 보낸다.
    let name = head.split('@').next().unwrap_or(head);
    let spec = SPECS.iter().find(|s| s.name == name)?;
    let first = spec.options.first().map(|o| o.name);
    let (arg, more) = match spec.options.len() {
        0 | 1 => (tail, ""),
        _ => tail.split_once(char::is_whitespace).map_or((tail, ""), |(a, m)| (a, m.trim())),
    };
    let command = from_options(name, |key| if Some(key) == first { Some(arg.to_string()) } else if key == "args" { Some(more.to_string()) } else { None });
    // 이름 없는 `/skill`은 고를 목록을 보여 준다(글로 치는 창에는 입력 중 제안이 없다).
    if command.is_none() && name == "skill" { Some(Command::Skills) } else { command }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

/// 제목과 본문만 있는 카드.
pub fn note(title: &str, body: &str, tone: Tone) -> Card {
    Card::new(title, &clip(body, BODY_LIMIT), tone)
}

/// 후보 `(보이는 글, 값)` 가운데 친 글이 보이는 글이나 값에 들어 있는 것만 고른다(대소문자 무시).
pub fn filter_suggestions(candidates: Vec<(String, String)>, typed: &str) -> Vec<(String, String)> {
    let needle = typed.trim().to_lowercase();
    candidates.into_iter().filter(|(name, value)| needle.is_empty() || name.to_lowercase().contains(&needle) || value.to_lowercase().contains(&needle)).collect()
}

/// 모델 조회(`models.list`) 항목의 선택자 `provider/id`.
pub fn model_selector(item: &Value) -> Option<String> {
    Some(format!("{}/{}", item.get("provider")?.as_str()?, item.get("id")?.as_str()?))
}

/// 모델 프로필이 합성 모델로 나오는 예약 공급자. 세션 호스트가 이미 쓸 수 있는 것만 싣는다(원본 `docs/external-control-readiness.md:122`).
const PROFILE_PROVIDER: &str = "gajae-code";

/// 전체 카탈로그(`models.list`, Q10)에서 지금 쓸 수 있는 모델만 남긴다: 공급자가 `active`(`providers.list/active`, Q29의 `provider`)에 있는 것,
/// 프로필 합성 모델, 그리고 현재 모델(자격이 사라졌어도 지금 무엇을 쓰는지는 보여야 한다). 공급자 id는 글자 그대로 맞춘다(원본 `docs/sdk.md:808`).
pub fn usable_models(catalog: Vec<Value>, active: &[String]) -> Vec<Value> {
    catalog
        .into_iter()
        .filter(|m| {
            let provider = m.get("provider").and_then(Value::as_str).unwrap_or_default();
            provider == PROFILE_PROVIDER || active.iter().any(|a| a == provider) || m.get("current").and_then(Value::as_bool) == Some(true)
        })
        .collect()
}

pub fn current_model(models: &[Value]) -> Option<&Value> {
    models.iter().find(|m| m.get("current").and_then(Value::as_bool) == Some(true))
}

/// 현재 모델이 받는 추론 강도 목록.
pub fn valid_levels(models: &[Value]) -> Vec<String> {
    current_model(models).and_then(|m| m.pointer("/thinking/validLevels")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// 현재 모델의 `(선택자, 추론 강도)`.
pub fn model_line(models: &[Value]) -> (String, String) {
    match current_model(models) {
        Some(m) => (model_selector(m).unwrap_or_else(|| "?".into()), m.get("currentThinkingLevel").and_then(Value::as_str).unwrap_or("-").to_string()),
        None => ("(알 수 없음)".into(), "-".into()),
    }
}

/// 모델을 고르는 카드. `prefix`는 지금까지 고른 묶음(`""`, `공급자`, `공급자/하위`)이다.
///
/// 그 묶음의 모델이 메뉴 하나에 들어가면 모델 메뉴(id `model`)를 단다. 넘으면 선택자의 다음 `/` 마디로 다시 묶어
/// 묶음 메뉴(id `modelgroup`, 값은 더 긴 `prefix`)를 달고, 더 묶이지 않는 모델은 모델 메뉴로 함께 싣는다.
pub fn model_menu(models: &[Value], prefix: &str) -> Card {
    let (current, effort) = model_line(models);
    let under = if prefix.is_empty() { String::new() } else { format!("{prefix}/") };
    let mine: Vec<(&Value, String)> = models.iter().filter_map(|m| Some((m, model_selector(m)?))).filter(|(_, selector)| selector.starts_with(&under)).collect();
    let title = if prefix.is_empty() { "모델".to_string() } else { format!("모델 · {prefix}") };
    let head = if prefix.is_empty() { format!("지금 `{current}` · 추론 강도 `{effort}`\n\n쓸 수 있는 모델 {}개", mine.len()) } else { format!("모델 {}개", mine.len()) };
    if mine.is_empty() {
        return note(&title, if prefix.is_empty() { "쓸 수 있는 모델이 없습니다." } else { "이 묶음에 쓸 수 있는 모델이 없습니다." }, Tone::Muted);
    }
    let option = |model: &Value, selector: &str| {
        let is_current = model.get("current").and_then(Value::as_bool) == Some(true);
        let name = model.get("name").and_then(Value::as_str).unwrap_or_default();
        MenuOption { label: selector.strip_prefix(&under).unwrap_or(selector).to_string(), value: selector.to_string(), note: if is_current { format!("지금 쓰는 모델 · {name}") } else { name.to_string() } }
    };
    if mine.len() <= MENU_LIMIT {
        return note(&title, &head, Tone::Info).menu("model", "바꿀 모델을 고르세요", mine.iter().map(|(m, s)| option(m, s)).collect());
    }
    // 다음 마디로 묶는다. 마디가 더 없는 모델은 바로 고르게 둔다.
    let mut groups: Vec<(String, usize)> = Vec::new();
    let mut direct: Vec<MenuOption> = Vec::new();
    for (model, selector) in &mine {
        match selector.strip_prefix(&under).and_then(|rest| rest.split_once('/')) {
            Some((segment, _)) => {
                let key = format!("{under}{segment}");
                match groups.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, n)) => *n += 1,
                    None => groups.push((key, 1)),
                }
            }
            None => direct.push(option(model, selector)),
        }
    }
    let mut lines: Vec<String> = groups.iter().map(|(key, n)| format!("**{}/** {n}개", key.strip_prefix(&under).unwrap_or(key))).collect();
    lines.extend(direct.iter().map(|o| format!("`{}`", o.label)));
    let mut card = note(&title, &format!("{head}\n{}", lines.join("\n")), Tone::Info);
    let mut dropped = 0;
    for chunk in groups.chunks(MENU_LIMIT) {
        if card.menus.len() == MENUS_PER_CARD {
            dropped += chunk.len();
            continue;
        }
        let options = chunk.iter().map(|(key, n)| MenuOption { label: format!("{}/", key.strip_prefix(&under).unwrap_or(key)), value: key.clone(), note: format!("모델 {n}개") }).collect();
        card = card.menu("modelgroup", "묶음을 고르세요", options);
    }
    for chunk in direct.chunks(MENU_LIMIT) {
        if card.menus.len() == MENUS_PER_CARD {
            dropped += chunk.len();
            continue;
        }
        card = card.menu("model", "바꿀 모델을 고르세요", chunk.to_vec());
    }
    if dropped > 0 {
        card.footer(&format!("{dropped}개는 메뉴에 싣지 못했습니다. /model 뒤에 이름을 적어 고르세요"))
    } else if groups.is_empty() {
        card
    } else {
        card.footer("묶음을 고르면 그 안의 모델이 나옵니다")
    }
}

/// 모델을 바꾼 뒤의 답.
pub fn model_changed(models: &[Value]) -> Card {
    let (current, effort) = model_line(models);
    note("모델을 바꿨습니다", &format!("`{current}` · 추론 강도 `{effort}`"), Tone::Good)
}

/// `/effort`(강도를 안 고른 경우) 답: 현재 강도와 이 모델이 받는 값의 버튼(id `effort:<값>`).
pub fn effort_menu(models: &[Value]) -> Card {
    let (_, effort) = model_line(models);
    let levels = valid_levels(models);
    let shown = levels.iter().map(|l| format!("`{l}`")).collect::<Vec<_>>().join(" ");
    let mut card = note("추론 강도", &format!("지금 `{effort}`\n\n이 모델이 받는 값: {shown}"), Tone::Info);
    if levels.len() <= MENU_LIMIT {
        for level in &levels {
            card = card.button(&format!("effort:{level}"), level, if *level == effort { Style::Primary } else { Style::Plain });
        }
    }
    card
}

/// `/status` 답. `usage`는 `context.get`(Q03) 항목의 `usage`다.
pub fn status(session_id: &str, cwd: &str, models: &[Value], usage: Option<&Value>, busy: bool, pending_question: bool) -> Card {
    let (model, effort) = model_line(models);
    let state = if pending_question {
        "답을 기다리는 질문이 있습니다"
    } else if busy {
        "작업 중"
    } else {
        "대기 중"
    };
    let context = match usage {
        Some(u) => match (u.get("tokens").and_then(Value::as_u64), u.get("contextWindow").and_then(Value::as_u64), u.get("percent").and_then(Value::as_f64)) {
            (Some(tokens), Some(window), Some(percent)) => format!("{percent:.1}% ({tokens} / {window} 토큰)"),
            _ => "-".to_string(),
        },
        None => "-".to_string(),
    };
    Card::new("세션 상태", "", if busy || pending_question { Tone::Warn } else { Tone::Good })
        .field("상태", state, true)
        .field("모델", &format!("`{model}`"), true)
        .field("추론 강도", &format!("`{effort}`"), true)
        .field("컨텍스트", &context, true)
        .field("작업 폴더", &format!("`{cwd}`"), false)
        .footer(&format!("세션 {session_id}"))
}

/// 수를 세 자리마다 쉼표로 끊어 적는다.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `/usage` 답. `usage`는 `usage.get`(Q09) 항목이다: `{input, output, cacheRead, cacheWrite, premiumRequests, cost}`(실측 `appclone/bench/host-ops-original.txt`).
pub fn usage(usage: Option<&Value>) -> Card {
    let Some(usage) = usage else {
        return note("사용량", "세션이 사용량을 알려 주지 않았습니다.", Tone::Muted);
    };
    // 수가 아닌 값은 0으로 치지 않고 `-`로 보여 준다.
    let tokens = |key: &str| usage.get(key).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).map_or("-".to_string(), |n| format!("{} 토큰", grouped(n.round() as u64)));
    let mut card = Card::new("사용량", "", Tone::Info).field("입력", &tokens("input"), true).field("출력", &tokens("output"), true).field("캐시 읽기", &tokens("cacheRead"), true).field("캐시 쓰기", &tokens("cacheWrite"), true);
    card = card.field("비용", &usage.get("cost").and_then(Value::as_f64).map_or("-".to_string(), |c| format!("${c:.4}")), true);
    match usage.get("premiumRequests").and_then(Value::as_f64) {
        Some(n) if n > 0.0 => card.field("프리미엄 요청", &format!("{n}"), true),
        _ => card,
    }
    .footer("이 세션에서 지금까지 쓴 양")
}

/// `/last` 답. 글은 이 카드 아래에 보통 글로 보낸다.
pub fn last(found: bool) -> Card {
    if found { Card::new("마지막 답", "세션이 마지막으로 한 답을 아래에 다시 보냅니다.", Tone::Info) } else { Card::new("마지막 답", "이 세션에는 아직 답이 없습니다.", Tone::Muted) }
}

/// `/jobs`에서 "최근에 끝난 것"으로 보여 주는 작업 수. 원본 TUI의 `/jobs`와 같다(원본 `modes/controllers/command-controller.ts:904`).
const RECENT_JOBS: usize = 5;
/// `/jobs`에서 보여 주는 도는 작업 수의 상한(카드 본문 길이 때문).
const RUNNING_JOBS: usize = 15;
const JOB_LABEL_LIMIT: usize = 100;

/// 작업 한 줄: `` `bg_1` bash · 끝남 · 12초 ``과 그 아래의 이름표(명령 글 등).
fn job_lines(job: &Value, now_ms: u64) -> String {
    let text = |key: &str| job.get(key).and_then(Value::as_str).unwrap_or("?").replace('`', "'");
    let time = |key: &str| job.get(key).and_then(Value::as_f64).filter(|t| t.is_finite() && *t >= 0.0).map(|t| t as u64);
    let status = match job.get("status").and_then(Value::as_str) {
        Some("running") => "돌고 있음",
        Some("completed") => "끝남",
        Some("cancelled") => "취소됨",
        Some("failed") => "실패",
        _ => "알 수 없음",
    };
    // 끝난 시각이 없으면(도는 중) 지금까지를 센다(원본 `jobElapsedMs`).
    let spent = time("startTime").map(|start| time("endTime").unwrap_or(now_ms).saturating_sub(start));
    let took = spent.map_or(String::new(), |ms| format!(" · {}", crate::progress::elapsed(std::time::Duration::from_millis(ms))));
    let label = preview(&text("label"), JOB_LABEL_LIMIT);
    format!("`{}` {} · {status}{took}\n`{label}`", text("id"), text("type"))
}

/// `/jobs` 답. `snapshot`은 `runtime.jobs.list`(Q25)의 항목이다: `{running, recent, delivery}`, 작업은 `{id, type, status, label, startTime, endTime?}`
/// (원본 `session/agent-session.ts:7845-7874`, 실측 `appclone/bench/host-ops2-original.txt`). 세션에 작업 관리자가 없으면 항목이 `null`이다.
pub fn jobs(snapshot: Option<&Value>, now_ms: u64) -> Card {
    let Some(snapshot) = snapshot.filter(|s| s.is_object()) else {
        return Card::new("뒤에서 도는 작업", "이 세션에서는 뒤에서 도는 작업을 쓸 수 없습니다.", Tone::Muted);
    };
    let list = |key: &str| snapshot.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let (running, recent) = (list("running"), list("recent"));
    if running.is_empty() && recent.is_empty() {
        return Card::new("뒤에서 도는 작업", "아직 뒤에서 돌린 작업이 없습니다.", Tone::Muted);
    }
    let mut body = Vec::new();
    if !running.is_empty() {
        body.push(format!("**돌고 있는 것 {}개**", running.len()));
        body.extend(running.iter().take(RUNNING_JOBS).map(|job| job_lines(job, now_ms)));
        if running.len() > RUNNING_JOBS {
            body.push(format!("… 그 밖에 {}개", running.len() - RUNNING_JOBS));
        }
    }
    if !recent.is_empty() {
        body.push("**최근에 끝난 것**".to_string());
        body.extend(recent.iter().take(RECENT_JOBS).map(|job| job_lines(job, now_ms)));
    }
    let tone = if running.is_empty() { Tone::Muted } else { Tone::Info };
    Card::new(&format!("뒤에서 도는 작업: {}개", running.len()), &clip(&body.join("\n"), BODY_LIMIT), tone)
}

/// `session.export_html`이 돌려준 경로에서 파일 이름을 꺼낸다. 원본이 짓는 이름(`gjc-session-<시작 시각>_<세션 id>.html`,
/// 실측 `appclone/bench/host-ops2-original.txt`)이 아니면 `None`이다. 그 이름의 파일만 읽고 지운다.
pub fn export_name<'a>(path: &'a str, session_id: &str) -> Option<&'a str> {
    let name = path.rsplit('/').next()?;
    let middle = name.strip_prefix("gjc-session-")?.strip_suffix(".html")?.strip_suffix(session_id)?.strip_suffix('_')?;
    (!session_id.is_empty() && !middle.is_empty() && middle.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then_some(name)
}

/// 바이트 수를 사람이 읽는 글로: `812 B`, `189.4 KiB`, `3.2 MiB`.
pub fn size_text(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let n = bytes as f64;
    if n < KIB { format!("{bytes} B") } else if n < KIB * KIB { format!("{:.1} KiB", n / KIB) } else { format!("{:.1} MiB", n / KIB / KIB) }
}

/// `/export` 답. 파일은 이 카드 아래에 올린다.
pub fn exported(name: &str, bytes: u64) -> Card {
    Card::new("대화 내보내기", &format!("대화 전체를 HTML 파일로 보냅니다({}). 브라우저로 엽니다.\n`{name}`", size_text(bytes)), Tone::Good)
}

/// `/todo` 답. `phases`는 `todo.list`(Q05) 항목들이다: `{name, tasks: [{content, status, notes?}]}`,
/// `status`는 `pending`·`in_progress`·`completed`·`abandoned`(원본 `tools/todo-write.ts:20-37`).
pub fn todos(phases: &[Value]) -> Card {
    let tasks_of = |phase: &Value| phase.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default();
    let status_of = |task: &Value| task.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
    let all: Vec<Value> = phases.iter().flat_map(tasks_of).collect();
    if all.is_empty() {
        return note("할 일", "할 일 목록이 비어 있습니다.", Tone::Muted);
    }
    // 버린 일은 남은 일로 세지 않는다.
    let live = all.iter().filter(|t| status_of(t) != "abandoned").count();
    let done = all.iter().filter(|t| status_of(t) == "completed").count();
    let mut body = String::new();
    let mut hidden = 0;
    for phase in phases {
        let tasks = tasks_of(phase);
        if tasks.is_empty() {
            continue;
        }
        let mut block = format!("**{}**\n", phase.get("name").and_then(Value::as_str).unwrap_or("?"));
        for task in &tasks {
            let status = status_of(task);
            let mark = match status.as_str() {
                "completed" => "✅",
                "in_progress" => "▶️",
                "abandoned" => "✖️",
                _ => "▫️",
            };
            block.push_str(&format!("{mark} {}\n", preview(task.get("content").and_then(Value::as_str).unwrap_or_default(), 200)));
            // 적어 둔 글은 하고 있는 일에만 보여 준다(원본 TUI와 같다, 원본 `tools/todo-write.ts:25-30`).
            if status == "in_progress" {
                for text in task.get("notes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                    block.push_str(&format!("　└ {}\n", preview(text, 160)));
                }
            }
        }
        if body.chars().count() + block.chars().count() > BODY_LIMIT - 40 {
            hidden += tasks.len();
        } else {
            body.push_str(&block);
        }
    }
    if hidden > 0 {
        body.push_str(&format!("… 외 {hidden}개"));
    }
    let tone = if done == live { Tone::Good } else { Tone::Info };
    Card::new(&format!("할 일 {done}/{live}"), body.trim_end(), tone)
}

/// 바뀐 파일 하나(`diff.list_files`, Q06 항목 `{id, path, body}`). 줄 수는 `body`(그 파일의 `git diff`)의 헝크 안에서 센다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub body: String,
}

/// 바뀐 파일 목록을 푼다. `filter`가 있으면 경로에 그 글이 든 것만 남긴다(대소문자 무시).
pub fn changed_files(items: &[Value], filter: Option<&str>) -> Vec<Changed> {
    let needle = filter.map(str::to_lowercase);
    items
        .iter()
        .filter_map(|item| {
            let path = item.get("path").and_then(Value::as_str)?.to_string();
            let body = item.get("body").and_then(Value::as_str).unwrap_or_default().to_string();
            if needle.as_ref().is_some_and(|n| !path.to_lowercase().contains(n)) {
                return None;
            }
            // 머리말의 `--- a/…`·`+++ b/…`를 세지 않으려고 첫 헝크(`@@`) 뒤부터 센다.
            let hunks = body.lines().skip_while(|l| !l.starts_with("@@"));
            let (added, removed) = hunks.fold((0, 0), |(a, r), line| if line.starts_with('+') { (a + 1, r) } else if line.starts_with('-') { (a, r + 1) } else { (a, r) });
            Some(Changed { path, added, removed, body })
        })
        .collect()
}

/// `/diff` 답의 카드: 파일마다 경로와 더한·뺀 줄 수. `total`은 거르기 전의 파일 수다.
pub fn diff_summary(files: &[Changed], total: usize, filter: Option<&str>) -> Card {
    if files.is_empty() {
        return match filter {
            Some(f) if total > 0 => note("바뀐 파일", &format!("경로에 `{f}`가 든 바뀐 파일이 없습니다. 바뀐 파일은 {total}개입니다."), Tone::Muted),
            _ => note("바뀐 파일", "바뀐 파일이 없습니다.", Tone::Muted),
        }
        .footer(UNTRACKED_NOTE);
    }
    let (added, removed) = files.iter().fold((0, 0), |(a, r), f| (a + f.added, r + f.removed));
    let mut body = String::new();
    let mut shown = 0;
    for file in files {
        let line = format!("`{}` +{} −{}\n", file.path, file.added, file.removed);
        if body.chars().count() + line.chars().count() > BODY_LIMIT - 40 {
            break;
        }
        body.push_str(&line);
        shown += 1;
    }
    if shown < files.len() {
        body.push_str(&format!("… 외 {}개", files.len() - shown));
    }
    Card::new(&format!("바뀐 파일 {}개 (+{added} −{removed})", files.len()), body.trim_end(), Tone::Info).footer(UNTRACKED_NOTE)
}

/// 세션 호스트의 바뀐 파일 조회는 `git diff`라서 새로 만든(추적하지 않는) 파일은 나오지 않는다(실측 `appclone/bench/host-ops-original.txt`).
const UNTRACKED_NOTE: &str = "git이 추적하지 않는 새 파일은 나오지 않습니다";

/// 바뀐 내용을 글로 보낼 수 있는 길이(글자 수). 넘으면 파일로 붙인다.
pub const DIFF_INLINE: usize = 3500;

/// 바뀐 내용 전체(파일들의 `git diff`를 이은 것).
pub fn diff_text(files: &[Changed]) -> String {
    files.iter().map(|f| f.body.trim_end_matches('\n')).filter(|b| !b.is_empty()).collect::<Vec<_>>().join("\n")
}

/// 바뀐 내용을 코드 울타리에 넣어 글로 보낼 수 있으면 그 글을 돌려준다. 길거나, 안에 울타리 표시(```` ``` ````)가 있어 울타리가 깨지면 `None`이다(파일로 붙인다).
pub fn diff_inline(diff: &str) -> Option<String> {
    (!diff.is_empty() && diff.chars().count() <= DIFF_INLINE && !diff.contains("```")).then(|| format!("```diff\n{diff}\n```"))
}

/// `/rename` 답.
pub fn renamed(name: &str, outcome: Option<bool>) -> Card {
    match outcome {
        Some(true) => note("세션 이름을 바꿨습니다", &format!("`{}`", preview(name, 200)), Tone::Good),
        // 원본은 이름을 바꾸지 않았으면 `renamed: false`로 답한다(빈 이름 등, 실측 `appclone/bench/host-ops-original.txt`).
        Some(false) => note("세션 이름", "세션이 이름을 바꾸지 않았습니다.", Tone::Muted),
        None => note("세션 이름", "바꿀 이름을 적어 주세요: `/rename 새 이름`", Tone::Muted),
    }
}

/// `/btw` 답: 카드와, 답이 카드에 다 들어가지 않을 때 따로 보낼 글.
/// `reply`가 빈 글이면 모델이 글로 답하지 않은 것이다(도구만 부르려 한 경우, 실측 `appclone/bench/host-btw-original.txt`).
pub fn side_reply(question: &str, reply: &str) -> (Card, Option<String>) {
    let title = format!("곁질문 · {}", preview(question, 80));
    let footer = "작업을 끊지 않았고 대화 기록에 남지 않습니다";
    let reply = reply.trim();
    if reply.is_empty() {
        return (note(&title, "모델이 글로 답하지 않았습니다. 질문을 바꿔 다시 보내 보세요.", Tone::Muted), None);
    }
    if reply.chars().count() > BODY_LIMIT {
        return (note(&title, "답이 길어 아래에 이어 보냅니다.", Tone::Info).footer(footer), Some(reply.to_string()));
    }
    (note(&title, reply, Tone::Info).footer(footer), None)
}

/// `/btw`가 거절됐을 때의 답.
pub fn side_refused(code: Option<&str>, message: &str) -> Card {
    match code {
        Some("busy") => note("곁질문", "앞선 곁질문의 답을 기다리는 중입니다. 그 답이 온 뒤에 다시 보내세요.", Tone::Muted),
        Some("unavailable") => note("곁질문", &format!("이 세션은 곁질문을 받지 않습니다. ({message})"), Tone::Bad),
        _ => note("곁질문", message, Tone::Bad),
    }
}

/// `/btw`를 질문 없이, 또는 너무 긴 질문으로 보냈을 때의 답.
pub fn side_usage(too_long: bool) -> Card {
    if too_long {
        note("곁질문", "질문이 너무 깁니다(16 KiB까지). 줄여서 다시 보내 주세요.", Tone::Muted)
    } else {
        note("곁질문", "물을 것을 적어 주세요: `/btw 지금 어디까지 했어?`", Tone::Muted)
    }
}

/// `mode.goal.operate`의 결과에서 목표를 꺼낸다. 결과는 `{enabled, mode, goal}`이거나(만들기·보기·멈추기·잇기)
/// 목표 그 자체이거나(버리기) `null`이다(목표가 없을 때). 실측 `appclone/bench/host-goal-plan-original.txt`.
pub fn goal_of(result: &Value) -> Option<&Value> {
    let goal = result.get("goal").filter(|g| g.is_object()).unwrap_or(result);
    goal.get("objective").and_then(Value::as_str).map(|_| goal)
}

/// 목표의 상태(`active`·`paused`·`complete`·`dropped`, 원본 `goals/state.ts:3`). 목표가 없으면 `None`.
pub fn goal_status(result: &Value) -> Option<&str> {
    goal_of(result)?.get("status").and_then(Value::as_str)
}

/// 목표 하나를 보여 주는 카드: 목표, 상태, 쓴 토큰, 쓴 시간(원본 TUI의 "Show details", `goal-mode-controller.ts:539-551`).
fn goal_card(title: &str, goal: &Value, tone: Tone) -> Card {
    let status = match goal.get("status").and_then(Value::as_str) {
        Some("active") => "진행 중",
        Some("paused") => "멈춤",
        Some("complete") => "끝남",
        Some("dropped") => "버림",
        Some(other) => other,
        None => "-",
    };
    let number = |key: &str| goal.get(key).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0);
    Card::new(title, &clip(goal.get("objective").and_then(Value::as_str).unwrap_or_default(), BODY_LIMIT), tone)
        .field("상태", status, true)
        .field("쓴 토큰", &number("tokensUsed").map_or("-".to_string(), |n| grouped(n.round() as u64)), true)
        .field("쓴 시간", &number("timeUsedSeconds").map_or("-".to_string(), |n| crate::progress::elapsed(std::time::Duration::from_secs(n.round() as u64))), true)
}

const NO_GOAL: &str = "목표가 없습니다. `/goal <목표>`로 정하면 끝날 때까지 이어서 일합니다.";

/// `/goal`(보기)의 답.
pub fn goal_shown(result: &Value) -> Card {
    match goal_of(result) {
        Some(goal) => goal_card("목표", goal, Tone::Info).footer("/goal pause · resume · drop"),
        None => note("목표", NO_GOAL, Tone::Muted),
    }
}

/// `/goal pause`의 답. 목표가 없으면 호스트는 `null`을 준다.
pub fn goal_paused(result: &Value) -> Card {
    match goal_of(result) {
        Some(goal) => goal_card("목표를 멈췄습니다", goal, Tone::Good).footer("도는 턴이 있으면 그 턴까지만 하고 더 이어가지 않습니다. 이으려면 /goal resume"),
        None => note("목표", "멈출 목표가 없습니다.", Tone::Muted),
    }
}

/// `/goal drop`을 확인한 뒤의 답. 목표가 없으면 호스트는 `null`을 준다.
pub fn goal_dropped(result: &Value) -> Card {
    match goal_of(result) {
        Some(goal) => goal_card("목표를 버렸습니다", goal, Tone::Good),
        None => note("목표", "버릴 목표가 없습니다.", Tone::Muted),
    }
}

/// `/goal <목표>`와 `/goal resume`이 끝난 모습.
#[derive(Debug)]
pub enum GoalStart {
    /// 목표를 정했거나 이었고, 그 목표로 턴을 시작했다. 안의 값은 호스트가 준 목표 상태다.
    Started { resumed: bool, state: Value },
    /// 이미 목표가 있어서 새로 정하지 않았다.
    Exists(Value),
    /// 이을 목표(멈춘 목표)가 없다.
    NothingPaused,
    Failed(String),
}

/// `/goal <목표>`와 `/goal resume`의 답.
pub fn goal_started(outcome: &GoalStart) -> Card {
    match outcome {
        GoalStart::Started { resumed, state } => {
            let title = if *resumed { "목표를 이어서 합니다" } else { "목표를 정했습니다" };
            match goal_of(state) {
                Some(goal) => goal_card(title, goal, Tone::Good).footer("끝날 때까지 이어서 일합니다. 멈추려면 /goal pause"),
                None => note(title, "끝날 때까지 이어서 일합니다. 멈추려면 `/goal pause`.", Tone::Good),
            }
        }
        GoalStart::Exists(state) => {
            let hint = match goal_status(state) {
                Some("paused") => "멈춘 목표가 있습니다. `/goal resume`으로 잇거나 `/goal drop`으로 버린 뒤 새로 정하세요.",
                _ => "이미 목표가 있습니다. `/goal drop`으로 버린 뒤 새로 정하세요.",
            };
            let card = note("목표", hint, Tone::Muted);
            match goal_of(state).and_then(|g| g.get("objective")).and_then(Value::as_str) {
                Some(objective) => card.field("지금 목표", &preview(objective, 200), false),
                None => card,
            }
        }
        GoalStart::NothingPaused => note("목표", "이을 목표가 없습니다. 멈춘 목표가 있을 때만 쓸 수 있습니다.", Tone::Muted),
        GoalStart::Failed(message) => note("목표", message, Tone::Bad),
    }
}

/// 도구 없이 글만 답하는 턴이 `turns`번 이어져 목표를 멈췄을 때 알리는 카드. 멈출 목표가 없었으면 `None`.
pub fn goal_stalled(result: &Value, turns: u32) -> Option<Card> {
    let goal = goal_of(result)?;
    Some(goal_card("목표를 멈췄습니다", goal, Tone::Warn).footer(&format!("모델이 도구를 쓰지 않고 답만 {turns}번 이어서 해서 멈췄습니다. 이으려면 /goal resume")))
}

/// 채팅으로 정한 목표의 턴이 더 이어지지 않을 때 알리는 카드.
pub fn goal_settled(result: &Value) -> Card {
    match (goal_of(result), goal_status(result)) {
        (Some(goal), Some("paused")) => goal_card("목표가 멈춰 있습니다", goal, Tone::Warn).footer("이으려면 /goal resume"),
        (Some(goal), Some("active")) => goal_card("목표가 아직 남아 있습니다", goal, Tone::Info).footer("글을 보내면 이어서 합니다. 멈추려면 /goal pause"),
        // 끝낸 목표와 버린 목표는 호스트가 똑같이 "없음"으로 답한다.
        _ => note("목표가 끝났습니다", "이 세션에 남은 목표가 없습니다(마쳤거나 버렸습니다).", Tone::Good),
    }
}

/// `/goal set`을 목표 없이 보냈을 때의 답.
pub fn goal_usage() -> Card {
    note("목표", "목표를 적어 주세요: `/goal README를 한국어로 옮기기`", Tone::Muted)
}

/// `/skills` 답.
pub fn skills(items: &[Value]) -> Card {
    if items.is_empty() {
        return note("스킬", "쓸 수 있는 스킬이 없습니다.", Tone::Muted);
    }
    let mut body = String::new();
    let mut shown = 0;
    for item in items {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("?");
        let line = format!("**{name}** — {}\n", preview(item.get("description").and_then(Value::as_str).unwrap_or_default(), 110));
        if body.chars().count() + line.chars().count() > BODY_LIMIT - 60 {
            break;
        }
        body.push_str(&line);
        shown += 1;
    }
    if shown < items.len() {
        body.push_str(&format!("… 외 {}개", items.len() - shown));
    }
    // 메뉴(id `skill`)에서 고르면 넘길 글 없이 실행한다.
    let options = items.iter().take(MENU_LIMIT).filter_map(|item| Some(MenuOption { label: item.get("name")?.as_str()?.to_string(), value: item.get("name")?.as_str()?.to_string(), note: preview(item.get("description").and_then(Value::as_str).unwrap_or_default(), 90) })).collect();
    Card::new(&format!("스킬 {}개", items.len()), &body, Tone::Info).footer("고르면 바로 실행합니다. 넘길 글이 있으면 /skill 이름 글").menu("skill", "실행할 스킬을 고르세요", options)
}

/// `/resume`(세션을 안 고른 경우) 답: 지난 세션 목록과 선택 메뉴(id `resume`). `live`는 지금 떠 있는 세션 id들이다.
pub fn resume_menu(sessions: &[Past], live: &[String], bound: Option<&str>) -> Card {
    if sessions.is_empty() {
        return note("이어서 할 세션", "이 폴더에 지난 세션이 없습니다. `/new`로 새로 시작하세요.", Tone::Muted);
    }
    let mark = |id: &str| if bound == Some(id) { " · 지금 연결됨" } else if live.iter().any(|l| l == id) { " · 실행 중" } else { "" };
    let shown = || sessions.iter().take(MENU_LIMIT);
    let lines: Vec<String> = shown().map(|s| format!("`{}` {}{} — {}", s.when, s.label, mark(&s.id), s.id.chars().take(8).collect::<String>())).collect();
    let options = shown().map(|s| MenuOption { label: s.label.clone(), value: s.id.clone(), note: format!("{}{}", s.when, mark(&s.id)) }).collect();
    note("이어서 할 세션", &lines.join("\n"), Tone::Info).menu("resume", "세션을 고르세요", options)
}

/// 경로를 카드 글의 `코드`로 싣는다. 경로 안의 백틱은 `'`로 바꾼다.
pub(crate) fn coded(path: &std::path::Path) -> String {
    format!("`{}`", path.to_string_lossy().replace('`', "'"))
}

/// 긴 경로는 끝쪽(폴더 이름 쪽)을 남긴다.
fn path_tail(path: &std::path::Path, max: usize) -> String {
    let full = path.to_string_lossy();
    let count = full.chars().count();
    if count <= max { full.into_owned() } else { format!("…{}", full.chars().skip(count + 1 - max).collect::<String>()) }
}

/// `/cd`(폴더를 안 적은 경우) 답: 지금 폴더와, 세션이 있는 폴더를 고르는 메뉴(id `cd`, 값은 [`Folder::key`]). `live`는 지금 폴더에서 도는 세션 수다.
pub fn folder_menu(current: &std::path::Path, live: usize, folders: &[Folder]) -> Card {
    let now = format!("지금 {} · 실행 중인 세션 {live}개", coded(current));
    let others: Vec<&Folder> = folders.iter().filter(|f| f.path != current).take(MENU_LIMIT).collect();
    if others.is_empty() {
        return note("작업 폴더", &format!("{now}\n\n세션이 있는 다른 폴더가 없습니다. 옮길 폴더를 `/cd 경로`로 적으세요."), Tone::Info);
    }
    let lines: Vec<String> = others.iter().map(|f| format!("`{}` {}", f.when, coded(&f.path))).collect();
    let options = others.iter().map(|f| MenuOption { label: path_tail(&f.path, 90), value: f.key.clone(), note: f.when.clone() }).collect();
    note("작업 폴더", &format!("{now}\n\n최근에 쓴 폴더\n{}\n\n목록에 없는 폴더는 `/cd 경로`로 적으세요.", lines.join("\n")), Tone::Info).menu("cd", "옮길 폴더를 고르세요", options)
}

/// 작업 폴더를 옮긴 뒤의 답. `live`는 그 폴더에서 도는 세션들이고(하나면 거기에 붙었다) `past`는 지난 세션이 있는지다.
/// `more`는 덧붙일 글(떠난 세션에 대한 안내)이다.
pub fn folder_changed(folder: &std::path::Path, live: &[String], past: bool, more: Option<(String, Tone)>) -> Card {
    let state = match live {
        [only] => format!("실행 중인 세션 `{only}`에 연결했습니다. 여기에 쓰면 이 세션에 전달합니다."),
        [] if past => "실행 중인 세션이 없습니다. `/new`로 새로 시작하거나 `/resume`으로 지난 세션을 이어서 하세요.".to_string(),
        [] => "이 폴더에는 세션이 없습니다. `/new`로 시작하세요.".to_string(),
        many => format!("실행 중인 세션이 {}개입니다. `/resume`으로 고르세요.", many.len()),
    };
    let moved = format!("작업 폴더를 {}로 옮겼습니다.\n\n{state}", coded(folder));
    match more {
        None => note("작업 폴더", &moved, Tone::Good),
        Some((more, tone)) => note("작업 폴더", &format!("{moved}\n\n{more}"), tone),
    }
}

/// 세션을 다시 띄우는 버튼의 id 앞머리. 버튼 id는 `restart:<세션 id>`다.
pub const RESTART: &str = "restart";

/// `/move` 답. `moved`가 `None`이면 쓰는 법, `Ok`면 옮긴 폴더와 그 세션의 id(다시 띄우기 버튼을 단다), `Err`면 옮기지 못한 까닭이다.
pub fn session_moved(moved: Option<Result<(&std::path::Path, &str), &str>>) -> Card {
    match moved {
        None => note("세션 옮기기", "옮길 폴더를 적으세요: `/move 폴더`\n지금 세션과 그 기록을 그 폴더로 옮깁니다. 그 뒤로 도구는 그 폴더에서 돕니다.", Tone::Muted),
        Some(Ok((folder, session_id))) => note(
            "세션을 옮겼습니다",
            &format!(
                "세션이 이제 {}에서 일합니다.\n\n이 세션을 다시 띄우기 전까지는 터미널 화면의 폴더 표시가 그대로이고, 진행 카드의 모델 호출 수가 늘지 않으며, 뒤로 넘긴 명령이 끝났다는 알림에 대한 답이 여기로 오지 않습니다(원본의 결함).\n\n**다시 띄우기**를 누르면 세션을 끝내고 이 폴더에서 이어서 띄웁니다. 뒤에서 도는 작업은 끝나고, 켜 둔 허락 받기는 꺼집니다.",
                coded(folder)
            ),
            Tone::Good,
        )
        .button(&format!("{RESTART}:{session_id}"), "다시 띄우기", Style::Plain),
        Some(Err(why)) => note("세션 옮기기", why, Tone::Bad),
    }
}

/// 확인이 필요한 명령의 답: 설명과 `실행`/`취소` 버튼. 버튼 id는 `<action>:<session_id>`와 `cancel`이다.
pub fn confirm(action: &str, session_id: &str, title: &str, description: &str, go_label: &str) -> Card {
    note(title, description, Tone::Warn).button(&format!("{action}:{session_id}"), go_label, Style::Danger).button("cancel", "취소", Style::Plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 작업_폴더_카드() {
        use std::path::{Path, PathBuf};
        let folder = |path: &str, when: &str| Folder { path: PathBuf::from(path), when: when.into(), key: format!("key-{}", path.chars().count()) };
        let folders = [folder("/work/app", "11-12 05:00"), folder("/work/now", "11-11 20:00"), folder(&format!("/{}/끝`폴더", "긴".repeat(120)), "11-10 09:30")];
        let card = folder_menu(Path::new("/work/now"), 2, &folders);
        assert!(card.body.starts_with("지금 `/work/now` · 실행 중인 세션 2개\n\n최근에 쓴 폴더\n`11-12 05:00` `/work/app`\n`11-10 09:30` `/긴"), "{}", card.body);
        assert!(card.body.contains("끝'폴더`"), "경로 안의 백틱은 바꾼다: {}", card.body);
        assert_eq!(card.menus.len(), 1);
        assert_eq!(card.menus[0].id, "cd");
        let options = &card.menus[0].options;
        assert_eq!(options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(), ["key-9", "key-126"], "지금 폴더는 메뉴에 넣지 않는다");
        assert_eq!((options[0].label.as_str(), options[0].note.as_str()), ("/work/app", "11-12 05:00"));
        assert!(options[1].label.chars().count() == 90 && options[1].label.starts_with('…') && options[1].label.ends_with("/끝`폴더"), "긴 경로는 끝쪽을 남긴다: {}", options[1].label);

        let alone = folder_menu(Path::new("/work/now"), 0, &folders[1..2]);
        assert!(alone.menus.is_empty() && alone.body.contains("세션이 있는 다른 폴더가 없습니다"), "{}", alone.body);
        let many: Vec<Folder> = (0..40).map(|i| folder(&format!("/w/{i}"), "11-12 05:00")).collect();
        assert_eq!(folder_menu(Path::new("/x"), 0, &many).menus[0].options.len(), MENU_LIMIT);

        let moved = |live: &[&str], past: bool| folder_changed(Path::new("/work/app"), &live.iter().map(|s| s.to_string()).collect::<Vec<_>>(), past, None);
        assert_eq!(moved(&["s1"], true).body, "작업 폴더를 `/work/app`로 옮겼습니다.\n\n실행 중인 세션 `s1`에 연결했습니다. 여기에 쓰면 이 세션에 전달합니다.");
        assert!(moved(&["s1", "s2"], true).body.ends_with("실행 중인 세션이 2개입니다. `/resume`으로 고르세요."));
        assert!(moved(&[], true).body.ends_with("`/new`로 새로 시작하거나 `/resume`으로 지난 세션을 이어서 하세요."));
        assert!(moved(&[], false).body.ends_with("이 폴더에는 세션이 없습니다. `/new`로 시작하세요."));
        assert_eq!(moved(&[], false).tone, Tone::Good);
        assert!(session_moved(None).body.starts_with("옮길 폴더를 적으세요: `/move 폴더`"));
        let done = session_moved(Some(Ok((Path::new("/work/a`b"), "01a1cc85-d33a-778a-8d76-e5ed8f96ca4e"))));
        assert!(done.tone == Tone::Good && done.title == "세션을 옮겼습니다" && done.body.starts_with("세션이 이제 `/work/a'b`에서 일합니다."), "{}", done.body);
        assert_eq!(done.buttons.iter().map(|b| (b.id.as_str(), b.label.as_str())).collect::<Vec<_>>(), [("restart:01a1cc85-d33a-778a-8d76-e5ed8f96ca4e", "다시 띄우기")]);
        assert!(done.buttons.iter().all(|b| b.id.len() <= 64), "텔레그램 버튼 값 한도");
        let refused = session_moved(Some(Err("까닭")));
        assert_eq!((refused.title.as_str(), refused.body.as_str(), refused.tone), ("세션 옮기기", "까닭", Tone::Bad));
        let warned = folder_changed(Path::new("/work/app"), &[], false, Some(("덧붙임".into(), Tone::Warn)));
        assert!(warned.tone == Tone::Warn && warned.body.ends_with("\n\n덧붙임"));
    }

    #[test]
    fn 명세는_전송_계층의_제약을_지킨다() {
        let names: Vec<&str> = SPECS.iter().map(|s| s.name).collect();
        assert_eq!(names, ["status", "model", "effort", "skills", "skill", "usage", "todo", "diff", "last", "jobs", "export", "rename", "btw", "goal", "approve", "plan", "retry", "stop", "compact", "clear", "cd", "move", "new", "resume", "exit"]);
        for spec in SPECS {
            assert!(spec.name.len() <= 32 && spec.name.chars().all(|c| c.is_ascii_lowercase()), "{}", spec.name);
            assert!(spec.description.chars().count() <= 100, "{} 설명이 100자를 넘는다", spec.name);
            // 필수 옵션은 선택 옵션보다 앞에 와야 한다(디스코드 규칙).
            let required: Vec<bool> = spec.options.iter().map(|o| o.required).collect();
            assert!(required.windows(2).all(|w| w[0] || !w[1]), "{}", spec.name);
            // 명세의 모든 명령은 실제로 풀려야 한다.
            assert!(from_options(spec.name, |_| Some("x".into())).is_some(), "{}", spec.name);
        }
    }

    #[test]
    fn 옵션으로_명령을_만든다() {
        let with = |pairs: &'static [(&'static str, &'static str)]| move |key: &str| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| (*v).to_string());
        assert_eq!(from_options("model", with(&[("name", " mock/m ")])), Some(Command::Model(Some("mock/m".into()))));
        assert_eq!(from_options("model", with(&[])), Some(Command::Model(None)));
        assert_eq!(from_options("effort", with(&[("level", "  ")])), Some(Command::Effort(None)), "빈 값은 안 준 것으로 본다");
        assert_eq!(from_options("skill", with(&[("args", "해 줘"), ("name", "ralplan")])), Some(Command::Skill { name: "ralplan".into(), args: Some("해 줘".into()) }));
        assert_eq!(from_options("skill", with(&[])), None, "필수 옵션이 없다");
        assert_eq!(from_options("nope", with(&[])), None);
    }

    #[test]
    fn 글로_친_명령을_푼다() {
        assert_eq!(parse_text("/status"), Some(Command::Status));
        assert_eq!((parse_text("/usage"), parse_text("/todo")), (Some(Command::Usage), Some(Command::Todo)));
        assert_eq!((parse_text("/last"), parse_text("/jobs"), parse_text("/export 덧붙인 글")), (Some(Command::Last), Some(Command::Jobs), Some(Command::Export)));
        assert_eq!(parse_text("/diff"), Some(Command::Diff(None)));
        assert_eq!(parse_text("/diff src/내 파일.rs"), Some(Command::Diff(Some("src/내 파일.rs".into()))));
        assert_eq!(parse_text("/rename 새 이름  "), Some(Command::Rename(Some("새 이름".into()))));
        assert_eq!(parse_text("/btw 지금 어디까지  했어?"), Some(Command::Btw(Some("지금 어디까지  했어?".into()))), "질문은 통째로 넘긴다");
        assert_eq!(parse_text("/btw"), Some(Command::Btw(None)), "질문이 없으면 쓰는 법을 알려 준다(세션에 글로 넘기지 않는다)");
        assert_eq!(parse_text("/rename"), Some(Command::Rename(None)), "이름이 없으면 쓰는 법을 알려 준다(세션에 글로 넘기지 않는다)");
        assert_eq!(parse_text("/cd"), Some(Command::Cd(None)));
        assert_eq!(parse_text("/move"), Some(Command::Move(None)), "폴더가 없으면 쓰는 법을 알려 준다");
        assert_eq!(parse_text("/move ../다른 곳"), Some(Command::Move(Some("../다른 곳".into()))));
        assert_eq!(parse_text("/cd  ~/내 작업/앱 "), Some(Command::Cd(Some("~/내 작업/앱".into()))), "빈칸이 든 경로도 통째로 받는다");
        assert_eq!(parse_text(" /status@gjc_bot "), Some(Command::Status));
        assert_eq!(parse_text("/model"), Some(Command::Model(None)));
        assert_eq!(parse_text("/model  anthropic/claude-x "), Some(Command::Model(Some("anthropic/claude-x".into()))));
        assert_eq!(parse_text("/effort high"), Some(Command::Effort(Some("high".into()))));
        assert_eq!(parse_text("/skill ralplan 로그인 흐름을 다시 짜 줘"), Some(Command::Skill { name: "ralplan".into(), args: Some("로그인 흐름을 다시 짜 줘".into()) }));
        assert_eq!(parse_text("/skill ralplan"), Some(Command::Skill { name: "ralplan".into(), args: None }));
        assert_eq!(parse_text("/skill"), Some(Command::Skills), "이름이 없으면 고를 목록을 보여 준다");
        assert_eq!(parse_text("/resume 01a1c81d-88a4"), Some(Command::Resume(Some("01a1c81d-88a4".into()))));
        assert_eq!(parse_text("/skill:ralplan 계획"), None, "원본이 직접 푸는 프롬프트 명령은 세션에 넘긴다");
        assert_eq!(parse_text("/unknown"), None);
        assert_eq!(parse_text("그냥 글 /status"), None);
    }

    #[test]
    fn 제안은_친_글로_거른다() {
        let all: Vec<(String, String)> = (0..40).map(|i| (format!("Model {i}"), format!("prov/m{i}"))).collect();
        assert_eq!(filter_suggestions(all.clone(), "").len(), 40);
        let values: Vec<String> = filter_suggestions(all, "M3").into_iter().map(|(_, v)| v).collect();
        assert_eq!(values, ["prov/m3", "prov/m30", "prov/m31", "prov/m32", "prov/m33", "prov/m34", "prov/m35", "prov/m36", "prov/m37", "prov/m38", "prov/m39"]);
    }

    #[test]
    fn 사용량_답은_토큰과_비용을_보여_준다() {
        let out = usage(Some(&json!({"input":1234567,"output":890,"cacheRead":0,"cacheWrite":12,"premiumRequests":0,"cost":1.23456})));
        let fields: Vec<(&str, &str)> = out.fields.iter().map(|f| (f.name.as_str(), f.value.as_str())).collect();
        assert_eq!(fields, [("입력", "1,234,567 토큰"), ("출력", "890 토큰"), ("캐시 읽기", "0 토큰"), ("캐시 쓰기", "12 토큰"), ("비용", "$1.2346")]);
        let premium = usage(Some(&json!({"input":1000,"output":"많음","premiumRequests":2.5})));
        let fields: Vec<(&str, &str)> = premium.fields.iter().map(|f| (f.name.as_str(), f.value.as_str())).collect();
        assert_eq!(fields, [("입력", "1,000 토큰"), ("출력", "-"), ("캐시 읽기", "-"), ("캐시 쓰기", "-"), ("비용", "-"), ("프리미엄 요청", "2.5")], "모르는 값은 0이 아니라 -로 보인다");
        assert_eq!(usage(None).body, "세션이 사용량을 알려 주지 않았습니다.");
        assert_eq!([grouped(0), grouped(999), grouped(1000), grouped(12345678)], ["0", "999", "1,000", "12,345,678"]);
    }

    #[test]
    fn 할_일_답은_단계별로_상태를_보여_준다() {
        // 원본 0.20.0의 `todo.list` 결과 모양(실측 `appclone/bench/host-ops-original.txt`).
        let phases = [
            json!({"name":"준비","tasks":[{"content":"자료 모으기","status":"completed"},{"content":"환경 만들기","status":"in_progress","notes":["적어 둔 것"]}]}),
            json!({"name":"구현","tasks":[{"content":"코드 쓰기","status":"pending","notes":["안 보이는 글"]},{"content":"안 하기로 한 것","status":"abandoned"}]}),
            json!({"name":"빈 단계","tasks":[]}),
        ];
        let out = todos(&phases);
        assert_eq!(out.title, "할 일 1/3", "버린 일은 세지 않는다");
        assert_eq!(out.body, "**준비**\n✅ 자료 모으기\n▶️ 환경 만들기\n　└ 적어 둔 것\n**구현**\n▫️ 코드 쓰기\n✖️ 안 하기로 한 것");
        assert_eq!(out.tone, Tone::Info);
        let finished = todos(&[json!({"name":"끝","tasks":[{"content":"가","status":"completed"},{"content":"나","status":"abandoned"}]})]);
        assert_eq!((finished.title.as_str(), finished.tone), ("할 일 1/1", Tone::Good));
        assert_eq!(todos(&[]).body, "할 일 목록이 비어 있습니다.");
        assert_eq!(todos(&[json!({"name":"빈 단계","tasks":[]})]).body, "할 일 목록이 비어 있습니다.");
        // 많으면 카드 한도 안에서 자르고 몇 개가 빠졌는지 적는다.
        let many: Vec<Value> = (0..40).map(|p| json!({"name": format!("단계 {p}"), "tasks": (0..5).map(|t| json!({"content": "가".repeat(60), "status": "pending", "n": t})).collect::<Vec<_>>()})).collect();
        let clipped = todos(&many);
        assert!(clipped.body.chars().count() <= BODY_LIMIT, "{}", clipped.body.chars().count());
        let shown = clipped.body.matches("▫️").count();
        assert!(shown < 200 && clipped.body.ends_with(&format!("… 외 {}개", 200 - shown)), "{shown} {}", &clipped.body[clipped.body.len() - 30..]);
    }

    #[test]
    fn 바뀐_파일은_헝크_안의_줄만_센다() {
        // 원본 0.20.0의 `diff.list_files` 결과 모양(실측 `appclone/bench/host-ops-original.txt`).
        let items = [
            json!({"id":"src/Main.txt","path":"src/Main.txt","body":"diff --git a/src/Main.txt b/src/Main.txt\nindex 2f8de84..624aa90 100644\n--- a/src/Main.txt\n+++ b/src/Main.txt\n@@ -1,7 +1,7 @@\n 0번째 줄\n-3번째 줄\n+고친 줄\n@@ -28,3 +28,4 @@\n 29번째 줄\n+덧붙인 줄\n+-- 주석처럼 보이는 줄\n"}),
            json!({"id":"old.txt","path":"old.txt","body":"diff --git a/old.txt b/old.txt\ndeleted file mode 100644\nindex 844b1aa..0000000\n--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-지울 파일\n"}),
            json!({"id":"pic.png","path":"pic.png","body":"diff --git a/pic.png b/pic.png\nindex 1..2 100644\nBinary files a/pic.png and b/pic.png differ\n"}),
            json!({"id":"경로 없음"}),
        ];
        let all = changed_files(&items, None);
        assert_eq!(all.iter().map(|f| (f.path.as_str(), f.added, f.removed)).collect::<Vec<_>>(), [("src/Main.txt", 3, 1), ("old.txt", 0, 1), ("pic.png", 0, 0)]);
        let card = diff_summary(&all, all.len(), None);
        assert_eq!((card.title.as_str(), card.body.as_str()), ("바뀐 파일 3개 (+3 −2)", "`src/Main.txt` +3 −1\n`old.txt` +0 −1\n`pic.png` +0 −0"));
        assert_eq!(card.footer.as_deref(), Some("git이 추적하지 않는 새 파일은 나오지 않습니다"));
        // 경로의 일부로 거른다(대소문자 무시).
        let one = changed_files(&items, Some("main"));
        assert_eq!(one.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["src/Main.txt"]);
        assert_eq!(diff_summary(&one, 3, Some("main")).title, "바뀐 파일 1개 (+3 −1)");
        assert_eq!(diff_summary(&changed_files(&items, Some("없는")), 3, Some("없는")).body, "경로에 `없는`가 든 바뀐 파일이 없습니다. 바뀐 파일은 3개입니다.");
        assert_eq!(diff_summary(&[], 0, None).body, "바뀐 파일이 없습니다.");
        assert_eq!(diff_summary(&[], 0, Some("x")).body, "바뀐 파일이 없습니다.");
    }

    #[test]
    fn 바뀐_내용은_짧고_울타리를_깨지_않을_때만_글로_보낸다() {
        let file = |body: &str| Changed { path: "a".into(), added: 0, removed: 0, body: body.into() };
        let text = diff_text(&[file("diff --git a/a b/a\n@@ -1 +1 @@\n-가\n+나\n"), file(""), file("diff --git a/b b/b\n@@ -1 +0,0 @@\n-다\n")]);
        assert_eq!(text, "diff --git a/a b/a\n@@ -1 +1 @@\n-가\n+나\ndiff --git a/b b/b\n@@ -1 +0,0 @@\n-다");
        assert_eq!(diff_inline(&text).unwrap(), format!("```diff\n{text}\n```"));
        assert_eq!(diff_inline(""), None);
        assert_eq!(diff_inline("@@ -1 +1 @@\n+```rust\n"), None, "울타리 표시가 든 내용은 파일로 보낸다");
        assert!(diff_inline(&"가".repeat(DIFF_INLINE)).is_some());
        assert_eq!(diff_inline(&"가".repeat(DIFF_INLINE + 1)), None);
    }

    #[test]
    fn 이름_바꾸기_답() {
        assert_eq!(renamed("새 이름", Some(true)).body, "`새 이름`");
        assert_eq!(renamed("x", Some(false)).title, "세션 이름");
        assert_eq!(renamed("", None).body, "바꿀 이름을 적어 주세요: `/rename 새 이름`");
    }

    #[test]
    fn 상태_답은_현재_모델과_사용량을_보여_준다() {
        let models = [json!({"provider":"a","id":"x","current":false}), json!({"provider":"mock","id":"m","current":true,"currentThinkingLevel":"high","thinking":{"validLevels":["off","low","high"]}})];
        let usage = json!({"tokens":14272,"contextWindow":200000,"percent":7.136});
        let out = status("s1", "/w", &models, Some(&usage), true, false);
        let fields: Vec<(&str, &str)> = out.fields.iter().map(|f| (f.name.as_str(), f.value.as_str())).collect();
        assert_eq!(fields, [("상태", "작업 중"), ("모델", "`mock/m`"), ("추론 강도", "`high`"), ("컨텍스트", "7.1% (14272 / 200000 토큰)"), ("작업 폴더", "`/w`")]);
        assert_eq!((out.tone, out.footer.as_deref()), (Tone::Warn, Some("세션 s1")));
        assert_eq!(valid_levels(&models), ["off", "low", "high"]);
        let idle = status("s1", "/w", &[], None, false, false);
        assert_eq!((idle.fields[1].value.as_str(), idle.tone), ("`(알 수 없음)`", Tone::Good));
    }

    #[test]
    fn 쓸_수_있는_모델만_남긴다() {
        let catalog = vec![
            json!({"provider":"kilo","id":"a"}),
            json!({"provider":"oci-opencodex","id":"b"}),
            json!({"provider":"OCI-opencodex","id":"c"}),
            json!({"provider":"gajae-code","id":"codex-eco"}),
            json!({"provider":"gone","id":"d","current":true}),
        ];
        let ids = |models: Vec<Value>| models.iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids(usable_models(catalog.clone(), &["oci-opencodex".to_string()])), ["b", "codex-eco", "d"], "공급자 id는 대소문자까지 그대로 맞춘다");
        assert_eq!(ids(usable_models(catalog, &[])), ["codex-eco", "d"]);
    }

    fn catalog(per_provider: &[(&str, usize)]) -> Vec<Value> {
        per_provider.iter().flat_map(|(p, n)| (0..*n).map(move |i| json!({"provider": p, "id": format!("m{i}"), "name": format!("Model {i}"), "current": *p == "oci" && i == 1, "currentThinkingLevel": "high", "thinking": {"validLevels": ["off", "low", "high"]}}))).collect()
    }

    #[test]
    fn 모델이_적으면_바로_모델_메뉴를_단다() {
        let out = model_menu(&catalog(&[("oci", 3), ("meta", 2)]), "");
        assert_eq!((out.title.as_str(), out.body.as_str()), ("모델", "지금 `oci/m1` · 추론 강도 `high`\n\n쓸 수 있는 모델 5개"));
        assert_eq!(out.menus.len(), 1);
        assert_eq!(out.menus[0].id, "model");
        assert_eq!(out.menus[0].options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(), ["oci/m0", "oci/m1", "oci/m2", "meta/m0", "meta/m1"]);
        assert_eq!(out.menus[0].options[1].note, "지금 쓰는 모델 · Model 1");
        assert!(model_menu(&[], "").menus.is_empty(), "모델이 없으면 메뉴를 달지 않는다");
    }

    #[test]
    fn 모델이_많으면_묶음부터_고른다() {
        let mut models = catalog(&[("oci", 30), ("meta", 2)]);
        // 공급자 안에 하위 묶음이 있는 선택자: oci/sub/x0 … x39
        models.extend((0..40).map(|i| json!({"provider": "oci", "id": format!("sub/x{i}"), "name": "X"})));
        let out = model_menu(&models, "");
        assert_eq!(out.body, "지금 `oci/m1` · 추론 강도 `high`\n\n쓸 수 있는 모델 72개\n**oci/** 70개\n**meta/** 2개");
        assert_eq!(out.menus.len(), 1);
        assert_eq!(out.menus[0].id, "modelgroup");
        assert_eq!(out.menus[0].options, [MenuOption { label: "oci/".into(), value: "oci".into(), note: "모델 70개".into() }, MenuOption { label: "meta/".into(), value: "meta".into(), note: "모델 2개".into() }]);

        // 공급자 안: 하위 묶음 하나와, 더 묶이지 않는 모델 30개(메뉴 둘로 나눠 싣는다).
        let oci = model_menu(&models, "oci");
        assert_eq!(oci.title, "모델 · oci");
        assert!(oci.body.starts_with("모델 70개\n**sub/** 40개\n`m0`\n`m1`"));
        assert_eq!(oci.menus.iter().map(|m| (m.id.as_str(), m.options.len())).collect::<Vec<_>>(), [("modelgroup", 1), ("model", 25), ("model", 5)]);
        assert_eq!(oci.menus[0].options[0], MenuOption { label: "sub/".into(), value: "oci/sub".into(), note: "모델 40개".into() });
        assert_eq!((oci.menus[1].options[0].label.as_str(), oci.menus[1].options[0].value.as_str()), ("m0", "oci/m0"));

        // 묶음 안이 여전히 한도를 넘고 더 묶을 마디가 없으면 모델 메뉴를 나눠 싣는다.
        let sub = model_menu(&models, "oci/sub");
        assert_eq!(sub.menus.iter().map(|m| (m.id.as_str(), m.options.len())).collect::<Vec<_>>(), [("model", 25), ("model", 15)]);
        assert_eq!(sub.menus[1].options[14].value, "oci/sub/x39");
        assert_eq!((oci.footer.as_deref(), sub.footer.as_deref()), (Some("묶음을 고르면 그 안의 모델이 나옵니다"), None));

        let meta = model_menu(&models, "meta");
        assert_eq!((meta.body.as_str(), meta.menus.len(), meta.menus[0].options.len()), ("모델 2개", 1, 2));
        assert!(model_menu(&models, "없는곳").menus.is_empty());
        // `oc`는 `oci/…`의 앞부분이지만 묶음 이름이 아니다.
        assert!(model_menu(&models, "oc").menus.is_empty());
    }

    #[test]
    fn 메뉴에_다_못_실으면_알린다() {
        let models: Vec<Value> = (0..200).map(|i| json!({"provider": "p", "id": format!("m{i}"), "name": "M"})).collect();
        let out = model_menu(&models, "");
        // 묶음이 하나뿐이면 그 안으로 들어가야 모델이 보인다.
        assert_eq!(out.menus.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["modelgroup"]);
        let inside = model_menu(&models, "p");
        assert_eq!(inside.menus.len(), 5);
        assert_eq!(inside.footer.as_deref(), Some("75개는 메뉴에 싣지 못했습니다. /model 뒤에 이름을 적어 고르세요"));
    }

    #[test]
    fn 강도는_버튼으로_고른다() {
        let out = effort_menu(&catalog(&[("oci", 2)]));
        assert_eq!(out.body, "지금 `high`\n\n이 모델이 받는 값: `off` `low` `high`");
        assert_eq!(out.buttons.iter().map(|b| (b.id.as_str(), b.style)).collect::<Vec<_>>(), [("effort:off", Style::Plain), ("effort:low", Style::Plain), ("effort:high", Style::Primary)]);
        assert_eq!(model_changed(&catalog(&[("oci", 2)])).body, "`oci/m1` · 추론 강도 `high`");
    }

    #[test]
    fn 스킬_목록은_본문_한도_안에서_자른다() {
        let few = skills(&[json!({"name":"ralplan","description":"계획을\n세운다"})]);
        assert_eq!(few.body, "**ralplan** — 계획을 세운다\n");
        assert_eq!(few.menus[0].options, [MenuOption { label: "ralplan".into(), value: "ralplan".into(), note: "계획을 세운다".into() }]);
        let many: Vec<Value> = (0..200).map(|i| json!({"name": format!("skill{i}"), "description": "설명 ".repeat(40)})).collect();
        let out = skills(&many);
        assert!(out.body.chars().count() <= 4000);
        assert!(out.body.contains("… 외 "));
        assert_eq!(out.title, "스킬 200개");
        assert_eq!((out.menus[0].id.as_str(), out.menus[0].options.len()), ("skill", 25));
    }

    #[test]
    fn 이어하기_목록은_선택_메뉴를_단다() {
        let past = [Past { id: "01a1c81d-aaaa".into(), label: "로그인 고치기".into(), when: "11-11 10:00".into() }, Past { id: "02b2".into(), label: "문서".into(), when: "11-10 09:00".into() }];
        let out = resume_menu(&past, &["02b2".to_string()], Some("01a1c81d-aaaa"));
        assert_eq!(out.body, "`11-11 10:00` 로그인 고치기 · 지금 연결됨 — 01a1c81d\n`11-10 09:00` 문서 · 실행 중 — 02b2");
        assert_eq!(out.menus[0].id, "resume");
        assert_eq!(out.menus[0].options[1], MenuOption { label: "문서".into(), value: "02b2".into(), note: "11-10 09:00 · 실행 중".into() });
        assert!(resume_menu(&[], &[], None).menus.is_empty());
    }

    #[test]
    fn 확인_답은_실행과_취소_버튼을_단다() {
        let out = confirm("exit", "s1", "세션 끝내기", "끝낼까요?", "끝내기");
        assert_eq!((out.buttons[0].id.as_str(), out.buttons[0].style), ("exit:s1", Style::Danger));
        assert_eq!(out.buttons[1].id, "cancel");
    }
    #[test]
    fn 곁질문_답_카드() {
        let (card, more) = side_reply("지금 어디까지 했어?", "  세 번째 파일을 고치는 중입니다.\n");
        assert_eq!((card.title.as_str(), card.body.as_str(), more), ("곁질문 · 지금 어디까지 했어?", "세 번째 파일을 고치는 중입니다.", None));
        assert_eq!(card.footer.as_deref(), Some("작업을 끊지 않았고 대화 기록에 남지 않습니다"));
        let (card, more) = side_reply("q", "  ");
        assert!(card.body.contains("글로 답하지 않았습니다") && more.is_none() && card.footer.is_none(), "빈 답은 답이 없었다고 알린다");
        let long = "가".repeat(BODY_LIMIT + 1);
        let (card, more) = side_reply("q", &long);
        assert_eq!((card.body.as_str(), more.as_deref()), ("답이 길어 아래에 이어 보냅니다.", Some(long.as_str())), "카드에 다 들어가지 않는 답은 자르지 않고 글로 따로 보낸다");
        let title = side_reply(&"긴 질문 ".repeat(40), "답").0.title;
        assert!(title.chars().count() <= 100, "제목은 질문의 앞머리만 싣는다: {title}");
    }

    #[test]
    fn 목표_명령을_원본처럼_푼다() {
        assert_eq!(goal_action(None), Goal::Show);
        assert_eq!(goal_action(Some("  ")), Goal::Show);
        assert_eq!(goal_action(Some("show 덧붙인 글")), Goal::Show);
        assert_eq!(goal_action(Some("PAUSE")), Goal::Pause, "하위 명령은 대소문자를 가리지 않는다");
        assert_eq!((goal_action(Some("resume")), goal_action(Some("drop"))), (Goal::Resume, Goal::Drop));
        assert_eq!(goal_action(Some("set  README를 옮기기 ")), Goal::Set("README를 옮기기".into()));
        assert_eq!(goal_action(Some("set")), Goal::Set(String::new()), "목표 없는 set은 쓰는 법을 알려 준다");
        assert_eq!(goal_action(Some("README를 옮기기\n표도 같이")), Goal::Set("README를 옮기기\n표도 같이".into()), "하위 명령이 아니면 글 전체가 목표다");
        assert_eq!(goal_action(Some("pausing 기능 넣기")), Goal::Set("pausing 기능 넣기".into()), "첫 낱말이 통째로 같아야 하위 명령이다");
        assert_eq!(parse_text("/goal"), Some(Command::Goal(Goal::Show)));
        assert_eq!(parse_text("/goal drop"), Some(Command::Goal(Goal::Drop)));
        assert_eq!(parse_text("/goal 시험을 모두 통과시키기"), Some(Command::Goal(Goal::Set("시험을 모두 통과시키기".into()))));
        assert_eq!(filter_suggestions(goal_suggestions(), "re").into_iter().map(|(_, v)| v).collect::<Vec<_>>(), ["resume"]);
    }

    #[test]
    fn 목표_카드() {
        let state = json!({"enabled": true, "mode": "active", "goal": {"id": "g1", "objective": "README에 한 줄 더하기", "status": "active", "tokensUsed": 12345, "timeUsedSeconds": 192}});
        let card = goal_shown(&state);
        assert_eq!((card.title.as_str(), card.body.as_str()), ("목표", "README에 한 줄 더하기"));
        let fields: Vec<(&str, &str)> = card.fields.iter().map(|f| (f.name.as_str(), f.value.as_str())).collect();
        assert_eq!(fields, [("상태", "진행 중"), ("쓴 토큰", "12,345"), ("쓴 시간", "3분 12초")]);
        assert!(goal_shown(&Value::Null).body.contains("/goal <목표>"), "목표가 없으면 호스트는 null을 준다");
        let dropped = json!({"id": "g1", "objective": "README에 한 줄 더하기", "status": "dropped", "tokensUsed": 0, "timeUsedSeconds": 11});
        assert_eq!(goal_status(&dropped), Some("dropped"), "버리기의 결과는 목표 그 자체다");
        let card = goal_dropped(&dropped);
        assert_eq!((card.title.as_str(), card.fields[0].value.as_str()), ("목표를 버렸습니다", "버림"));
        assert_eq!(goal_dropped(&Value::Null).body, "버릴 목표가 없습니다.");
        assert_eq!(goal_paused(&Value::Null).body, "멈출 목표가 없습니다.");
        let paused = json!({"enabled": false, "mode": "active", "goal": {"objective": "o", "status": "paused"}});
        let card = goal_paused(&paused);
        assert_eq!((card.title.as_str(), card.fields[0].value.as_str(), card.fields[1].value.as_str()), ("목표를 멈췄습니다", "멈춤", "-"), "수가 없는 값은 0으로 치지 않는다");
        assert!(goal_started(&GoalStart::Exists(paused)).body.contains("/goal resume"));
        let exists = goal_started(&GoalStart::Exists(state.clone()));
        assert!(exists.body.contains("/goal drop") && exists.fields[0].value == "README에 한 줄 더하기");
        assert_eq!(goal_started(&GoalStart::Started { resumed: false, state: state.clone() }).title, "목표를 정했습니다");
        assert_eq!(goal_started(&GoalStart::Started { resumed: true, state }).title, "목표를 이어서 합니다");
        assert!(goal_started(&GoalStart::NothingPaused).body.contains("이을 목표가 없습니다"));
        assert_eq!(goal_started(&GoalStart::Failed("busy: x".into())).body, "busy: x");
        let paused = json!({"enabled": false, "mode": "active", "goal": {"objective": "o", "status": "paused"}});
        let stalled = goal_stalled(&paused, 3).expect("멈춘 목표가 있다");
        assert_eq!(stalled.title, "목표를 멈췄습니다");
        assert!(stalled.footer.as_deref().is_some_and(|f| f.contains("3번") && f.contains("/goal resume")));
        assert!(goal_stalled(&Value::Null, 3).is_none(), "멈출 목표가 없었으면 알리지 않는다");
        assert_eq!(goal_settled(&paused).title, "목표가 멈춰 있습니다");
        assert_eq!(goal_settled(&json!({"enabled": true, "goal": {"objective": "o", "status": "active"}})).title, "목표가 아직 남아 있습니다");
        assert_eq!(goal_settled(&Value::Null).title, "목표가 끝났습니다");
    }

    #[test]
    fn 곁질문_거절_카드() {
        assert!(side_refused(Some("busy"), "busy: A /btw question is already running. Wait for it to finish.").body.contains("앞선 곁질문의 답을 기다리는 중"));
        assert!(side_refused(Some("unavailable"), "unavailable: btw.ask is unavailable without an installed session seam.").body.contains("곁질문을 받지 않습니다"));
        assert_eq!(side_refused(None, "세션이 600초 안에 답하지 않았습니다").body, "세션이 600초 안에 답하지 않았습니다");
        assert!(side_usage(false).body.contains("/btw") && side_usage(true).body.contains("16 KiB"));
    }

    #[test]
    fn 뒤에서_도는_작업을_보여_준다() {
        // 원본 0.20.0의 `runtime.jobs.list` 결과 모양(실측 `appclone/bench/host-ops2-original.txt`).
        let snapshot = json!({"running":[{"id":"bg_2","type":"task","status":"running","label":"조사 `둘`","startTime":1_000_000}],
            "recent":[{"id":"bg_1","type":"bash","status":"completed","label":"echo probe-out","startTime":900_000,"endTime":961_000},
                      {"id":"bg_0","type":"bash","status":"failed","label":"false","startTime":"언제"}],
            "delivery":{"queued":0,"delivering":false,"pendingJobIds":[],"deadLettered":0}});
        let out = jobs(Some(&snapshot), 1_075_000);
        assert_eq!(out.title, "뒤에서 도는 작업: 1개");
        assert_eq!(out.body, "**돌고 있는 것 1개**\n`bg_2` task · 돌고 있음 · 1분 15초\n`조사 '둘'`\n**최근에 끝난 것**\n`bg_1` bash · 끝남 · 1분 1초\n`echo probe-out`\n`bg_0` bash · 실패\n`false`");
        assert_eq!(jobs(Some(&json!({"running":[],"recent":[]})), 0).body, "아직 뒤에서 돌린 작업이 없습니다.");
        assert_eq!(jobs(Some(&Value::Null), 0).body, "이 세션에서는 뒤에서 도는 작업을 쓸 수 없습니다.");
        assert_eq!(jobs(None, 0).body, "이 세션에서는 뒤에서 도는 작업을 쓸 수 없습니다.");
        let many: Vec<Value> = (0..40).map(|i| json!({"id": format!("bg_{i}"), "type":"bash", "status":"running", "label":"가".repeat(300), "startTime": 0})).collect();
        let crowded = jobs(Some(&json!({"running": many, "recent": []})), 5_000);
        assert!(crowded.title == "뒤에서 도는 작업: 40개" && crowded.body.chars().count() <= BODY_LIMIT, "{}", crowded.body.chars().count());
    }

    #[test]
    fn 내보낸_파일은_원본이_짓는_이름일_때만_받는다() {
        let id = "01a1cbaf-7f5d-7164-8366-f1e1775861b0";
        let name = "gjc-session-2026-11-11T17-37-18-685Z_01a1cbaf-7f5d-7164-8366-f1e1775861b0.html";
        assert_eq!(export_name(name, id), Some(name));
        assert_eq!(export_name(&format!("/work/dir/{name}"), id), Some(name), "절대 경로로 와도 이름만 쓴다");
        for bad in ["../../etc/passwd", "gjc-session-x_다른세션.html", "gjc-session-_01a1cbaf-7f5d-7164-8366-f1e1775861b0.html", "gjc-session-a b_01a1cbaf-7f5d-7164-8366-f1e1775861b0.html", "notes.html", ""] {
            assert_eq!(export_name(bad, id), None, "{bad}");
        }
        assert_eq!(export_name(name, ""), None);
        assert_eq!((size_text(812).as_str(), size_text(193_952).as_str(), size_text(3_400_000).as_str()), ("812 B", "189.4 KiB", "3.2 MiB"));
        assert!(exported(name, 193_952).body.contains("189.4 KiB") && last(true).body.contains("아래에") && last(false).body.contains("아직 답이 없습니다"));
    }
}
