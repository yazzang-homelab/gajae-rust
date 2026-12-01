//! 계획 모드(`/plan`): 세션 파일에서 승인 대기를 알아보고, 검토 카드와 승인 글을 만든다.
//!
//! 실측(`appclone/bench/host-plan-original.txt`, 0.20.0):
//!
//! - `mode.plan.set {"on":true}`로 켜면 모델은 계획 파일(`local://PLAN.md`)을 쓰고 `resolve` 도구로 승인을 구한다.
//!   그때 원본은 턴을 끊고(`agent_end`의 끝난 모양이 `stopped`·`cancelled`·`client_cancel`이다) 터미널에 검토 창을 띄운다
//!   (원본 `modes/controllers/plan-mode-controller.ts:295-345`).
//! - 그 검토 창은 세션 호스트에 보이지 않는다. 질문 조회(`ask.requests.list`)·게이트 조회(`workflow.gates.list`)·권한 조회에 없고
//!   이벤트도 없다. `workflow.plan_approve`는 TUI 세션에 설치돼 있지 않다(`operation_not_session_owned`).
//! - 단서는 세션 파일에만 있다: 마지막 메시지가 `resolve` 도구의 결과이고 `details.sourceToolName`이 `plan_approval`이다.
//!   계획 모드를 켜고 끈 것은 `mode_change` 항목(`plan`·`plan_paused`·`none`)으로 남는다.
//! - 검토 창이 떠 있어도 세션은 글을 받아 턴을 돌린다. `mode.plan.set {"on":false}`로 끄면 계획 모드는 꺼지지만 검토 창은 터미널에 남는다.
//!
//! 그래서 승인은 흉내 낸다: 계획 모드를 끄고(`mode.plan.set`), 원본이 승인 뒤 모델에 넣는 글
//! (원본 `prompts/system/plan-mode-approved.md`)을 보통 글로 넣는다.
//!
//! # 원본과 다른 점
//!
//! - 원본의 세 승인(실행·문맥 줄이고 실행·문맥 유지) 가운데 "문맥 유지"에 해당하는 것만 한다. 대화를 비우거나 요약하지 않는다.
//! - 계획 파일을 제목 붙은 이름으로 옮기지 않는다(원본 `#finalizeApprovedPlan`). 승인 글은 쓰던 파일(`local://PLAN.md`)을 가리킨다.
//!   세션에 "따르는 계획"으로 등록하지도 않아서(`setPlanReferencePath`), 나중에 대화를 요약하면 계획이 따로 보존되지 않는다.
//! - 승인 글이 개발자 메시지가 아니라 사용자 글로 들어간다. `todo_write` 안내 줄은 넣지 않는다(세션의 도구 목록을 보지 않는다).
//! - 터미널의 검토 창은 호스트 조작으로 닫을 수 없어, 세션이 tmux 창에서 돌 때 그 창에 Esc를 보내 닫는다([`crate::launch::dismiss_review`]).
//!   창이 떠 있는 동안에는 다음 계획이 승인을 구하지 못하고(원본의 화면 이벤트 처리가 그 창에서 멈춰 있다) 턴이 끊기지도 않는다.
//!   tmux 밖에서 도는 세션이면 닫지 못하고 그렇게 알린다. 닫지 못한 창에서 나중에 승인하면 실행 글이 한 번 더 들어간다.
//! - 계획 파일은 `<임시 폴더>/gjc-local/<세션 id>/` 아래에서 읽는다(원본 `internal-urls/local-protocol.ts:793-794`).
//!   세션이 다른 곳을 쓰게 돼 있으면 읽지 못하고, 그때는 승인하지 않고 알린다.
//!
//! 미구현: 검토하며 줄마다 붙이는 의견과 메모(원본 `serializePlanReviewComments`). 고칠 점은 글로 보낸다(원본의 "Refine plan"과 같이 계획 모드가 켜진 채 턴이 돈다).

use crate::card::{Card, Style, Tone};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

/// 버튼 id의 머리. `plan:go:<계획 지문>`(승인)과 `plan:off`(계획 모드 끄기).
pub const ACTION: &str = "plan";

/// 승인을 기다리는 계획.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    /// 계획 파일(`local://PLAN.md`).
    pub file: String,
    /// 모델이 붙인 제목.
    pub title: String,
}

/// 세션 파일에 남은 계획 모드의 상태.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct State {
    /// 계획 모드가 켜져 있는지(마지막 `mode_change`가 `plan`).
    pub on: bool,
    pub waiting: Option<Waiting>,
}

