//! 스트림 없이 턴의 답을 얻기([`crate::engine::Feed::Ring`]).
//!
//! 턴이 끝났다는 링 이벤트(`agent_end`)에는 답의 글이 없다(실측 `appclone/bench/host-frames-by-capability.txt`).
//! 그래서 그 이벤트를 받은 뒤 세션 호스트에 그 턴의 결과를 물어본다.
//!
//! 1. `turn.result`(`commandId` + `turnId`): 턴의 마지막 assistant 글과 끝난 모양. 글은 16 KiB까지만 온다
//!    (원본 `sdk/turn-result.ts:3`, `sdk/host/session-runtime.ts:3165-3196`).
//! 2. 글이 잘렸으면 `session.last_assistant`로 전체를 받는다(원본 `sdk/host/session-runtime.ts:2380-2392`).
//! 3. 실패한 턴의 오류 문구는 조회로는 뭉뚱그린 한 줄만 온다(`Agent run failed after execution started.`).
//!    프로바이더가 준 원래 문구는 세션 파일의 마지막 assistant 메시지(`errorMessage`)에서 읽는다. 못 읽으면 조회가 준 것을 쓴다.
//!
//! 스트림을 받을 때와 다른 점:
//!
//! - 턴마다 마지막 assistant 글 하나만 얻는다. 답이 나오는 도중에 넣은 글 때문에 턴이 이어지면 앞의 답은 얻지 못한다.
//! - 호스트가 결과를 기록하지 않는 턴(터미널에서 시작한 턴, `retry.last`)은 `session.last_assistant`만으로 답을 얻는다.
//!   그 턴이 글 없이 끝났으면 앞선 턴의 글이 나온다.

use crate::host::{Host, HostError};
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

/// 결과가 아직 기록되지 않았을 때 다시 물어보는 횟수.
const POLLS: usize = 20;
/// 세션 파일 끝에서 오류 문구를 찾을 때 읽는 양.
const TAIL_BYTES: u64 = 256 * 1024;
/// 잘린 글과 전체 글이 같은 메시지인지 견줄 앞머리 길이(글자 수).
const SAME_HEAD: usize = 200;

/// `agent_end` 이벤트가 알려 준 끝난 턴.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ended {
    /// 세션 호스트가 붙인 턴 식별자. SDK로 넣은 턴에만 있다.
    pub ids: Option<(String, String)>,
    /// 끝난 모양(`stopped`, `failed`). 이벤트에 없으면 `None`.
    pub kind: Option<String>,
    /// `stopped`의 까닭(`end_turn`, `cancelled` 등).
    pub reason: Option<String>,
    /// `failed`의 오류 `(코드, 문구, 프로바이더 코드)`.
    pub failure: Option<(String, String, Option<String>)>,
}

impl Ended {
    pub fn from_frame(frame: &Value) -> Ended {
        let payload = frame.get("payload");
        let text = |value: Option<&Value>, key: &str| value.and_then(|v| v.get(key)).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let outcome = payload.and_then(|p| p.get("outcome"));
        let kind = text(outcome, "kind");
        let failure = if kind.as_deref() == Some("failed") {
            Some((text(outcome, "code").unwrap_or_default(), text(outcome, "message").unwrap_or_default(), text(outcome, "providerCode")))
        } else {
            None
        };
        Ended { ids: text(payload, "commandId").zip(text(payload, "turnId")), kind, reason: text(outcome, "reason"), failure }
    }
}

/// 답을 얻어 오는 곳. 시험에서는 가짜로 바꾼다.
pub trait Source {
    /// `turn.result`. 이 조회를 모르는 호스트면 `Ok(None)`.
    fn result(&self, kind: &str, command_id: &str, turn_id: &str) -> Result<Option<Value>, HostError>;
    /// `session.last_assistant`.
    fn last_assistant(&self) -> Result<Option<String>, HostError>;
    /// 세션 파일에 남은, 마지막 assistant 메시지의 오류 문구.
    fn error_detail(&self) -> Option<String>;
}

/// 실제 세션 호스트와 세션 파일.
pub struct Live {
    pub host: Host,
    pub paths: Option<gjc_session::Paths>,
}

