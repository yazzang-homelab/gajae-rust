//! 장부(`gjc_core::jobs::JobHub`)가 모델에 알릴 몫을 세션 메시지로 만든다. 호스트·print가 같이 쓴다.

use gjc_core::message::{Message, UserContent};
use serde_json::{Value, json};

use crate::print::user_message;

/// 에이전트 루프의 follow-up 줄에 장부의 몫을 꺼내 주는 함수(원본의 `sendCustomMessage(…, {deliverAs:"followUp"})`가 턴 끝에 전달되는 것과 같다).
pub(crate) fn follow_up_from(hub: std::sync::Arc<gjc_core::jobs::JobHub>, artifacts_dir: Option<std::path::PathBuf>) -> gjc_agent::QueueFn {
    std::sync::Arc::new(move || hub.take_next().map(|p| pending_message(p, artifacts_dir.as_deref())).into_iter().collect())
}

/// 장부가 모델에 알릴 다음 몫을 세션 메시지로 만든다: 끝난 작업은 `async-result`(모델에는 사용자 메시지로 간다), 나머지는 도구가 올린 custom 메시지(`task-notification`·`cron-fire`).
pub(crate) fn pending_message(pending: gjc_core::jobs::Pending, artifacts_dir: Option<&std::path::Path>) -> Message {
    match pending {
        gjc_core::jobs::Pending::AsyncResults(done) => notice_message(&done, artifacts_dir),
        gjc_core::jobs::Pending::Notice(n) => {
            let mut message = user_message(n.content.clone(), Vec::new());
            if let Message::User(u) = &mut message {
                u.content = UserContent::Text(n.content);
                u.attribution = Some("agent".into());
                u.custom = Some(Box::new(gjc_core::CustomMeta { custom_type: n.custom_type, display: n.display, details: (!n.details.is_null()).then_some(n.details) }));
            }
            message
        }
    }
}

/// 알림을 세션에 `async-result` custom 메시지로 싣는다(실측: `flow-orig.txt`의 세션 엔트리. 모델에는 사용자 메시지로 간다).
pub(crate) fn notice_message(done: &[gjc_core::jobs::Completed], artifacts_dir: Option<&std::path::Path>) -> Message {
    let text = notice_text(done, artifacts_dir);
    let mut message = user_message(text.clone(), Vec::new());
    if let Message::User(u) = &mut message {
        u.content = UserContent::Text(text);
        let jobs: Vec<Value> = done.iter().map(|c| json!({"durationMs": c.duration_ms, "jobId": c.job_id, "label": c.label, "type": "bash"})).collect();
        u.attribution = Some("agent".into());
        u.custom = Some(Box::new(gjc_core::CustomMeta { custom_type: "async-result".into(), display: true, details: Some(json!({"jobs": jobs})) }));
    }
    message
}

/// 뒤로 넘긴 명령이 끝나 모델을 다시 부를 알림 글(원본 `prompts/tools/async-result.md`). 결과는 길면 줄이고(`formatAsyncResultForFollowUp`),
/// 접힌 작업이면 접힘 영수증을 붙인다(`describeFoldReceipt`).
pub(crate) fn notice_text(done: &[gjc_core::jobs::Completed], artifacts_dir: Option<&std::path::Path>) -> String {
    let results: Vec<String> = done
        .iter()
        .map(|c| {
            let formatted = gjc_tools::job::format_async_result(&c.result, artifacts_dir);
            match &c.receipt {
                Some(receipt) => format!("{formatted}\n\n{receipt}"),
                None => formatted,
            }
        })
        .collect();
    let mut out = String::from("<system-notice>\n");
    if let [one] = done {
        out.push_str(&format!("Background job {} has completed. Resume your work using the result below.\n{}", one.job_id, results[0]));
    } else {
        out.push_str(&format!("{} background jobs have completed. Resume your work using the results below.\n\n", done.len()));
        let parts: Vec<String> = done
            .iter()
            .zip(&results)
            .map(|(c, r)| format!("── Job {}{} ──\n{r}", c.job_id, if c.label.is_empty() { String::new() } else { format!(" ({})", c.label) }))
            .collect();
        out.push_str(&parts.join("\n"));
    }
    out.push_str("\n</system-notice>");
    // 원본 `prompt.render`의 post-render 정리: 줄 끝 공백·연속 빈 줄·닫는 태그 앞 빈 줄(결과 끝 개행)을 걷는다.
    gjc_session::template::format(&out)
}