/// 세션에서 읽어 낸 것.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// 승인을 기다리는 계획이 없다.
    Idle(State),
    Waiting(Review),
    /// 승인을 기다리는 계획이 있지만 그 글을 읽지 못했다.
    Unreadable(String),
}

/// 세션 파일을 찾아 상태를 읽고, 승인을 기다리는 계획이 있으면 그 글도 읽는다.
pub fn read(paths: Option<&gjc_session::Paths>, cwd: &Path, temp: &Path, session_id: &str) -> Result<Found, String> {
    let paths = paths.ok_or("세션 파일의 위치를 모릅니다")?;
    // 다른 폴더로 옮겨진 세션의 파일도 찾는다([`crate::outgoing::session_file`]).
    let file = crate::outgoing::session_file(paths, cwd, session_id).ok_or("이 세션의 파일을 찾지 못했습니다")?;
    let state = read_state(&file)?;
    Ok(match read_review(&state, temp, session_id) {
        Ok(Some(review)) => Found::Waiting(review),
        Ok(None) => Found::Idle(state),
        Err(e) => Found::Unreadable(e),
    })
}

/// 읽어 온 계획: 승인을 기다리는 것과 그 파일의 글.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub waiting: Waiting,
    pub content: String,
}

impl Review {
    /// 계획 글의 지문. 카드를 올린 뒤 계획이 바뀌었으면 옛 카드의 버튼으로 승인하지 못하게 한다.
    pub fn token(&self) -> String {
        // FNV-1a 64비트. 같은 글인지만 가리면 된다.
        let hash = self.content.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3));
        format!("{hash:016x}")
    }
}

/// `mode_change` 항목의 모드.
fn mode_of(line: &str) -> Option<String> {
    let entry: Value = serde_json::from_str(line).ok()?;
    Some(entry.get("mode").and_then(Value::as_str).unwrap_or_default().to_string())
}

/// 메시지 항목이 계획 승인을 구한 `resolve` 결과면 그 계획.
fn waiting_of(line: &str) -> Option<Waiting> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let message = entry.get("message")?;
    let details = message.get("details")?;
    let asked = message.get("role").and_then(Value::as_str) == Some("toolResult")
        && message.get("toolName").and_then(Value::as_str) == Some("resolve")
        && message.get("isError").and_then(Value::as_bool) != Some(true)
        && details.get("sourceToolName").and_then(Value::as_str) == Some("plan_approval");
    let found = details.get("sourceResultDetails").filter(|_| asked)?;
    let text = |key: &str| found.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    (found.get("planExists").and_then(Value::as_bool) == Some(true)).then(|| Waiting { file: text("planFilePath"), title: text("title") })
}

/// 세션 파일의 줄을 차례로 받아 상태를 정한다. 마지막 메시지가 승인을 구한 것이고 그 뒤로 모드가 바뀌지 않았으면 승인 대기다.
///
/// 원본은 항목마다 `{"type":"…",`로 시작하는 한 줄을 쓴다(실측). 큰 메시지 줄을 모두 풀지 않도록 줄 머리로 종류를 가리고,
/// 모드 항목과 마지막 메시지만 푼다.
#[derive(Default)]
struct Scan {
    on: bool,
    last_message: Option<String>,
}

impl Scan {
    fn feed(&mut self, line: String) {
        if line.starts_with(r#"{"type":"mode_change""#) {
            if let Some(mode) = mode_of(&line) {
                self.on = mode == "plan";
                self.last_message = None;
            }
        } else if line.starts_with(r#"{"type":"message""#) {
            self.last_message = Some(line);
        }
    }

    fn finish(self) -> State {
        State { on: self.on, waiting: self.last_message.as_deref().and_then(waiting_of).filter(|_| self.on) }
    }
}

/// 세션 파일을 읽어 상태를 정한다.
pub fn read_state(session_file: &Path) -> Result<State, String> {
    let file = std::fs::File::open(session_file).map_err(|e| format!("세션 파일을 열지 못했습니다: {e}"))?;
    let mut scan = Scan::default();
    for line in BufReader::new(file).lines() {
        scan.feed(line.map_err(|e| format!("세션 파일을 읽지 못했습니다: {e}"))?);
    }
    Ok(scan.finish())
}

/// 계획 파일의 실제 경로. `local://` 아래의 평범한 상대 경로만 받는다.
pub fn plan_path(temp: &Path, session_id: &str, file: &str) -> Option<PathBuf> {
    let relative = Path::new(file.strip_prefix("local://")?);
    let plain = !relative.as_os_str().is_empty() && relative.components().all(|part| matches!(part, Component::Normal(_)));
    let id_ok = !session_id.is_empty() && session_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    (plain && id_ok).then(|| temp.join("gjc-local").join(session_id).join(relative))
}