impl Source for Live {
    fn result(&self, kind: &str, command_id: &str, turn_id: &str) -> Result<Option<Value>, HostError> {
        match self.host.lookup("turn.result", json!({"kind": kind, "commandId": command_id, "turnId": turn_id})) {
            Ok(v) => Ok(Some(v)),
            Err(HostError::Rejected { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn last_assistant(&self) -> Result<Option<String>, HostError> {
        match self.host.query("session.last_assistant") {
            Ok(items) => Ok(items.first().and_then(Value::as_str).map(str::to_string)),
            Err(HostError::Rejected { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn error_detail(&self) -> Option<String> {
        let paths = self.paths.as_ref()?;
        let info = gjc_session::session::list(paths, &self.host.cwd).into_iter().find(|s| s.id == self.host.session_id)?;
        last_error_in(&info.path)
    }
}

/// 세션 파일 끝부분에서 마지막 assistant 메시지를 찾아 그 오류 문구를 돌려준다. 그 메시지가 오류로 끝나지 않았으면 `None`.
pub fn last_error_in(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let start = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let tail = String::from_utf8_lossy(&bytes);
    // 가운데에서 읽기 시작했으면 첫 줄은 잘린 줄이다. JSON으로 읽히지 않아 저절로 건너뛴다.
    for line in tail.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
        let Some(message) = entry.get("message").filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant")) else { continue };
        return message.get("errorMessage").and_then(Value::as_str).map(str::trim).filter(|e| !e.is_empty()).map(str::to_string);
    }
    None
}

/// 호스트가 기록한 이 턴의 결과. 아직 도는 중으로 나오면 `pause`만큼 쉬고 다시 묻는다. 기록이 없으면 `None`.
fn settled(source: &impl Source, command_id: &str, turn_id: &str, pause: Duration) -> Result<Option<Value>, HostError> {
    for _ in 0..POLLS {
        let mut pending = false;
        // 스킬로 시작한 턴은 `skill`로 물어야 나온다.
        for kind in ["prompt", "skill"] {
            let Some(record) = source.result(kind, command_id, turn_id)? else { return Ok(None) };
            match record.get("status").and_then(Value::as_str) {
                Some("terminal_ok" | "failed") => return Ok(Some(record)),
                Some("accepted" | "in_flight") => {
                    pending = true;
                    break;
                }
                _ => {}
            }
        }
        if !pending {
            return Ok(None);
        }
        std::thread::sleep(pause);
    }
    Ok(None)
}

fn head(text: &str) -> String {
    text.chars().take(SAME_HEAD).collect()
}

/// 16 KiB에서 잘린 글의 전체. 전체를 못 받았거나 다른 메시지가 나왔으면 잘린 글에 안내를 붙인다.
fn whole(source: &impl Source, cut: &str) -> Result<String, HostError> {
    let full = source.last_assistant()?.map(|t| t.trim().to_string()).filter(|t| head(t) == head(cut) && t.len() >= cut.len());
    Ok(full.unwrap_or_else(|| format!("{cut}\n\n(답이 길어 뒷부분이 잘렸습니다. 터미널에서 확인하세요.)")))
}

/// 끝난 턴에 대해 채팅 창에 보낼 글. 보낼 것이 없으면 `None`.
/// 오류로 끝났으면 스트림을 받을 때와 같이 `오류: …`를 덧붙인다([`crate::text::assistant_text`]).
pub fn fetch(source: &impl Source, ended: &Ended, pause: Duration) -> Result<Option<String>, HostError> {
    let record = match &ended.ids {
        Some((command_id, turn_id)) => settled(source, command_id, turn_id, pause)?,
        None => None,
    };
    let content = record.as_ref().and_then(|r| r.get("content"));
    let text = content.and_then(|c| c.get("text")).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let truncated = content.and_then(|c| c.get("truncated")).and_then(Value::as_bool) == Some(true);
    let failed = match &record {
        Some(r) => r.get("status").and_then(Value::as_str) == Some("failed"),
        None => ended.kind.as_deref() == Some("failed"),
    };
    let mut out = match text {
        Some(cut) if truncated => whole(source, cut)?,
        Some(text) => text.to_string(),
        // 호스트가 결과를 기록하지 않는 턴: 멈춘 턴(`cancelled`)과 실패한 턴은 글 없이 끝났을 수 있어 묻지 않는다.
        None if record.is_none() && !failed && ended.reason.as_deref() != Some("cancelled") => source.last_assistant()?.map(|t| t.trim().to_string()).unwrap_or_default(),
        None => String::new(),
    };
    if failed {
        let stated = || {
            let from_record = record.as_ref().and_then(|r| r.get("error")).map(|e| {
                let field = |key: &str| e.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                (field("code"), field("message"), record.as_ref().and_then(|r| r.pointer("/outcome/providerCode")).and_then(Value::as_str).map(str::to_string))
            });
            let (code, message, provider) = from_record.or_else(|| ended.failure.clone()).unwrap_or_default();
            let tags: Vec<String> = [Some(code), provider].into_iter().flatten().filter(|t| !t.is_empty()).collect();
            let message = if message.is_empty() { "턴이 실패했습니다.".to_string() } else { message };
            if tags.is_empty() { message } else { format!("{message} ({})", tags.join(", ")) }
        };
        let detail = source.error_detail().unwrap_or_else(stated);
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str("오류: ");
        out.push_str(&detail);
    }
    Ok(if out.is_empty() { None } else { Some(out) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// 정해 둔 답을 차례로 돌려주는 가짜 호스트. 물어본 것을 적어 둔다.
    #[derive(Default)]
    struct Fake {
        results: RefCell<Vec<Option<Value>>>,
        last: Option<String>,
        detail: Option<String>,
        asked: RefCell<Vec<String>>,
    }

    impl Source for Fake {
        fn result(&self, kind: &str, command_id: &str, turn_id: &str) -> Result<Option<Value>, HostError> {
            self.asked.borrow_mut().push(format!("result:{kind}:{command_id}:{turn_id}"));
            let mut results = self.results.borrow_mut();
            Ok(if results.is_empty() { Some(json!({"status": "unknown"})) } else { results.remove(0) })
        }
        fn last_assistant(&self) -> Result<Option<String>, HostError> {
            self.asked.borrow_mut().push("last".into());
            Ok(self.last.clone())
        }
        fn error_detail(&self) -> Option<String> {
            self.detail.clone()
        }
    }

    fn fake(results: Vec<Option<Value>>) -> Fake {
        Fake { results: RefCell::new(results), ..Fake::default() }
    }

    fn ended(reason: &str) -> Ended {
        Ended { ids: Some(("c1".into(), "t1".into())), kind: Some("stopped".into()), reason: Some(reason.into()), failure: None }
    }

    fn get(source: &Fake, ended: &Ended) -> Option<String> {
        fetch(source, ended, Duration::ZERO).unwrap()
    }

    fn ok(text: &str, truncated: bool) -> Option<Value> {
        Some(json!({"status": "terminal_ok", "content": {"text": text, "truncated": truncated}}))
    }

    #[test]
    fn 이벤트에서_턴_식별자와_끝난_모양을_읽는다() {
        let frame = json!({"kind": "agent_end", "payload": {"commandId": "c", "turnId": "t", "outcome": {"kind": "stopped", "reason": "end_turn"}}});
        assert_eq!(Ended::from_frame(&frame), Ended { ids: Some(("c".into(), "t".into())), kind: Some("stopped".into()), reason: Some("end_turn".into()), failure: None });
        let frame = json!({"kind": "agent_end", "payload": {"commandId": "c", "outcome": {"kind": "failed", "code": "prompt_failed", "message": "m", "providerCode": "p"}}});
        let got = Ended::from_frame(&frame);
        assert_eq!(got.ids, None, "둘 중 하나만 있으면 물어볼 수 없다");
        assert_eq!(got.failure, Some(("prompt_failed".into(), "m".into(), Some("p".into()))));
        assert_eq!(Ended::from_frame(&json!({"kind": "agent_end"})), Ended::default());
    }

    #[test]
    fn 기록된_글을_그대로_보낸다() {
        let source = fake(vec![ok("  답입니다\n", false)]);
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("답입니다"));
        assert_eq!(*source.asked.borrow(), ["result:prompt:c1:t1"], "글이 온전하면 더 묻지 않는다");
    }

    #[test]
    fn 아직_도는_중이면_다시_묻고_스킬_턴은_skill로_찾는다() {
        let source = fake(vec![Some(json!({"status": "in_flight"})), Some(json!({"status": "unknown"})), ok("스킬 답", false)]);
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("스킬 답"));
        assert_eq!(*source.asked.borrow(), ["result:prompt:c1:t1", "result:prompt:c1:t1", "result:skill:c1:t1"]);

        // 끝내 기록되지 않으면 정해 둔 횟수만 묻고 마지막 글로 넘어간다.
        let mut source = fake((0..POLLS + 5).map(|_| Some(json!({"status": "accepted"}))).collect());
        source.last = Some("마지막 글".into());
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("마지막 글"));
        assert_eq!(source.asked.borrow().len(), POLLS + 1);
    }

    #[test]
    fn 잘린_글은_전체를_받아_보낸다() {
        let cut = "가".repeat(300);
        let full = format!("{cut}나머지");
        let mut source = fake(vec![ok(&cut, true)]);
        source.last = Some(full.clone());
        assert_eq!(get(&source, &ended("end_turn")), Some(full));

        // 그 사이 다른 글이 마지막이 됐거나 전체를 못 받았으면 잘린 글에 안내를 붙인다.
        for last in [Some("전혀 다른 글".to_string()), None] {
            let mut source = fake(vec![ok(&cut, true)]);
            source.last = last;
            let got = get(&source, &ended("end_turn")).unwrap();
            assert!(got.starts_with(&cut) && got.ends_with("터미널에서 확인하세요.)"), "{got}");
        }
    }

    #[test]
    fn 실패한_턴은_세션_파일의_오류_문구를_덧붙인다() {
        let failed = || Some(json!({"status": "failed", "outcome": {"kind": "failed", "providerCode": "rate_limit"}, "error": {"code": "provider_rejected", "message": "Agent run failed after execution started."}}));
        let mut source = fake(vec![failed()]);
        source.detail = Some("429 너무 많은 요청".into());
        source.last = Some("앞선 턴의 글".into());
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("오류: 429 너무 많은 요청"));
        assert!(!source.asked.borrow().contains(&"last".to_string()), "실패한 턴에 앞선 턴의 글을 붙이지 않는다");

        // 세션 파일을 못 읽으면 호스트가 준 것을 쓴다.
        let source = fake(vec![failed()]);
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("오류: Agent run failed after execution started. (provider_rejected, rate_limit)"));

        // 글이 조금 나온 뒤 실패했으면 둘 다 보낸다.
        let source = fake(vec![Some(json!({"status": "failed", "content": {"text": "여기까지", "truncated": false}, "error": {"code": "x", "message": "m"}}))]);
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("여기까지\n\n오류: m (x)"));
    }

    #[test]
    fn 기록이_없는_턴은_마지막_글을_쓴다() {
        // 터미널에서 시작한 턴: 식별자가 없다.
        let mut source = fake(vec![]);
        source.last = Some("터미널 턴의 답".into());
        let terminal = Ended { kind: Some("stopped".into()), reason: Some("end_turn".into()), ..Ended::default() };
        assert_eq!(get(&source, &terminal).as_deref(), Some("터미널 턴의 답"));
        assert_eq!(*source.asked.borrow(), ["last"]);

        // 이 조회를 모르는 호스트.
        let mut source = fake(vec![None]);
        source.last = Some("답".into());
        assert_eq!(get(&source, &ended("end_turn")).as_deref(), Some("답"));

        // 멈춘 턴과 실패한 턴에는 앞선 턴의 글을 보내지 않는다.
        let mut source = fake(vec![]);
        source.last = Some("앞선 턴의 글".into());
        assert_eq!(get(&source, &Ended { reason: Some("cancelled".into()), ..terminal.clone() }), None);
        let failed = Ended { kind: Some("failed".into()), failure: Some(("prompt_failed".into(), "실패".into(), None)), ..Ended::default() };
        assert_eq!(get(&source, &failed).as_deref(), Some("오류: 실패 (prompt_failed)"));
        assert!(source.asked.borrow().is_empty());

        // 글이 하나도 없으면 보낼 것이 없다.
        assert_eq!(get(&fake(vec![]), &terminal), None);
    }

    #[test]
    fn 세션_파일_끝의_마지막_assistant_메시지에서_오류를_찾는다() {
        let dir = std::env::temp_dir().join(format!("gjc-bridge-answer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let line = |role: &str, extra: &str| format!(r#"{{"type":"message","message":{{"role":"{role}"{extra}}}}}"#);
        let failed = line("assistant", r#","stopReason":"error","errorMessage":" 400 거절 \n""#);
        std::fs::write(&path, [line("user", ""), failed.clone(), r#"{"type":"custom"}"#.to_string(), "깨진 줄".to_string()].join("\n")).unwrap();
        assert_eq!(last_error_in(&path).as_deref(), Some("400 거절"));

        // 그 뒤에 성공한 assistant 메시지가 있으면 지난 오류를 쓰지 않는다.
        std::fs::write(&path, [failed, line("user", ""), line("assistant", r#","stopReason":"stop""#)].join("\n")).unwrap();
        assert_eq!(last_error_in(&path), None);
        assert_eq!(last_error_in(&dir.join("없음.jsonl")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