/// 승인을 기다리는 계획과 그 글을 읽는다. 기다리는 것이 없으면 `Ok(None)`.
pub fn read_review(state: &State, temp: &Path, session_id: &str) -> Result<Option<Review>, String> {
    let Some(waiting) = state.waiting.clone() else { return Ok(None) };
    let path = plan_path(temp, session_id, &waiting.file).ok_or_else(|| format!("계획 파일의 위치를 알 수 없습니다: {}", waiting.file))?;
    let content = std::fs::read_to_string(&path).map_err(|e| format!("계획 파일을 읽지 못했습니다({}): {e}", path.display()))?;
    Ok(Some(Review { waiting, content }))
}

fn titled(review: &Review) -> String {
    if review.waiting.title.is_empty() { "계획 검토".to_string() } else { format!("계획 검토 · {}", review.waiting.title.replace(['`', '*'], "")) }
}

/// 승인을 구하는 카드. 계획 글은 이 카드 앞에 보통 글로 보낸다. `trouble`은 터미널의 검토 창을 닫지 못한 까닭이다.
pub fn review_card(review: &Review, trouble: Option<&str>) -> Card {
    let ask = "위 계획대로 진행할지 정합니다. 승인하면 계획 모드를 끄고 계획대로 실행합니다(대화는 그대로 둡니다).";
    Card::new(&titled(review), &trouble.map_or_else(|| ask.to_string(), |why| format!("{ask}\n{}", left_open(why))), Tone::Warn)
        .button(&format!("{ACTION}:go:{}", review.token()), "승인하고 실행", Style::Go)
        .button(&format!("{ACTION}:off"), "계획 모드 끄기", Style::Plain)
        .footer("고치려면 고칠 점을 글로 보내세요")
}

/// 끝난 검토의 카드(버튼 없음).
pub fn closed(title: &str, outcome: &str, tone: Tone) -> Card {
    Card::new(title, outcome, tone)
}

/// 터미널의 검토 창을 닫지 못했을 때 덧붙이는 글. 그 창이 떠 있는 동안에는 다음 계획이 승인을 구하지 못한다.
pub fn left_open(why: &str) -> String {
    format!("터미널의 검토 창을 닫지 못했습니다({why}). 터미널에서 Esc로 닫기 전에는 이 세션의 다음 계획이 여기에 오지 않습니다.")
}

pub fn approved(review: &Review, trouble: Option<&str>) -> Card {
    let done = "승인했습니다. 계획대로 실행합니다.";
    closed(&titled(review), &trouble.map_or_else(|| done.to_string(), |why| format!("{done}\n{}", left_open(why))), Tone::Good)
}

/// 지금 상태를 보여 주는 카드(승인을 기다리는 계획이 없을 때).
pub fn status(on: bool) -> Card {
    if on {
        Card::new("계획 모드: 켜짐", "세션은 읽기만 하며 계획을 세웁니다. 계획이 서면 이 창에서 승인을 구합니다.\n끄려면 `/plan off`.", Tone::Info)
    } else {
        Card::new("계획 모드: 꺼짐", "켜려면 `/plan on`.", Tone::Muted)
    }
}

pub fn usage() -> Card {
    Card::new("계획 모드", "`/plan on`으로 켜고 `/plan off`로 끕니다. 비우면 지금 상태를 보여 줍니다.", Tone::Muted)
}

/// `mode.plan.set {"on":true}`의 결과로 만든 카드. 켜지지 않았으면(설정에서 막았을 때 등) 그렇게 알린다.
pub fn turned_on(result: &Value) -> Card {
    if result.get("enabled").and_then(Value::as_bool) == Some(true) {
        Card::new("계획 모드를 켰습니다", "이제 할 일을 글로 보내면 세션이 읽기만 하며 계획을 세우고, 계획이 서면 이 창에서 승인을 구합니다.", Tone::Good).footer("끄려면 /plan off")
    } else {
        Card::new("계획 모드", "계획 모드가 켜지지 않았습니다. 세션 설정(`plan.enabled`)에서 꺼 두었을 수 있습니다.", Tone::Bad)
    }
}

pub fn turned_off(trouble: Option<&str>) -> Card {
    let done = "세션은 다시 바로 일합니다.";
    Card::new("계획 모드를 껐습니다", &trouble.map_or_else(|| done.to_string(), |why| format!("{done}\n{}", left_open(why))), Tone::Good)
}

/// 승인 뒤 세션에 넣는 글. 원본 `prompts/system/plan-mode-approved.md`에서 문맥을 유지한 경우의 글이다.
pub fn approved_text(review: &Review) -> String {
    let file = &review.waiting.file;
    format!(
        "<critical>\nPlan approved. You MUST execute it now.\n</critical>\n\nFinalized plan artifact: `{file}`\n\
         Context preserved. Use conversation history when useful; the finalized plan is the source of truth if it conflicts with earlier exploration.\n\n\
         ## Plan\n\n{}\n\n<instruction>\nYou MUST execute this plan step by step from `{file}`. You have full tool access.\n\
         You MUST verify each step before proceeding to the next.\n</instruction>\n\n<critical>\nYou MUST keep going until complete. This matters.\n</critical>",
        review.content
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 실측한 메시지 모양(`appclone/bench/host-plan-original.txt`의 "세션 파일 끝").
    fn asked_message() -> Value {
        json!({"role": "toolResult", "toolName": "resolve", "isError": false, "content": [{"type": "text", "text": "Plan ready for approval."}],
            "details": {"action": "apply", "reason": "The plan is ready for approval.", "sourceToolName": "plan_approval", "label": "Plan ready for approval", "extra": {"title": "probe-plan"},
                "sourceResultDetails": {"planFilePath": "local://PLAN.md", "finalPlanFilePath": "local://probe-plan.md", "title": "probe-plan", "planExists": true}}})
    }

    /// 원본이 쓰는 대로 `type`으로 시작하는 한 줄.
    fn entry(kind: &str, rest: &Value) -> String {
        let rest = rest.to_string();
        format!(r#"{{"type":"{kind}","id":"e1",{}"#, rest.trim_start_matches('{'))
    }

    fn asked() -> String {
        entry("message", &json!({"message": asked_message()}))
    }

    fn mode(mode: &str) -> String {
        entry("mode_change", &json!({"mode": mode, "data": {"planFilePath": "local://PLAN.md"}}))
    }

    fn message(role: &str) -> String {
        entry("message", &json!({"message": {"role": role, "content": [{"type": "text", "text": r#"{"type":"mode_change","mode":"none"}이라는 글이 들어 있어도 줄 머리로만 본다"#}]}}))
    }

    fn state(lines: &[String]) -> State {
        let mut scan = Scan::default();
        lines.iter().cloned().for_each(|line| scan.feed(line));
        scan.finish()
    }

    #[test]
    fn 세션_파일에서_승인_대기를_알아본다() {
        let waiting = Some(Waiting { file: "local://PLAN.md".into(), title: "probe-plan".into() });
        assert_eq!(state(&[]), State::default());
        assert_eq!(state(&[mode("plan"), message("user")]), State { on: true, waiting: None });
        assert_eq!(state(&[mode("plan"), message("user"), message("assistant"), asked()]), State { on: true, waiting: waiting.clone() });
        // 다른 종류의 항목(붙임 글 등)이 뒤에 와도 마지막 메시지로 본다.
        let custom = entry("custom_message", &json!({"customType": "plan-mode-context", "content": "…"}));
        assert_eq!(state(&[mode("plan"), asked(), custom]).waiting, waiting);
        // 고칠 점을 보냈거나(새 글), 계획 모드를 껐거나, 터미널에서 승인했으면(모드가 바뀐다) 더 기다리지 않는다.
        assert_eq!(state(&[mode("plan"), asked(), message("user")]), State { on: true, waiting: None });
        assert_eq!(state(&[mode("plan"), asked(), mode("none")]), State::default());
        assert_eq!(state(&[mode("plan"), asked(), mode("plan_paused")]), State::default());
        // 다시 켠 뒤에는 앞선 계획을 기다리지 않는다.
        assert_eq!(state(&[mode("plan"), asked(), mode("none"), mode("plan")]), State { on: true, waiting: None });
    }

    #[test]
    fn 승인을_구한_결과만_대기로_본다() {
        let altered = |change: &dyn Fn(&mut Value)| {
            let mut message = asked_message();
            change(&mut message);
            state(&[mode("plan"), entry("message", &json!({"message": message}))]).waiting
        };
        assert!(altered(&|_| {}).is_some());
        assert!(altered(&|m| m["isError"] = json!(true)).is_none(), "실패한 호출");
        assert!(altered(&|m| m["details"]["sourceToolName"] = json!("ast_edit")).is_none(), "다른 일의 resolve");
        assert!(altered(&|m| m["toolName"] = json!("write")).is_none());
        assert!(altered(&|m| m["details"]["sourceResultDetails"]["planExists"] = json!(false)).is_none(), "계획 파일이 없다");
    }

    #[test]
    fn 세션_파일을_읽어_상태를_정한다() {
        let path = std::env::temp_dir().join(format!("gjc-bridge-plan-state-{}.jsonl", std::process::id()));
        assert!(read_state(&path).is_err(), "없는 파일을 꺼짐으로 바꾸지 않는다");
        std::fs::write(&path, [mode("plan"), message("user"), asked()].join("\n") + "\n").unwrap();
        assert_eq!(read_state(&path).map(|s| (s.on, s.waiting.map(|w| w.title))), Ok((true, Some("probe-plan".to_string()))));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn 계획_파일은_세션의_임시_폴더_아래에서만_찾는다() {
        let temp = Path::new("/tmp");
        assert_eq!(plan_path(temp, "01a1-x", "local://PLAN.md"), Some(PathBuf::from("/tmp/gjc-local/01a1-x/PLAN.md")));
        assert_eq!(plan_path(temp, "01a1-x", "local://plans/a.md"), Some(PathBuf::from("/tmp/gjc-local/01a1-x/plans/a.md")));
        for bad in ["PLAN.md", "local://", "local://../x.md", "local:///etc/passwd", "local://a/../../b"] {
            assert_eq!(plan_path(temp, "01a1-x", bad), None, "{bad}");
        }
        assert_eq!(plan_path(temp, "../x", "local://PLAN.md"), None);
    }

    #[test]
    fn 계획을_읽어_카드와_승인_글을_만든다() {
        let temp = std::env::temp_dir().join(format!("gjc-bridge-plan-{}", std::process::id()));
        let dir = temp.join("gjc-local").join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        let on = State { on: true, waiting: Some(Waiting { file: "local://PLAN.md".into(), title: "probe-plan".into() }) };
        assert!(read_review(&on, &temp, "s1").is_err(), "계획 파일이 없으면 알린다");
        std::fs::write(dir.join("PLAN.md"), "# 계획\n\n1. 첫 단계\n").unwrap();
        assert_eq!(read_review(&State { on: true, waiting: None }, &temp, "s1"), Ok(None));
        let review = read_review(&on, &temp, "s1").unwrap().unwrap();
        assert_eq!(review.content, "# 계획\n\n1. 첫 단계\n");

        let card = review_card(&review, None);
        assert!(review_card(&review, Some("tmux 창이 아님")).body.contains("터미널의 검토 창을 닫지 못했습니다(tmux 창이 아님)"));
        let ids: Vec<&str> = card.buttons.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(card.title, "계획 검토 · probe-plan");
        assert_eq!(ids, [format!("plan:go:{}", review.token()).as_str(), "plan:off"]);
        assert!(ids.iter().all(|id| id.len() <= 64));
        let changed = Review { content: "# 계획\n\n1. 다른 단계\n".into(), ..review.clone() };
        assert_ne!(review.token(), changed.token(), "계획이 바뀌면 지문이 바뀐다");

        let text = approved_text(&review);
        assert!(text.starts_with("<critical>\nPlan approved. You MUST execute it now.\n</critical>\n\nFinalized plan artifact: `local://PLAN.md`\nContext preserved."), "{text}");
        assert!(text.contains("## Plan\n\n# 계획\n\n1. 첫 단계\n\n\n<instruction>\nYou MUST execute this plan step by step from `local://PLAN.md`."), "{text}");
        assert!(text.ends_with("<critical>\nYou MUST keep going until complete. This matters.\n</critical>"));
        assert!(approved(&review, None).buttons.is_empty() && !approved(&review, None).body.contains("닫지 못했습니다"));
        assert!(approved(&review, Some("까닭")).body.contains("닫지 못했습니다(까닭)"));
        std::fs::remove_dir_all(&temp).unwrap();
    }

    #[test]
    fn 켜지지_않았으면_그렇게_알린다() {
        assert_eq!(turned_on(&json!({"enabled": true, "planFilePath": "local://PLAN.md", "workflow": "parallel", "reentry": false})).title, "계획 모드를 켰습니다");
        assert_eq!(turned_on(&Value::Null).title, "계획 모드");
        assert_eq!((status(true).title.as_str(), status(false).title.as_str()), ("계획 모드: 켜짐", "계획 모드: 꺼짐"));
    }
}
