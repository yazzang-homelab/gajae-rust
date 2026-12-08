use super::*;
use futures::future::BoxFuture;
use gjc_ai::composer_discipline::{ComposerBashPolicyToolSurface, format_composer_bash_policy_error};
use gjc_core::{Api, DoneReason, ErrorReason, ToolError, Usage};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

fn model() -> Model {
    Model {
        id: "m".into(),
        name: "m".into(),
        api: Api::OpenAiCompletions,
        provider: "p".into(),
        base_url: "http://x".into(),
        reasoning: false,
        input: vec!["text".into()],
        cost: Default::default(),
        context_window: 1000,
        max_tokens: 100,
        headers: BTreeMap::new(),
        compat: Value::Null,
        thinking: None,
        wire_model_id: None,
        max_tokens_configured: false,
        apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
    }
}

fn assistant(content: Vec<AssistantContent>, stop: StopReason) -> AssistantMessage {
    let mut a = AssistantMessage::empty("openai-completions", "p", "m");
    a.content = content;
    a.stop_reason = stop;
    a.usage = Usage { input: 1, output: 1, total_tokens: 2, ..Default::default() };
    a
}

fn text(s: &str) -> AssistantContent {
    AssistantContent::Text(gjc_core::TextContent { text: s.into(), text_signature: None })
}

fn call(id: &str, name: &str, args: Value) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall { id: id.into(), name: name.into(), arguments: args, ..Default::default() })
}

/// 미리 정한 응답을 차례로 내는 스트림 함수. 호출마다 받은 컨텍스트 메시지 수를 기록한다.
fn scripted(responses: Vec<AssistantMessage>, seen: Arc<Mutex<Vec<Vec<String>>>>) -> StreamFn {
    let queue = Arc::new(Mutex::new(responses.into_iter().collect::<std::collections::VecDeque<_>>()));
    Arc::new(move |_m, ctx, _o, _c| {
        seen.lock().unwrap().push(ctx.messages.iter().map(|m| m.role().to_string()).collect());
        let next = queue.lock().unwrap().pop_front();
        Box::pin(futures::stream::iter(match next {
            Some(msg) => {
                let partial = AssistantMessage::empty("openai-completions", "p", "m");
                let end = match msg.stop_reason {
                    StopReason::Error => AssistantMessageEvent::Error { reason: ErrorReason::Error, error: msg },
                    StopReason::Aborted => AssistantMessageEvent::Error { reason: ErrorReason::Aborted, error: msg },
                    StopReason::ToolUse => AssistantMessageEvent::Done { reason: DoneReason::ToolUse, message: msg },
                    _ => AssistantMessageEvent::Done { reason: DoneReason::Stop, message: msg },
                };
                vec![AssistantMessageEvent::Start { partial: std::sync::Arc::new(partial) }, end]
            }
            None => vec![],
        }))
    })
}

struct FakeTool {
    name: &'static str,
    exclusive: bool,
    delay_ms: u64,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    panic: bool,
}

impl AgentTool for FakeTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "fake"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","required":["x"],"properties":{"x":{"type":"string"}}})
    }
    fn concurrency(&self) -> Concurrency {
        if self.exclusive { Concurrency::Exclusive } else { Concurrency::Shared }
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            if self.panic {
                panic!("도구 내부 패닉");
            }
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
                _ = ctx.cancel.cancelled() => {
                    self.active.fetch_sub(1, Ordering::SeqCst);
                    return Err(ToolError::new("cancelled"));
                }
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolResult::text(format!("ok:{}", args["x"].as_str().unwrap_or(""))))
        })
    }
}

struct Harness {
    cfg: LoopConfig,
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    max_active: Arc<AtomicUsize>,
}

fn harness(responses: Vec<AssistantMessage>) -> Harness {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mk = |name, exclusive, delay_ms, panic| -> Arc<dyn AgentTool> {
        Arc::new(FakeTool { name, exclusive, delay_ms, active: active.clone(), max_active: max_active.clone(), panic })
    };
    let cfg = LoopConfig {
        emit_message_updates: true,
        model: model(),
        options: StreamOptions::default(),
        system_prompt: vec!["sys".into()],
        tools: vec![mk("slow", false, 60, false), mk("fast", false, 5, false), mk("excl", true, 20, false), mk("boom", false, 0, true), mk("hang", false, 60_000, false)],
        cwd: PathBuf::from("/"),
        artifacts_dir: None,
        stream_fn: scripted(responses, seen.clone()),
        steering: None,
        follow_up: None,
        follow_up_after_turn_start: None,
        maintain: None,
        stream_guard: None,
        before_tool_call: None,
        after_tool_call: None,
        prompt_prefix: None,
        scope: None,
        live: None,
        finish_tools: None,
        diagnostics: None,
        run_summary: None,
        loaded_tools: None,
        escaped_recovery: false,
        on_model_attempt: None,
        reject_escaped_provisional: false,
        on_event: None,
    };
    Harness { cfg, seen, max_active }
}

async fn run(cfg: &LoopConfig, cancel: Cancel) -> (LoopOutcome, Vec<AgentEvent>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let out = agent_loop(vec![Message::user_text("hi")], vec![], cfg, cancel, &tx).await;
    drop(tx);
    let mut events = Vec::new();
    while let Some(e) = rx.recv().await {
        events.push(e);
    }
    (out, events)
}

fn kinds(events: &[AgentEvent]) -> Vec<String> {
    events.iter().map(|e| serde_json::to_value(e).unwrap()["type"].as_str().unwrap().to_string()).collect()
}

fn result_texts(out: &LoopOutcome) -> Vec<(String, String, bool)> {
    out.new_messages
        .iter()
        .filter_map(|m| if let Message::ToolResult(t) = m { Some(t) } else { None })
        .map(|t| {
            let s = match t.content.first() {
                Some(UserContentBlock::Text(x)) => x.text.clone(),
                _ => String::new(),
            };
            (t.tool_call_id.clone(), s, t.is_error)
        })
        .collect()
}

#[tokio::test]
async fn plain_answer_event_order() {
    let h = harness(vec![assistant(vec![text("hello")], StopReason::Stop)]);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(
        kinds(&events),
        ["agent_start", "turn_start", "message_start", "message_end", "message_start", "message_end", "turn_end", "agent_end"]
    );
    assert_eq!(out.new_messages.len(), 2);
}

#[tokio::test]
async fn shared_tools_run_in_parallel_and_results_follow_completion_order() {
    let h = harness(vec![
        assistant(vec![call("a", "slow", json!({"x":"1"})), call("b", "fast", json!({"x":"2"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(h.max_active.load(Ordering::SeqCst), 2, "shared 도구는 동시에 실행돼야 한다");
    let r = result_texts(&out);
    assert_eq!(r, [("b".into(), "ok:2".into(), false), ("a".into(), "ok:1".into(), false)], "결과는 완료 순서");
    // 두 번째 모델 호출은 user, assistant, toolResult 2개를 본다.
    assert_eq!(h.seen.lock().unwrap()[1], ["user", "assistant", "toolResult", "toolResult"]);
    let k = kinds(&events);
    assert_eq!(k.iter().filter(|x| *x == "turn_start").count(), 2);
    assert_eq!(k.iter().filter(|x| *x == "tool_execution_start").count(), 2);
    assert_eq!(k.iter().filter(|x| *x == "tool_execution_end").count(), 2);
}

#[tokio::test]
async fn exclusive_tool_runs_alone() {
    let h = harness(vec![
        assistant(
            vec![call("a", "fast", json!({"x":"1"})), call("b", "excl", json!({"x":"2"})), call("c", "fast", json!({"x":"3"}))],
            StopReason::ToolUse,
        ),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(h.max_active.load(Ordering::SeqCst), 1, "exclusive 도구 앞뒤로 겹치면 안 된다");
    let ids: Vec<String> = result_texts(&out).into_iter().map(|r| r.0).collect();
    assert_eq!(ids, ["a", "b", "c"]);
}

/// 와이어 이름이 다른 도구(apply_patch 모드의 `edit`).
struct WireTool(FakeTool);

impl AgentTool for WireTool {
    fn name(&self) -> &str {
        self.0.name
    }
    fn description(&self) -> &str {
        "fake"
    }
    fn parameters(&self) -> Value {
        self.0.parameters()
    }
    fn custom_wire_name(&self) -> Option<&str> {
        Some("apply_patch")
    }
    fn execute<'a>(&'a self, id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        self.0.execute(id, args, ctx)
    }
}

#[tokio::test]
async fn 와이어_이름으로_온_호출도_같은_도구가_실행한다() {
    let mut h = harness(vec![assistant(vec![call("a", "apply_patch", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.tools = vec![Arc::new(WireTool(FakeTool { name: "edit", exclusive: false, delay_ms: 0, active: Arc::new(AtomicUsize::new(0)), max_active: h.max_active.clone(), panic: false }))];
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(result_texts(&out)[0].1, "ok:1");
}

#[tokio::test]
async fn 도구_찾기_도구가_있으면_없는_도구_오류에_안내를_붙인다() {
    let mut h = harness(vec![assistant(vec![call("a", "nope", json!({}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.tools.push(Arc::new(FakeTool { name: "search_tool_bm25", exclusive: false, delay_ms: 0, active: Arc::new(AtomicUsize::new(0)), max_active: h.max_active.clone(), panic: false }));
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let r = result_texts(&out);
    assert_eq!(
        r[0].1,
        "Tool nope not found. If you are unsure whether this tool exists or how to use it, call `search_tool_bm25` to discover and activate the matching tool, then retry."
    );
}

#[tokio::test]
async fn unknown_tool_invalid_args_and_panic_become_error_results() {
    let h = harness(vec![
        assistant(
            vec![call("a", "nope", json!({})), call("b", "fast", json!({"y":1})), call("c", "boom", json!({"x":"1"})), call("d", "fast", json!("str"))],
            StopReason::ToolUse,
        ),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    let r = result_texts(&out);
    let get = |id: &str| r.iter().find(|x| x.0 == id).unwrap().clone();
    assert_eq!(get("a").1, "Tool nope not found");
    assert!(get("b").1.starts_with("Validation failed for tool \"fast\":"));
    assert_eq!(get("c").1, "Tool boom crashed");
    assert!(get("d").1.starts_with("The terminal arguments for tool call \"fast\" did not decode to a valid JSON object."));
    assert!(r.iter().all(|x| x.2), "모두 오류 결과여야 한다");
    assert_eq!(r.len(), 4, "호출마다 결과가 정확히 하나");
}

#[tokio::test]
async fn provider_error_synthesizes_tool_results_and_ends_completed() {
    let mut bad = assistant(vec![call("a", "fast", json!({"x":"1"}))], StopReason::Error);
    bad.error_message = Some("boom".into());
    let h = harness(vec![bad]);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(result_texts(&out), [("a".into(), "Tool execution failed due to an error: boom".into(), true)]);
    assert_eq!(kinds(&events).last().unwrap(), "agent_end");
    assert_eq!(h.seen.lock().unwrap().len(), 1, "오류 뒤에 모델을 다시 부르지 않는다");
}

#[tokio::test]
async fn empty_zero_usage_response_is_promoted_to_error() {
    let mut empty = assistant(vec![], StopReason::Stop);
    empty.usage = Usage::default();
    let h = harness(vec![empty]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let Some(Message::Assistant(a)) = out.new_messages.last() else { panic!() };
    assert_eq!(a.stop_reason, StopReason::Error);
    assert_eq!(a.error_message.as_deref(), Some("Provider returned an empty response with zero token usage"));
}

#[tokio::test]
async fn cancel_during_tool_aborts_and_ends_cancelled() {
    let h = harness(vec![assistant(vec![call("a", "hang", json!({"x":"1"}))], StopReason::ToolUse)]);
    let cancel = Cancel::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        c2.cancel();
    });
    let (out, events) = tokio::time::timeout(Duration::from_secs(5), run(&h.cfg, cancel)).await.expect("취소 후 루프가 끝나야 한다");
    assert_eq!(out.reason, EndReason::Cancelled);
    let r = result_texts(&out);
    assert_eq!(r.len(), 1);
    assert!(r[0].2);
    // 원본 실측(세션 호스트, 도는 bash를 멈춤): 채운 결과의 `message_end`는 `turn_end` 뒤에 나간다.
    let k = kinds(&events);
    let tail = &k[k.iter().position(|x| x == "tool_execution_end").unwrap()..];
    assert_eq!(tail, ["tool_execution_end", "message_start", "turn_end", "message_end", "agent_end"], "{k:?}");
}

#[tokio::test]
async fn steering_skips_remaining_tools_and_is_delivered_next_turn() {
    let mut h = harness(vec![
        assistant(vec![call("a", "fast", json!({"x":"1"})), call("b", "excl", json!({"x":"2"}))], StopReason::ToolUse),
        assistant(vec![text("ack")], StopReason::Stop),
    ]);
    let polls = Arc::new(AtomicUsize::new(0));
    let p = polls.clone();
    // 첫 폴(루프 시작)은 비어 있고, 첫 도구가 끝난 뒤의 폴에서 메시지가 나온다.
    h.cfg.steering = Some(Arc::new(move || if p.fetch_add(1, Ordering::SeqCst) == 1 { vec![Message::user_text("stop that")] } else { vec![] }));
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    let r = result_texts(&out);
    assert_eq!(r[0], ("a".into(), "ok:1".into(), false));
    assert_eq!(r[1], ("b".into(), "Skipped due to queued user message.".into(), true));
    // 꺼낸 자리는 그 폴을 부른 도구의 결과 이벤트보다 앞에 한 번 남는다(세션 호스트가 그 결과부터 꺼낸 프롬프트에도 보낸다).
    let taken: Vec<usize> = events.iter().enumerate().filter(|(_, e)| matches!(e, AgentEvent::SteeringTaken { count: 1 })).map(|(i, _)| i).collect();
    assert_eq!(taken.len(), 1, "{:?}", kinds(&events));
    let first_end = events.iter().position(|e| matches!(e, AgentEvent::ToolExecutionEnd { .. })).unwrap();
    assert_eq!(first_end, taken[0] + 1, "{:?}", kinds(&events));
    assert_eq!(h.seen.lock().unwrap()[1], ["user", "assistant", "toolResult", "toolResult", "user"]);
    assert_eq!(out.reason, EndReason::Completed);
}

#[tokio::test]
async fn follow_up_continues_after_final_answer() {
    let mut h = harness(vec![assistant(vec![text("one")], StopReason::Stop), assistant(vec![text("two")], StopReason::Stop)]);
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    h.cfg.follow_up = Some(Arc::new(move || if n2.fetch_add(1, Ordering::SeqCst) == 0 { vec![Message::user_text("more")] } else { vec![] }));
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.new_messages.iter().map(|m| m.role()).collect::<Vec<_>>(), ["user", "assistant", "user", "assistant"]);
    // follow-up은 steer와 달리 `turn_start` 뒤에 나간다(호스트 실측 `parity/out/host/controls-*`: follow-up 앞의 `turn_start`
    // revision은 그 메시지를 세기 전 값이고, 그 follow-up의 `agent_start`가 `turn_start` 다음에 온다).
    let k = kinds(&events);
    let first_end = k.iter().position(|x| x == "turn_end").unwrap();
    assert_eq!(&k[first_end + 1..first_end + 4], ["follow_up_taken", "turn_start", "message_start"], "follow-up 메시지는 turn_start 뒤에 나가야 합니다: {k:?}");
}

#[tokio::test]
async fn 기록_없는_follow_up은_steer처럼_turn_start_앞에_나간다() {
    let mut h = harness(vec![assistant(vec![text("one")], StopReason::Stop), assistant(vec![text("two")], StopReason::Stop)]);
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    h.cfg.follow_up = Some(Arc::new(move || if n2.fetch_add(1, Ordering::SeqCst) == 0 { vec![Message::user_text("more")] } else { vec![] }));
    h.cfg.follow_up_after_turn_start = Some(Arc::new(AtomicBool::new(false)));
    let (_, events) = run(&h.cfg, Cancel::new()).await;
    let k = kinds(&events);
    let first_end = k.iter().position(|x| x == "turn_end").unwrap();
    assert_eq!(&k[first_end + 1..first_end + 5], ["follow_up_taken", "message_start", "message_end", "turn_start"], "{k:?}");
}

#[tokio::test]
async fn five_malformed_turns_stop_the_loop() {
    // 서명이 매번 달라 '반복'이 아니다: 복구 턴 없이 5연속 오형 호출에서 중단한다.
    let bad = |n: u32| assistant(vec![call("a", "fast", json!({ "nope": n }))], StopReason::ToolUse);
    let h = harness((0..10).map(bad).collect());
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(h.seen.lock().unwrap().len(), 5, "5연속 오형 호출 뒤 중단");
    let Some(Message::Assistant(a)) = out.new_messages.last() else { panic!() };
    assert!(a.error_message.as_deref().unwrap().starts_with("Stopping after 5 consecutive turns of malformed tool calls"));
}

/// 유지보수 훅을 건다. 부를 때마다 받은 컨텍스트의 역할을 `calls`에 적고 `outcome`이 만든 결과를 돌려준다.
fn with_maintain(h: &mut Harness, outcome: impl Fn(usize) -> Maintenance + Send + Sync + 'static) -> Arc<Mutex<Vec<Vec<String>>>> {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let record = calls.clone();
    h.cfg.maintain = Some(Arc::new(move |context: Vec<Message>| {
        let nth = {
            let mut calls = record.lock().unwrap();
            calls.push(context.iter().map(|m| m.role().to_string()).collect());
            calls.len()
        };
        let result = outcome(nth);
        Box::pin(async move { result })
    }));
    calls
}

#[tokio::test]
async fn 유지보수는_모델이_응답한_뒤_다음_요청_앞에서만_돈다() {
    let mut h = harness(vec![
        assistant(vec![call("a", "fast", json!({"x":"1"}))], StopReason::ToolUse),
        assistant(vec![call("b", "fast", json!({"x":"2"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let calls = with_maintain(&mut h, |_| Maintenance::NotNeeded);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    // 첫 요청 앞에서는 돌지 않고, 도구 턴 뒤의 두 요청 앞에서 한 번씩 돈다. 마지막 응답 뒤에는 돌지 않는다.
    assert_eq!(*calls.lock().unwrap(), [vec!["user", "assistant", "toolResult"], vec!["user", "assistant", "toolResult", "assistant", "toolResult"]]);
    assert_eq!(kinds(&events).iter().filter(|k| *k == "turn_start").count(), 3);
    assert_eq!(out.new_messages.len(), 6);
}

#[tokio::test]
async fn 유지보수가_이력을_고치면_그_컨텍스트로_잇는다() {
    let mut h = harness(vec![assistant(vec![call("a", "fast", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    with_maintain(&mut h, |_| Maintenance::Rewritten(vec![Message::user_text("summary")]));
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    // 둘째 요청은 고친 컨텍스트만 본다.
    assert_eq!(h.seen.lock().unwrap()[1], ["user"]);
    // 새 메시지는 고친 뒤에 생긴 것만 남고, 컨텍스트는 고친 것 + 그 뒤의 것이다.
    assert_eq!(out.new_messages.iter().map(|m| m.role()).collect::<Vec<_>>(), ["assistant"]);
    assert_eq!(out.context.iter().map(|m| m.role()).collect::<Vec<_>>(), ["user", "assistant"]);
    // `turn_start`는 유지보수 뒤에 한 번만 나온다.
    assert_eq!(kinds(&events).iter().filter(|k| *k == "turn_start").count(), 2);
}

#[tokio::test]
async fn 유지보수가_실패하면_모델을_부르지_않고_오류로_끝낸다() {
    let mut h = harness(vec![assistant(vec![call("a", "fast", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("unused")], StopReason::Stop)]);
    with_maintain(&mut h, |_| Maintenance::Failed("could not compact".into()));
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::MaintenanceFailed);
    assert_eq!(h.seen.lock().unwrap().len(), 1, "고치지 못한 컨텍스트는 다시 보내지 않는다");
    let Some(Message::Assistant(last)) = out.new_messages.last() else { panic!("마지막 메시지는 오류 응답이어야 한다") };
    assert_eq!((last.stop_reason, last.error_message.as_deref()), (StopReason::Error, Some("could not compact")));
    let k = kinds(&events);
    // 둘째 턴은 시작하지 않는다: `turn_start`는 첫 턴의 것 하나뿐이고, 오류 메시지 뒤에 바로 `agent_end`가 온다.
    assert_eq!(k.iter().filter(|x| *x == "turn_start").count(), 1);
    assert_eq!(k[k.len() - 3..], ["message_start", "message_end", "agent_end"]);
    let end = serde_json::to_value(events.last().unwrap()).unwrap();
    assert_eq!((end["stopReason"].as_str(), end["maintenanceOutcome"].as_str()), (Some("maintenance"), Some("failed")));
}

#[tokio::test]
async fn 취소된_실행은_유지보수를_부르지_않는다() {
    let mut h = harness(vec![assistant(vec![call("a", "fast", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    let calls = with_maintain(&mut h, |_| Maintenance::NotNeeded);
    let cancel = Cancel::new();
    cancel.cancel();
    let _ = run(&h.cfg, cancel).await;
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn 응답을_받기_전에_실패하면_message_start에_완성된_오류가_실린다() {
    // 프로바이더가 `Start` 없이 오류 이벤트 하나로 끝난다(HTTP 오류, 연결 실패, 취소).
    let mut h = harness(vec![]);
    h.cfg.stream_fn = Arc::new(|_m, _ctx, _o, _c| {
        let mut error = AssistantMessage::empty("openai-completions", "p", "m");
        error.stop_reason = StopReason::Error;
        error.error_message = Some("400 refused".into());
        Box::pin(futures::stream::iter(vec![AssistantMessageEvent::Error { reason: ErrorReason::Error, error }]))
    });
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    let starts: Vec<serde_json::Value> =
        events.iter().map(|e| serde_json::to_value(e).unwrap()).filter(|v| v["type"] == "message_start" && v["message"]["role"] == "assistant").collect();
    assert_eq!(starts.len(), 1);
    assert_eq!((starts[0]["message"]["stopReason"].as_str(), starts[0]["message"]["errorMessage"].as_str()), (Some("error"), Some("400 refused")));
}

// ---------- 단발 복구: 반복 오형 호출 복구 턴 · composer 정책 복구 · 이스케이프 인자 재샘플 ----------

/// 요청 하나의 기록.
#[derive(Debug, Clone)]
struct Req {
    roles: Vec<String>,
    tools: usize,
    tool_choice: Option<gjc_core::ToolChoice>,
    /// 마지막 메시지가 사용자 메시지면 그 글.
    last_user: Option<String>,
    /// 합성 표지가 붙은 사용자 메시지 수.
    synthetic_users: usize,
}

/// 요청 내용을 기록하며 미리 정한 응답을 `Start` → `Done`으로 낸다(내용 이벤트 없음: 공급자가 종결 응답만 내는 경우).
fn scripted_detail(responses: Vec<AssistantMessage>, reqs: Arc<Mutex<Vec<Req>>>) -> StreamFn {
    let queue = Arc::new(Mutex::new(responses.into_iter().collect::<std::collections::VecDeque<_>>()));
    Arc::new(move |_m, ctx, o, _c| {
        let last_user = match ctx.messages.last() {
            Some(Message::User(u)) => Some(u.content.joined_text()),
            _ => None,
        };
        let synthetic_users = ctx.messages.iter().filter(|m| matches!(m, Message::User(u) if u.synthetic == Some(true))).count();
        reqs.lock().unwrap().push(Req { roles: ctx.messages.iter().map(|m| m.role().to_string()).collect(), tools: ctx.tool_list().len(), tool_choice: o.tool_choice, last_user, synthetic_users });
        let next = queue.lock().unwrap().pop_front();
        Box::pin(futures::stream::iter(match next {
            Some(msg) => {
                let start = AssistantMessageEvent::Start { partial: Arc::new(AssistantMessage::empty("openai-completions", "p", "m")) };
                let end = match msg.stop_reason {
                    StopReason::Error => AssistantMessageEvent::Error { reason: ErrorReason::Error, error: msg },
                    StopReason::ToolUse => AssistantMessageEvent::Done { reason: DoneReason::ToolUse, message: msg },
                    _ => AssistantMessageEvent::Done { reason: DoneReason::Stop, message: msg },
                };
                vec![start, end]
            }
            None => vec![],
        }))
    })
}

fn detail_harness(responses: Vec<AssistantMessage>) -> (Harness, Arc<Mutex<Vec<Req>>>) {
    let mut h = harness(vec![]);
    let reqs = Arc::new(Mutex::new(Vec::new()));
    h.cfg.stream_fn = scripted_detail(responses, reqs.clone());
    (h, reqs)
}

fn bad_call() -> AssistantMessage {
    assistant(vec![call("a", "fast", json!({"nope":1}))], StopReason::ToolUse)
}

fn good_call(id: &str) -> AssistantMessage {
    assistant(vec![call(id, "fast", json!({"x":"1"}))], StopReason::ToolUse)
}

fn assistant_messages(out: &LoopOutcome) -> Vec<&AssistantMessage> {
    out.new_messages.iter().filter_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None }).collect()
}

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages.iter().filter_map(|m| if let Message::User(u) = m { Some(u.content.joined_text()) } else { None }).collect()
}

#[test]
fn 복구_프롬프트는_원본_파일_그대로다() {
    let upstream = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../upstream/packages");
    for (ours, file) in [
        (REPEATED_TOOL_FAILURE_RECOVERY_PROMPT, "agent/src/prompts/repeated-tool-failure-recovery.md"),
        (ESCAPED_NONASCII_RECOVERY_PROMPT, "agent/src/prompts/escaped-nonascii-recovery.md"),
    ] {
        // 원본 저장소가 없는 환경에서는 건너뛴다.
        if let Ok(original) = std::fs::read_to_string(upstream.join(file)) {
            assert_eq!(ours, original, "{file}");
        }
    }
    assert!(REPEATED_TOOL_FAILURE_RECOVERY_PROMPT.starts_with("The immediately preceding tool calls failed because their arguments were malformed. Do not call any tools."));
}

#[tokio::test]
async fn 같은_오형_호출이_되풀이되면_도구를_끈_복구_턴을_한_번_넣는다() {
    // 같은 서명 2번 → 복구 턴(3번째 요청) → 복구 턴의 호출은 실행하지 않고 오류로 짝만 맞춘다 → 이후 5연속에서 중단.
    let (h, reqs) = detail_harness((0..10).map(|_| bad_call()).collect());
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.len(), 6, "복구 턴이 요청 하나를 더한다(복구 턴의 오형 호출은 오형 횟수에 세지 않는다)");
    assert_eq!(reqs.iter().map(|r| r.tools > 0).collect::<Vec<_>>(), [true, true, false, true, true, true]);
    let recovery = &reqs[2];
    assert_eq!(recovery.tool_choice, Some(gjc_core::ToolChoice::None));
    assert_eq!(recovery.last_user.as_deref(), Some(REPEATED_TOOL_FAILURE_RECOVERY_PROMPT));
    assert_eq!(recovery.synthetic_users, 1);
    // 복구 프롬프트는 이력에 남지 않는다: 이후 요청에는 합성 메시지가 없다.
    assert!(reqs.iter().enumerate().all(|(i, r)| (i == 2) == (r.synthetic_users == 1)));
    assert!(user_texts(&out.context).iter().all(|t| t != REPEATED_TOOL_FAILURE_RECOVERY_PROMPT));
    // 도구를 끈 턴의 호출은 실행하지 않고 오류 결과를 낸다. 복구는 한 번뿐이다.
    let texts = result_texts(&out);
    assert_eq!(texts.iter().filter(|(_, t, e)| *e && t == "Tool execution failed due to an error: Tool calls are disabled during repeated malformed tool-call recovery.").count(), 1);
    let Some(Message::Assistant(last)) = out.new_messages.last() else { panic!() };
    assert!(last.error_message.as_deref().unwrap().starts_with("Stopping after 5 consecutive turns of malformed tool calls"));
}

#[tokio::test]
async fn 복구_턴이_답으로_끝나면_정상_종료한다() {
    let (h, reqs) = detail_harness(vec![bad_call(), bad_call(), assistant(vec![text("answer without tools")], StopReason::Stop)]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 3);
    let last = *assistant_messages(&out).last().unwrap();
    assert_eq!((last.stop_reason, last.error_message.as_deref()), (StopReason::Stop, None));
}

#[tokio::test]
async fn 서로_다른_오형_호출만_이어지면_복구_턴을_넣지_않는다() {
    let (h, reqs) = detail_harness(vec![
        assistant(vec![call("a", "fast", json!({"nope":1}))], StopReason::ToolUse),
        assistant(vec![call("b", "fast", json!({"nope":2}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let _ = run(&h.cfg, Cancel::new()).await;
    assert!(reqs.lock().unwrap().iter().all(|r| r.tools > 0 && r.synthetic_users == 0));
}

#[tokio::test]
async fn 한_턴_안에서_같은_오형_호출이_겹쳐도_반복이다() {
    let twin = assistant(vec![call("a", "fast", json!({"nope":1})), call("b", "fast", json!({"nope":1}))], StopReason::ToolUse);
    let (h, reqs) = detail_harness(vec![twin, assistant(vec![text("done")], StopReason::Stop)]);
    let _ = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!((reqs.len(), reqs[1].tools, reqs[1].tool_choice), (2, 0, Some(gjc_core::ToolChoice::None)));
}

/// 오류로 끝나는 `bash` 도구(정책 차단 문구를 낸다).
struct BlockedBash(String);

impl AgentTool for BlockedBash {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "fake bash"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"command":{"type":"string"}}})
    }
    fn execute<'a>(&'a self, _id: &'a str, _args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        let text = self.0.clone();
        Box::pin(async move { Err(ToolError::new(text)) })
    }
}

fn bash_call(id: &str) -> AssistantMessage {
    assistant(vec![call(id, "bash", json!({"command":"cat a.txt"}))], StopReason::ToolUse)
}

#[tokio::test]
async fn composer_정책_차단은_도구를_켠_복구_턴을_한_번_넣고_재발하면_오류로_끝낸다() {
    let (mut h, reqs) = detail_harness(vec![bash_call("a"), bash_call("b"), assistant(vec![text("never")], StopReason::Stop)]);
    h.cfg.tools = vec![Arc::new(BlockedBash(format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic)))];
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.len(), 2, "차단 → 복구 턴 1회 → 또 차단 → 끝");
    assert_eq!(reqs[1].last_user.as_deref(), Some(COMPOSER_BASH_POLICY_RECOVERY_PROMPT));
    assert_eq!(reqs[1].tool_choice, Some(gjc_core::ToolChoice::Auto));
    assert!(reqs[1].tools > 0, "복구 턴은 도구를 켠 채다");
    assert!(user_texts(&out.context).iter().all(|t| t != COMPOSER_BASH_POLICY_RECOVERY_PROMPT));
    assert_eq!(out.reason, EndReason::Completed);
    let last = *assistant_messages(&out).last().unwrap();
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(
        last.error_message.as_deref(),
        Some("Composer bash policy blocked repository file I/O again after its one automatic recovery turn. Continue with dedicated repository tools.")
    );
    // 이력의 마지막 assistant 메시지도 같은 오류다(호스트는 거기서 오류를 읽는다).
    let Some(Message::Assistant(in_context)) = out.context.iter().rev().find(|m| matches!(m, Message::Assistant(_))) else { panic!() };
    assert_eq!(in_context.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn composer_복구_턴이_다른_일을_하면_차단_상태가_풀린다() {
    let (mut h, reqs) = detail_harness(vec![bash_call("a"), assistant(vec![text("switched to dedicated tools")], StopReason::Stop)]);
    h.cfg.tools = vec![Arc::new(BlockedBash(format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Cursor)))];
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 2);
    let last = *assistant_messages(&out).last().unwrap();
    assert_eq!((last.stop_reason, last.error_message.as_deref()), (StopReason::Stop, None));
}

#[tokio::test]
async fn 정책_문구를_인용만_한_오류나_다른_도구의_오류는_차단으로_보지_않는다() {
    for (tool_text, tool_name) in [(format!("stderr: {} (quoted)", format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic)), "bash"), (format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic), "fast")] {
        let mut h_responses = vec![bash_call("a"), assistant(vec![text("done")], StopReason::Stop)];
        if tool_name == "fast" {
            h_responses[0] = good_call("a");
        }
        let (mut h, reqs) = detail_harness(h_responses);
        let blocked: Arc<dyn AgentTool> = if tool_name == "bash" {
            Arc::new(BlockedBash(tool_text))
        } else {
            struct Impostor(String);
            impl AgentTool for Impostor {
                fn name(&self) -> &str {
                    "fast"
                }
                fn description(&self) -> &str {
                    "x"
                }
                fn parameters(&self) -> Value {
                    json!({"type":"object","properties":{"x":{"type":"string"}}})
                }
                fn execute<'a>(&'a self, _id: &'a str, _a: Value, _c: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
                    let t = self.0.clone();
                    Box::pin(async move { Err(ToolError::new(t)) })
                }
            }
            Arc::new(Impostor(tool_text))
        };
        h.cfg.tools = vec![blocked];
        let _ = run(&h.cfg, Cancel::new()).await;
        assert!(reqs.lock().unwrap().iter().all(|r| r.synthetic_users == 0), "{tool_name}");
    }
}

fn escaped_call(id: &str) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall {
        id: id.into(),
        name: "fast".into(),
        arguments: json!({"x":"마지막 병목"}),
        escaped_non_ascii_arguments: Some(true),
        ..Default::default()
    })
}

fn escaped_turn(id: &str) -> AssistantMessage {
    assistant(vec![escaped_call(id)], StopReason::ToolUse)
}

fn literal_turn(id: &str) -> AssistantMessage {
    assistant(vec![call(id, "fast", json!({"x":"마지막 병목"}))], StopReason::ToolUse)
}

fn diagnostics_sink(h: &mut Harness) -> Arc<Mutex<Vec<LoopDiagnostic>>> {
    let sink: Arc<Mutex<Vec<LoopDiagnostic>>> = Arc::default();
    let record = sink.clone();
    h.cfg.diagnostics = Some(Arc::new(move |d| record.lock().unwrap().push(d)));
    sink
}

#[tokio::test]
async fn 관리형_실행의_이스케이프_응답은_실행을_끝내_세션_정책에_넘긴다() {
    let (mut h, reqs) = detail_harness(vec![escaped_turn("e1"), literal_turn("ok")]);
    h.cfg.options.fallback_managed = true;
    let diagnostics = diagnostics_sink(&mut h);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 1, "루프 안에서 다시 샘플하지 않는다");
    assert_eq!(out.reason, EndReason::EscapedDiscarded);
    // 버린 응답은 이력에 없고, `agent_end`의 메시지 끝에만 실려 세션 정책이 소진 메시지의 바탕으로 쓴다.
    assert!(assistant_messages(&out).is_empty());
    let Some(AgentEvent::AgentEnd { messages, stop_reason, .. }) = events.last() else { panic!("agent_end") };
    assert_eq!(stop_reason.as_deref(), Some(ESCAPED_DISCARDED_STOP));
    assert!(matches!(messages.last(), Some(Message::Assistant(a)) if a.tool_calls().any(|c| c.id == "e1" && c.escaped_unicode_argument_evidence.is_none())));
    let d = diagnostics.lock().unwrap();
    assert_eq!(d[0].context, json!({"mode":"managed","steeringAttached":false,"escapedToolCallCount":1,"escapedToolCallCountCapped":false}));
}

#[tokio::test]
async fn 관리형_재요청은_첫_요청에_복구_지시를_붙이고_이력에_남기지_않는다() {
    let (mut h, reqs) = detail_harness(vec![literal_turn("ok"), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.options.fallback_managed = true;
    h.cfg.escaped_recovery = true;
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs[0].last_user.as_deref(), Some(ESCAPED_NONASCII_RECOVERY_PROMPT));
    assert_eq!(reqs[1].synthetic_users, 0);
    assert!(user_texts(&out.context).iter().all(|t| t != ESCAPED_NONASCII_RECOVERY_PROMPT));
    assert_eq!(out.reason, EndReason::Completed);
}

#[tokio::test]
async fn 이스케이프된_인자_응답은_버리고_다시_샘플해_정상_호출만_실행한다() {
    let (mut h, reqs) = detail_harness(vec![escaped_turn("e1"), literal_turn("ok"), assistant(vec![text("done")], StopReason::Stop)]);
    let diagnostics = diagnostics_sink(&mut h);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.len(), 3, "버린 응답 하나 + 정상 호출 + 최종 답");
    // 도구는 한 번만 실행되고 오류가 아니다.
    assert_eq!(result_texts(&out), vec![("ok".to_string(), "ok:마지막 병목".to_string(), false)]);
    // 재샘플 요청은 결함을 이름 붙인 합성 메시지를 싣고 도구를 켠 채다. 버린 응답은 이력에 없다.
    assert_eq!(reqs[1].last_user.as_deref(), Some(ESCAPED_NONASCII_RECOVERY_PROMPT));
    assert!(reqs[1].tools > 0);
    assert_eq!(reqs[1].roles, ["user", "user"], "원래 프롬프트와 이번 요청에만 붙는 합성 메시지");
    // 합성 메시지는 이력에도 다음 요청에도 남지 않는다.
    assert!(reqs[2].synthetic_users == 0 && reqs[2].roles == ["user", "assistant", "toolResult"]);
    assert!(user_texts(&out.context).iter().all(|t| t != ESCAPED_NONASCII_RECOVERY_PROMPT));
    assert!(out.context.iter().all(|m| !matches!(m, Message::Assistant(a) if a.tool_calls().any(|c| c.id == "e1"))));
    // 버린 응답은 `message_start`/`message_end`/`turn_end`에 나가지 않는다: 도구 턴 하나와 최종 답, assistant 메시지 둘.
    let k = kinds(&events);
    assert_eq!(assistant_messages(&out).len(), 2);
    assert_eq!(k.iter().filter(|x| *x == "turn_end").count(), 2);
    // 첫 턴을 재샘플하면 원본처럼 `turn_start`가 하나 더 나간다(첫 시도만 내지 않고 재시도는 낸다).
    assert_eq!(k.iter().filter(|x| *x == "turn_start").count(), 3);
    // 진단: 모양만, 이름·id·인자 없음.
    let d = diagnostics.lock().unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].message, "agent: discarded a tool-call turn whose arguments were \\uXXXX-escaped");
    assert_eq!(
        d[0].context,
        json!({"mode":"in_loop","resampleAttempt":1,"resampleBudget":2,"steeringAttached":false,"escapedToolCallCount":1,"escapedToolCallCountCapped":false})
    );
    assert!(!d[0].context.to_string().contains("fast") && !d[0].context.to_string().contains("e1"));
}

#[tokio::test]
async fn 둘째_재샘플에서_복구하면_예산이_다음_턴에는_다시_채워진다() {
    let (h, reqs) = detail_harness(vec![
        escaped_turn("1a"),
        escaped_turn("1b"),
        literal_turn("1c"),
        escaped_turn("2a"),
        escaped_turn("2b"),
        literal_turn("2c"),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 7);
    assert_eq!(result_texts(&out).iter().filter(|(_, _, e)| !*e).count(), 2);
}

#[tokio::test]
async fn 재샘플_예산을_다_쓰면_그_호출을_거절한다() {
    let (mut h, reqs) = detail_harness(vec![escaped_turn("e1"), escaped_turn("e2"), escaped_turn("e3"), assistant(vec![text("recovered")], StopReason::Stop)]);
    let diagnostics = diagnostics_sink(&mut h);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 4, "재샘플 2회 뒤 셋째 응답은 받아들이고, 그 호출은 거절한 뒤 모델이 답한다");
    let texts = result_texts(&out);
    assert_eq!(texts.len(), 1);
    let (id, text, is_error) = &texts[0];
    assert_eq!((id.as_str(), *is_error), ("e3", true));
    assert_eq!(
        text,
        "Tool call \"fast\" spelled printable text as \\uXXXX escapes instead of literal UTF-8 characters. Escaped text cannot be verified — a single wrong hex digit silently becomes a different character — so the call was not executed. Re-issue it writing every printable character literally."
    );
    // 진단: 재샘플 1·2회(둘째에는 합성 메시지가 붙어 있었다)와 호출별 거절.
    let d = diagnostics.lock().unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!((d[0].context["resampleAttempt"].as_u64(), d[0].context["steeringAttached"].as_bool()), (Some(1), Some(false)));
    assert_eq!((d[1].context["resampleAttempt"].as_u64(), d[1].context["steeringAttached"].as_bool()), (Some(2), Some(true)));
    assert_eq!(d[2].message, "agent: rejected a tool call whose arguments were \\uXXXX-escaped");
    assert_eq!(d[2].context, json!({"mode":"in_loop","toolRegistered":true,"displaySafeFieldsDeclared":false}));
}

#[tokio::test]
async fn 거절은_오형_호출로_세어져_계속되면_5연속_중단에_닿는다() {
    let (h, reqs) = detail_harness((0..30).map(|n| escaped_turn(&format!("e{n}"))).collect());
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert!(reqs.lock().unwrap().len() < 30);
    let last = *assistant_messages(&out).last().unwrap();
    assert!(last.error_message.as_deref().unwrap().contains("consecutive turns of malformed tool calls"));
}

#[tokio::test]
async fn 중단되거나_오류인_응답은_재샘플하지_않는다() {
    for stop in [StopReason::Aborted, StopReason::Error] {
        let mut msg = escaped_turn("e1");
        msg.stop_reason = stop;
        let (h, reqs) = detail_harness(vec![msg]);
        let (out, _) = run(&h.cfg, Cancel::new()).await;
        assert_eq!(reqs.lock().unwrap().len(), 1, "{stop:?}");
        assert_eq!(result_texts(&out).len(), 1);
    }
}

/// 도구 호출 이벤트를 스트리밍하는 스트림(내용이 이미 나간 응답).
fn streaming_escaped(responses: Vec<AssistantMessage>, reqs: Arc<AtomicUsize>) -> StreamFn {
    let queue = Arc::new(Mutex::new(responses.into_iter().collect::<std::collections::VecDeque<_>>()));
    Arc::new(move |_m, _ctx, _o, _c| {
        reqs.fetch_add(1, Ordering::SeqCst);
        let next = queue.lock().unwrap().pop_front();
        Box::pin(futures::stream::iter(match next {
            Some(msg) => {
                let partial = Arc::new(msg.clone());
                let mut events = vec![AssistantMessageEvent::Start { partial: Arc::new(AssistantMessage::empty("openai-completions", "p", "m")) }];
                if msg.tool_calls().next().is_some() {
                    events.push(AssistantMessageEvent::ToolCallStart { content_index: 0, partial: partial.clone() });
                    events.push(AssistantMessageEvent::ToolCallDelta { content_index: 0, delta: "{}".into(), partial: partial.clone() });
                }
                events.push(match msg.stop_reason {
                    StopReason::ToolUse => AssistantMessageEvent::Done { reason: DoneReason::ToolUse, message: msg },
                    _ => AssistantMessageEvent::Done { reason: DoneReason::Stop, message: msg },
                });
                events
            }
            None => vec![],
        }))
    })
}

#[tokio::test]
async fn 이미_내보낸_호출은_조용히_재샘플하지_않고_거절한다() {
    let mut h = harness(vec![]);
    let requests = Arc::new(AtomicUsize::new(0));
    h.cfg.stream_fn = streaming_escaped(vec![escaped_turn("e1"), assistant(vec![text("done")], StopReason::Stop)], requests.clone());
    let diagnostics = diagnostics_sink(&mut h);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(requests.load(Ordering::SeqCst), 2, "재샘플 없이 거절 결과 뒤 다음 요청");
    let texts = result_texts(&out);
    assert_eq!(texts.len(), 1);
    assert!(texts[0].2 && texts[0].1.contains("spelled printable text as \\uXXXX escapes"));
    // 도구 호출 이벤트가 이미 나갔으므로 `message_start`가 그 앞에 나갔다.
    let k = kinds(&events);
    let first_update = k.iter().position(|x| x == "message_update").unwrap();
    assert_eq!(k[first_update - 1], "message_start");
    // 재샘플 진단 없이 거절 진단만 남는다.
    let d = diagnostics.lock().unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].message, "agent: rejected a tool call whose arguments were \\uXXXX-escaped");
}

#[tokio::test]
async fn 호스트가_거절한_이스케이프_호출_이벤트는_나가지_않고_응답을_다시_뽑는다() {
    let mut h = harness(vec![]);
    h.cfg.reject_escaped_provisional = true;
    let requests = Arc::new(AtomicUsize::new(0));
    h.cfg.stream_fn = streaming_escaped(vec![escaped_turn("e1"), assistant(vec![text("done")], StopReason::Stop)], requests.clone());
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(requests.load(Ordering::SeqCst), 2, "거절된 응답은 재샘플한다");
    assert!(result_texts(&out).is_empty());
    // 이스케이프 블록의 갱신 이벤트는 하나도 나가지 않고, 버린 응답은 이력에 없다.
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::MessageUpdate { assistant_message_event: AssistantMessageEvent::ToolCallDelta { .. }, .. })));
    assert_eq!(assistant_messages(&out).len(), 1);
}

#[tokio::test]
async fn 저장된_메시지에는_일시_증거가_없다() {
    use gjc_core::{UnicodeEscapeEvidence, UnicodeEscapePosition};
    let evidence = UnicodeEscapeEvidence {
        positions: vec![UnicodeEscapePosition { offset: 7, scalar_tag: 1, path_tag: 2, in_key: false, value_ordinal: 0, value_offset: 1 }],
        total_positions: 1,
        truncated: false,
        malformed: false,
    };
    let with_evidence = |id: &str, stop: StopReason| {
        let mut m = escaped_turn(id);
        m.stop_reason = stop;
        if let AssistantContent::ToolCall(c) = &mut m.content[0] {
            c.escaped_unicode_argument_evidence = Some(evidence.clone());
        }
        m
    };
    // 예산을 쓰고 받아들여진 응답과 오류로 끝난 응답 모두에서 저장·방출 메시지의 증거를 벗긴다. 이스케이프 표지는 남는다.
    for responses in [vec![with_evidence("a", StopReason::ToolUse), with_evidence("b", StopReason::ToolUse), with_evidence("c", StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)], vec![with_evidence("a", StopReason::Error)]] {
        let (h, _) = detail_harness(responses);
        let (out, events) = run(&h.cfg, Cancel::new()).await;
        let calls: Vec<&ToolCall> = out.context.iter().filter_map(|m| if let Message::Assistant(a) = m { Some(a) } else { None }).flat_map(|a| a.tool_calls()).collect();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].escaped_unicode_argument_evidence.is_none());
        assert_eq!(calls[0].escaped_non_ascii_arguments, Some(true));
        for e in &events {
            if let AgentEvent::MessageEnd { message: Message::Assistant(a) } | AgentEvent::TurnEnd { message: Message::Assistant(a), .. } = e {
                assert!(a.tool_calls().all(|c| c.escaped_unicode_argument_evidence.is_none()));
            }
        }
        let json = serde_json::to_string(&out.context).unwrap();
        assert!(!json.contains("scalarTag") && !json.contains("valueOrdinal"));
    }
}

#[tokio::test]
async fn 악성_증거를_가진_호출은_인자를_해석할_수_없다는_이유로_거절한다() {
    use gjc_core::UnicodeEscapeEvidence;
    let mut m = escaped_turn("m");
    if let AssistantContent::ToolCall(c) = &mut m.content[0] {
        c.escaped_non_ascii_arguments = None;
        c.escaped_unicode_argument_evidence = Some(UnicodeEscapeEvidence { positions: vec![], total_positions: 0, truncated: false, malformed: true });
    }
    // 증거만 있어도 이스케이프 호출로 보고 재샘플한다(원본: 표지 없이 증거만 있어도 guarded).
    let (h, reqs) = detail_harness(vec![m.clone(), m.clone(), m, assistant(vec![text("done")], StopReason::Stop)]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 4);
    let texts = result_texts(&out);
    assert_eq!(texts.len(), 1);
    assert!(texts[0].1.contains("did not decode to a valid JSON object"), "{}", texts[0].1);
}

/// 인자 `x`를 표시 전용 필드로 밝힌 도구(원본 `displaySafeEscapedArgFields`, 예: ask의 질문 글).
struct DisplayTool;

impl AgentTool for DisplayTool {
    fn name(&self) -> &str {
        "disp"
    }
    fn description(&self) -> &str {
        "display"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","required":["x"],"properties":{"x":{"type":"string"}}})
    }
    fn display_safe_escaped_arg_fields(&self) -> &'static [&'static str] {
        &["x"]
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move { Ok(ToolResult::text(format!("shown:{}", args["x"].as_str().unwrap_or("")))) })
    }
}

#[tokio::test]
async fn 표시_전용_필드에만_떨어진_이스케이프는_재샘플_없이_실행하고_경고를_남긴다() {
    let raw = r#"{"x":"\uB9C8\uC9C0\uB9C9"}"#;
    let mut m = assistant(vec![AssistantContent::ToolCall(ToolCall {
        id: "d".into(),
        name: "disp".into(),
        arguments: serde_json::from_str(raw).unwrap(),
        escaped_non_ascii_arguments: Some(true),
        escaped_unicode_argument_evidence: gjc_ai::unicode_escape::collect_unicode_escape_evidence(raw),
        ..Default::default()
    })], StopReason::ToolUse);
    m.stop_reason = StopReason::ToolUse;
    let (mut h, reqs) = detail_harness(vec![m, assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.tools.push(Arc::new(DisplayTool));
    let diagnostics = diagnostics_sink(&mut h);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 2, "재샘플하지 않는다");
    assert_eq!(result_texts(&out), vec![("d".to_string(), "shown:마지막".to_string(), false)]);
    let d = diagnostics.lock().unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].message, "agent: executing a tool-call turn whose display-safe arguments were \\uXXXX-escaped");
    assert_eq!(d[0].context, json!({"mode":"in_loop","escapedToolCallCount":1,"escapedToolCallCountCapped":false}));
}

#[tokio::test]
async fn 무효_이스케이프_호출이_있으면_형제_호출은_건너뛴_결과를_먼저_받는다() {
    let turn = |n: usize| assistant(vec![escaped_call(&format!("e{n}")), call(&format!("ok{n}"), "fast", json!({"x":"a"}))], StopReason::ToolUse);
    let (h, reqs) = detail_harness(vec![turn(1), turn(2), turn(3), assistant(vec![text("done")], StopReason::Stop)]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(reqs.lock().unwrap().len(), 4);
    let texts = result_texts(&out);
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0], ("ok3".to_string(), "Skipped due to queued user message.".to_string(), true));
    assert_eq!((texts[1].0.as_str(), texts[1].2), ("e3", true));
    assert!(texts[1].1.starts_with("Tool call \"fast\" spelled printable text as"));
}

#[tokio::test]
async fn 재샘플은_논리_턴이_잡은_강제_도구_선택을_다시_쓴다() {
    let scope = Arc::new(SessionScope::new("s"));
    let (mut h, reqs) = detail_harness(vec![escaped_turn("e1"), literal_turn("ok"), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.scope = Some(scope.clone());
    // 대기 동작이 `resolve` 강제를 한 번 건다: 첫 논리 턴의 두 요청(재샘플 포함)이 쓰고, 다음 턴은 쓰지 않는다.
    scope.set_pending_action(gjc_core::PendingAction {
        label: "x".into(),
        source_tool: "ast_edit".into(),
        apply: Box::new(|| Box::pin(async { Ok(ToolResult::text("applied")) })),
    });
    let _ = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.iter().map(|r| r.tool_choice).collect::<Vec<_>>(), [Some(gjc_core::ToolChoice::Named("resolve")), Some(gjc_core::ToolChoice::Named("resolve")), None]);
}

#[tokio::test]
async fn 오형_복구_턴_안의_이스케이프_재샘플은_복구_모드를_그대로_둔다() {
    // 같은 오형 호출 2번 → 복구 턴. 복구 턴의 첫 응답이 이스케이프 호출이면 버리고 다시 요청하되 도구는 계속 꺼져 있고 프롬프트도 그대로다.
    let (h, reqs) = detail_harness(vec![bad_call(), bad_call(), escaped_turn("e"), assistant(vec![text("answer")], StopReason::Stop)]);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let reqs = reqs.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    for r in &reqs[2..4] {
        assert_eq!((r.tools, r.tool_choice, r.last_user.as_deref()), (0, Some(gjc_core::ToolChoice::None), Some(REPEATED_TOOL_FAILURE_RECOVERY_PROMPT)));
    }
    let last = *assistant_messages(&out).last().unwrap();
    assert_eq!(last.stop_reason, StopReason::Stop);
}

/// 실제 bash 도구 + Composer 모델: `cat foo` 호출이 정책에 거절되고, 그 오류가 루프의 차단 판별에 걸려 복구 턴이 돈다.
/// 같은 호출을 Composer가 아닌 모델로 하면 거절되지 않는다.
#[tokio::test]
async fn composer_모델이_cat을_부르면_실제_bash_정책이_거절하고_복구_턴이_돈다() {
    let (mut h, reqs) = detail_harness(vec![bash_call("a"), assistant(vec![text("switched to dedicated tools")], StopReason::Stop)]);
    h.cfg.model.id = "grok-composer-2.5-fast".into();
    h.cfg.model.provider = "grok-build".into();
    h.cfg.tools = vec![Arc::new(gjc_tools::bash::BashTool::default())];
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    {
        let reqs = reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].last_user.as_deref(), Some(COMPOSER_BASH_POLICY_RECOVERY_PROMPT));
        assert_eq!(reqs[1].tool_choice, Some(gjc_core::ToolChoice::Auto));
    }
    let blocked = out.context.iter().find_map(|m| if let Message::ToolResult(r) = m { Some(r) } else { None }).expect("도구 결과");
    assert!(blocked.is_error);
    assert_eq!(blocked.content.iter().map(|b| if let UserContentBlock::Text(t) = b { t.text.clone() } else { String::new() }).collect::<String>(), format_composer_bash_policy_error(ComposerBashPolicyToolSurface::Generic));

    // Composer가 아닌 모델은 같은 명령을 정책이 막지 않는다(없는 파일이라 셸 오류는 나지만 정책 문구는 아니다).
    // 실제 bash 도구는 내장 셸 사슬을 띄운다. 시험 실행 파일은 그 인자를 모르므로 같은 프로필의 gjcn을 쓴다.
    gjc_tools::shell_worker::use_worker_exe(gjc_tools::shell_worker::test_sibling_gjcn());
    let (mut h, reqs) = detail_harness(vec![bash_call("a"), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.tools = vec![Arc::new(gjc_tools::bash::BashTool::default())];
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let texts: Vec<String> = out.context.iter().filter_map(|m| if let Message::ToolResult(r) = m { Some(r.content.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.clone()) } else { None }).collect::<String>()) } else { None }).collect();
    assert!(texts.iter().all(|t| !t.contains("Composer bash policy")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("cat: a.txt")), "셸이 실제로 돌아 cat 오류를 낸다: {texts:?}");
    assert_eq!(reqs.lock().unwrap().iter().filter(|r| r.last_user.as_deref() == Some(COMPOSER_BASH_POLICY_RECOVERY_PROMPT)).count(), 0);
}

// ───────── beforeToolCall · afterToolCall (원본 agent-loop.ts:5712-5806) ─────────

/// 실행 횟수를 세는 도구(막힌 호출이 실행되지 않았는지 본다).
struct CountingTool {
    runs: Arc<AtomicUsize>,
    seen_args: Arc<Mutex<Vec<Value>>>,
}

impl AgentTool for CountingTool {
    fn name(&self) -> &str {
        "count"
    }
    fn description(&self) -> &str {
        "count"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","required":["x"],"properties":{"x":{"type":"string"}}})
    }
    fn execute<'a>(&'a self, _id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            self.seen_args.lock().unwrap().push(args);
            Ok(ToolResult::text("ran"))
        })
    }
}

fn counting_harness(responses: Vec<AssistantMessage>) -> (Harness, Arc<AtomicUsize>) {
    let mut h = harness(responses);
    let runs = Arc::new(AtomicUsize::new(0));
    h.cfg.tools = vec![Arc::new(CountingTool { runs: runs.clone(), seen_args: Arc::new(Mutex::new(Vec::new())) })];
    (h, runs)
}

fn before(f: impl Fn(&BeforeToolCallContext) -> Option<BeforeToolCallResult> + Send + Sync + 'static) -> BeforeToolCallHook {
    Arc::new(move |ctx| {
        let r = f(&ctx);
        Box::pin(async move { r })
    })
}

fn after(f: impl Fn(&AfterToolCallContext) -> Option<AfterToolCallResult> + Send + Sync + 'static) -> AfterToolCallHook {
    Arc::new(move |ctx| {
        let r = f(&ctx);
        Box::pin(async move { r })
    })
}

#[tokio::test]
async fn 훅이_막으면_도구는_실행되지_않고_사유가_오류_결과가_된다() {
    let (mut h, runs) = counting_harness(vec![assistant(vec![call("a", "count", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.before_tool_call = Some(before(|ctx| {
        assert_eq!((ctx.tool_call.id.as_str(), ctx.tool.name(), ctx.args["x"].as_str()), ("a", "count", Some("1")));
        Some(BeforeToolCallResult { block: true, reason: Some("not here".into()), abort_run: false })
    }));
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(result_texts(&out), [("a".to_string(), "not here".to_string(), true)]);
    let Some(Message::ToolResult(t)) = out.new_messages.iter().find(|m| matches!(m, Message::ToolResult(_))) else { panic!("도구 결과가 없다") };
    assert_eq!(t.details, Some(json!({"failureKind": "execution"})));
    // 시작은 합성되고(`nonDispatched`) 막힌 호출은 실행 중 이벤트 없이 끝난다. 막혀도 실행은 이어져 모델이 답한다.
    let start = events.iter().find_map(|e| if let AgentEvent::ToolExecutionStart { non_dispatched, .. } = e { Some(*non_dispatched) } else { None });
    assert_eq!(start, Some(true));
    assert!(!kinds(&events).contains(&"tool_execution_update".to_string()));
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(h.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn 사유가_없으면_기본_문구고_막지_않으면_실행된다() {
    let (mut h, runs) = counting_harness(vec![
        assistant(vec![call("a", "count", json!({"x":"1"}))], StopReason::ToolUse),
        assistant(vec![call("b", "count", json!({"x":"2"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    h.cfg.before_tool_call = Some(before(|ctx| (ctx.tool_call.id == "a").then(|| BeforeToolCallResult { block: true, ..Default::default() })));
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(result_texts(&out), [("a".to_string(), "Tool execution was blocked".to_string(), true), ("b".to_string(), "ran".to_string(), false)]);
}

#[tokio::test]
async fn 훅은_인자_검증을_통과한_호출에만_불린다() {
    let (mut h, _) = counting_harness(vec![assistant(vec![call("a", "count", json!({})), call("b", "nope", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    h.cfg.before_tool_call = Some(before(move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        None
    }));
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(result_texts(&out).iter().all(|(_, _, is_error)| *is_error));
}

#[tokio::test]
async fn abort_run으로_막으면_메시지가_aborted가_되고_뒤_호출은_중단_결과다() {
    let (mut h, runs) = counting_harness(vec![assistant(vec![call("a", "count", json!({"x":"1"})), call("b", "count", json!({"x":"2"}))], StopReason::ToolUse)]);
    h.cfg.before_tool_call = Some(before(|ctx| (ctx.tool_call.id == "a").then(|| BeforeToolCallResult { block: true, reason: Some("TTSR matched rule: r".into()), abort_run: true })));
    let parent = Cancel::new();
    let (out, events) = run(&h.cfg, parent.clone()).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    // 호출자의 취소 신호는 건드리지 않는다(호스트가 주입 뒤 이어 간다).
    assert!(!parent.is_cancelled());
    assert_eq!(out.reason, EndReason::Cancelled);
    // 끊김이 막힘 결과를 앞지른다(원본 실측): 막힌 호출도 뒤 호출과 같이 `aborted` 채움 결과다.
    assert_eq!(result_texts(&out), [("a".to_string(), "Tool execution was aborted.".to_string(), true), ("b".to_string(), "Tool execution was aborted.".to_string(), true)]);
    let Some(Message::ToolResult(t)) = out.new_messages.iter().find(|m| matches!(m, Message::ToolResult(_))) else { panic!("도구 결과가 없다") };
    assert_eq!(t.details, Some(json!({})));
    let starts: Vec<bool> = events.iter().filter_map(|e| if let AgentEvent::ToolExecutionStart { non_dispatched, .. } = e { Some(*non_dispatched) } else { None }).collect();
    assert_eq!(starts, [true, true]);
    // 채움 결과의 `message_end`는 `turn_end` 뒤로 간다.
    let order = kinds(&events);
    let turn_end = order.iter().position(|k| k == "turn_end").expect("turn_end");
    assert!(order[turn_end + 1..].iter().filter(|k| *k == "message_end").count() == 2);
    let assistants = assistant_messages(&out);
    assert_eq!((assistants[0].stop_reason, assistants[0].error_message.as_deref()), (StopReason::Aborted, Some("TTSR matched rule: r")));
    // 이미 나간 `message_end`는 호출 전 그대로, `turn_end`는 바뀐 메시지를 싣는다.
    let ended = events.iter().find_map(|e| match e {
        AgentEvent::MessageEnd { message: Message::Assistant(a) } => Some(a.stop_reason),
        _ => None,
    });
    assert_eq!(ended, Some(StopReason::ToolUse));
    let turn_end = events.iter().find_map(|e| if let AgentEvent::TurnEnd { message: Message::Assistant(a), .. } = e { Some(a.stop_reason) } else { None });
    assert_eq!(turn_end, Some(StopReason::Aborted));
}

#[tokio::test]
async fn 호출자가_취소하면_훅_뒤_호출은_시작하지_않는다() {
    let (mut h, runs) = counting_harness(vec![assistant(vec![call("a", "count", json!({"x":"1"}))], StopReason::ToolUse)]);
    let parent = Cancel::new();
    let p = parent.clone();
    h.cfg.before_tool_call = Some(before(move |_| {
        p.cancel();
        None
    }));
    let (out, _) = run(&h.cfg, parent).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(result_texts(&out)[0].1, "Tool call was cancelled before dispatch");
}

#[tokio::test]
async fn after_훅은_칸_단위로_덮어쓰고_없는_칸은_실행_결과를_둔다() {
    let (mut h, _) = counting_harness(vec![assistant(vec![call("a", "count", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.after_tool_call = Some(after(|ctx| {
        assert_eq!((ctx.tool_call.id.as_str(), ctx.is_error, ctx.args["x"].as_str()), ("a", false, Some("1")));
        Some(AfterToolCallResult { content: Some(vec![UserContentBlock::text("replaced")]), details: Some(json!({"k": 1})), is_error: None })
    }));
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(result_texts(&out), [("a".to_string(), "replaced".to_string(), false)]);
    let Some(Message::ToolResult(t)) = out.new_messages.iter().find(|m| matches!(m, Message::ToolResult(_))) else { panic!("도구 결과가 없다") };
    assert_eq!(t.details, Some(json!({"k": 1})));
    // 방출된 `tool_execution_end`도 덮어쓴 결과다.
    let end = events.iter().find_map(|e| if let AgentEvent::ToolExecutionEnd { result, is_error, .. } = e { Some((result.clone(), *is_error)) } else { None });
    assert_eq!(end, Some((json!({"content": [{"type": "text", "text": "replaced"}], "details": {"k": 1}}), false)));
}

#[tokio::test]
async fn after_훅은_오류_표지도_뒤집고_details만_고치면_내용은_그대로다() {
    let (mut h, _) = counting_harness(vec![assistant(vec![call("a", "count", json!({"x":"1"}))], StopReason::ToolUse), assistant(vec![text("done")], StopReason::Stop)]);
    h.cfg.after_tool_call = Some(after(|_| Some(AfterToolCallResult { is_error: Some(true), details: Some(json!({"why": "x"})), ..Default::default() })));
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(result_texts(&out), [("a".to_string(), "ran".to_string(), true)]);
}

#[tokio::test]
async fn after_훅은_검증_실패_막힘_도구_오류의_결과에도_불린다() {
    let (mut h, _) = counting_harness(vec![
        assistant(vec![call("bad", "count", json!({})), call("gone", "nope", json!({"x":"1"})), call("blocked", "count", json!({"x":"1"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    h.cfg.before_tool_call = Some(before(|ctx| (ctx.tool_call.id == "blocked").then(|| BeforeToolCallResult { block: true, reason: Some("no".into()), abort_run: false })));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    h.cfg.after_tool_call = Some(after(move |ctx| {
        s.lock().unwrap().push((ctx.tool_call.id.clone(), ctx.is_error, ctx.result.joined_text()));
        None
    }));
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|(_, is_error, _)| *is_error));
    assert!(seen.iter().any(|(id, _, text)| id == "blocked" && text == "no"));
    assert_eq!(result_texts(&out).len(), 3);
}

#[tokio::test]
async fn step_boundary_messages_delivered_before_next_llm_call_not_after_final_answer() {
    let (mut h, _) = counting_harness(vec![
        assistant(vec![call("c1", "count", json!({"x": "1"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let live = Arc::new(LiveConfig::default());
    let delivered = Arc::new(AtomicUsize::new(0));
    let d = delivered.clone();
    live.set_step_boundary_messages(Some(Arc::new(move || {
        let n = d.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            vec![Message::user_text("bg job finished")]
        } else {
            vec![Message::user_text("should not be polled after final answer")]
        }
    })));
    h.cfg.live = Some(live.clone());
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    // Polled only once (after tool step), never after final answer.
    assert_eq!(delivered.load(Ordering::SeqCst), 1);
    let seen = h.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    // Second LLM call sees [user, assistant, toolResult, user(boundary)].
    assert_eq!(seen[1], vec!["user", "assistant", "toolResult", "user"]);
}

#[tokio::test]
async fn step_boundary_messages_respect_steering_admission_fence() {
    let (mut h, _) = counting_harness(vec![
        assistant(vec![call("c1", "count", json!({"x": "1"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let live = Arc::new(LiveConfig::default());
    let polls = Arc::new(AtomicUsize::new(0));
    let p = polls.clone();
    live.set_steering_admission_fence(Some(Arc::new(|| true)));
    live.set_step_boundary_messages(Some(Arc::new(move || {
        p.fetch_add(1, Ordering::SeqCst);
        vec![Message::user_text("fenced")]
    })));
    h.cfg.live = Some(live);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(polls.load(Ordering::SeqCst), 0);
}

fn irc_message(peer: &str, text: &str) -> Message {
    Message::User(gjc_core::UserMessage {
        content: gjc_core::UserContent::Text(text.into()),
        synthetic: None,
        attribution: None,
        timestamp: 1,
        custom: Some(Box::new(gjc_core::CustomMeta {
            custom_type: "irc:incoming".into(),
            display: true,
            details: Some(json!({ "from": peer })),
        })),
        provider_payload: None,
    })
}

#[tokio::test]
async fn irc_only_steering_deferred_instead_of_interrupting_tools() {
    let mut h = harness(vec![
        assistant(vec![call("c1", "excl", json!({"x": "1"})), call("c2", "excl", json!({"x": "2"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let irc_queue = Arc::new(Mutex::new(vec![irc_message("alice", "ping")]));
    let requeued = Arc::new(Mutex::new(Vec::<Message>::new()));
    let q_take = irc_queue.clone();
    // Return IRC message only during tool execution (after first poll at loop start).
    let poll_count = Arc::new(AtomicUsize::new(0));
    let pc = poll_count.clone();
    h.cfg.steering = Some(Arc::new(move || {
        let n = pc.fetch_add(1, Ordering::SeqCst);
        if n == 1 {
            std::mem::take(&mut *q_take.lock().unwrap())
        } else {
            vec![]
        }
    }));
    let live = Arc::new(LiveConfig::default());
    let rq = requeued.clone();
    live.set_requeue_steering(Some(Arc::new(move |msgs| {
        rq.lock().unwrap().extend(msgs);
    })));
    h.cfg.live = Some(live);
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    // Both exclusive tools finished naturally instead of being skipped!
    assert_eq!(result_texts(&out), vec![("c1".into(), "ok:1".into(), false), ("c2".into(), "ok:2".into(), false)]);
    assert_eq!(requeued.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn irc_steering_without_requeue_labels_skipped_tool_with_peer() {
    let mut h = harness(vec![
        assistant(vec![call("c1", "excl", json!({"x": "1"})), call("c2", "excl", json!({"x": "2"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let poll_count = Arc::new(AtomicUsize::new(0));
    h.cfg.steering = Some(Arc::new(move || {
        if poll_count.fetch_add(1, Ordering::SeqCst) == 1 {
            vec![irc_message("bob", "hey")]
        } else {
            vec![]
        }
    }));
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(
        result_texts(&out),
        vec![
            ("c1".into(), "ok:1".into(), false),
            ("c2".into(), "Skipped due to queued incoming IRC message from bob.".into(), true),
        ]
    );
}

#[tokio::test]
async fn venice_deepseek_malformed_tool_call_retries_once_with_required_tool_choice() {
    let seen_choices = Arc::new(Mutex::new(Vec::<Option<gjc_core::ToolChoice>>::new()));
    let sc = seen_choices.clone();
    let attempt_num = Arc::new(AtomicUsize::new(0));
    let an = attempt_num.clone();
    let mut m = model();
    m.provider = "venice".into();
    m.id = "deepseek-v3".into();

    let mut bad = AssistantMessage::empty("openai-completions", "venice", "deepseek-v3");
    bad.stop_reason = StopReason::Error;
    bad.error_code = Some("venice_deepseek_malformed_tool_call".into());
    bad.error_message = Some("malformed DSML".into());
    let mut good = AssistantMessage::empty("openai-completions", "venice", "deepseek-v3");
    good.content = vec![text("recovered")];
    good.stop_reason = StopReason::Stop;
    good.usage = Usage { input: 1, output: 1, total_tokens: 2, ..Default::default() };

    let mut h = harness(vec![]);
    h.cfg.model = m;
    h.cfg.stream_fn = Arc::new(move |_m, _ctx, opts, _c| {
        sc.lock().unwrap().push(opts.tool_choice);
        let n = an.fetch_add(1, Ordering::SeqCst);
        let partial = Arc::new(AssistantMessage::empty("openai-completions", "venice", "deepseek-v3"));
        if n == 0 {
            let msg = bad.clone();
            Box::pin(futures::stream::iter(vec![
                AssistantMessageEvent::Start { partial: partial.clone() },
                AssistantMessageEvent::TextDelta { content_index: 0, delta: "leaked".into(), partial },
                AssistantMessageEvent::Error { reason: ErrorReason::Error, error: msg },
            ]))
        } else {
            let msg = good.clone();
            Box::pin(futures::stream::iter(vec![
                AssistantMessageEvent::Start { partial },
                AssistantMessageEvent::Done { reason: DoneReason::Stop, message: msg },
            ]))
        }
    });
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(attempt_num.load(Ordering::SeqCst), 2);
    assert_eq!(*seen_choices.lock().unwrap(), vec![None, Some(gjc_core::ToolChoice::Required)]);
    // Rejected Venice DeepSeek attempt was discarded from context/new_messages.
    assert_eq!(out.new_messages.len(), 2);
}

#[tokio::test]
async fn canonical_event_processor_acknowledges_and_aborts_on_error() {
    let (mut h, ran) = counting_harness(vec![
        assistant(vec![call("c1", "count", json!({"x": "1"}))], StopReason::ToolUse),
        assistant(vec![text("done")], StopReason::Stop),
    ]);
    let live = Arc::new(LiveConfig::default());
    let acked = Arc::new(AtomicUsize::new(0));
    let a = acked.clone();
    live.set_canonical_event_processor(Some(Arc::new(move |ev| {
        let a = a.clone();
        let is_assistant_end = matches!(ev, AgentEvent::MessageEnd { message: Message::Assistant(_) });
        Box::pin(async move {
            a.fetch_add(1, Ordering::SeqCst);
            if is_assistant_end {
                Err("session held".into())
            } else {
                Ok(())
            }
        })
    })));
    h.cfg.live = Some(live.clone());
    let (out, _) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Cancelled);
    // Tool call must NOT execute when canonical admission failed on assistant message_end.
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert!(acked.load(Ordering::SeqCst) >= 3);
    // History revision bumped for committed prompt + assistant message.
    assert!(live.history_revision() >= 2);
}

#[tokio::test]
async fn queue_signals_separate_arrival_and_queue_change_waiters() {
    let signals = Arc::new(AgentQueueSignals::new());
    let cancel = Cancel::new();

    let s1 = signals.clone();
    let c1 = cancel.clone();
    let follow_up_wait = tokio::spawn(async move { s1.wait_for_follow_up_arrival(&c1).await });

    let s2 = signals.clone();
    let c2 = cancel.clone();
    let change_wait = tokio::spawn(async move { s2.wait_for_queue_change(&c2).await });

    tokio::task::yield_now().await;
    // Queue change does NOT wake follow-up arrival waiter.
    signals.notify_queue_change();
    tokio::time::timeout(Duration::from_secs(1), change_wait).await.unwrap().unwrap();
    assert!(!follow_up_wait.is_finished());

    // Follow-up arrival wakes follow-up waiter immediately.
    signals.notify_follow_up_arrival();
    tokio::time::timeout(Duration::from_secs(1), follow_up_wait).await.unwrap().unwrap();
}

#[test]
fn json_byte_charging_and_otel_provider_mapping_and_api_key_resolution() {
    for sample in ["hello", "line1\nline2", "quote\"and\\slash", "한글 UTF-8 🚀", "\u{0000}\u{0007}\u{000b}\t\r\n"] {
        let encoded = serde_json::to_string(sample).unwrap();
        assert_eq!(json_string_encoded_bytes(sample), encoded.len(), "mismatch for {sample:?}");
    }
    let obj = json!({"a": [1, true, false, null, "한글\n\"x\""], "b": {"k": "\u{0001}"}});
    let exact = serde_json::to_string(&obj).unwrap().len();
    assert_eq!(json_value_bytes_within(&obj, exact), Some(exact));
    assert_eq!(json_value_bytes_within(&obj, exact - 1), None);

    // #8197: removed google-antigravity and google-gemini-cli pass through unchanged instead of gcp.gemini
    assert_eq!(map_provider_name_to_otel(Some("google")), Some("gcp.gemini"));
    assert_eq!(map_provider_name_to_otel(Some("google-vertex")), Some("gcp.vertex_ai"));
    assert_eq!(map_provider_name_to_otel(Some("amazon-bedrock")), Some("aws.bedrock"));
    assert_eq!(map_provider_name_to_otel(Some("openai-codex")), Some("openai"));
    assert_eq!(map_provider_name_to_otel(Some("xai")), Some("x_ai"));
    assert_eq!(map_provider_name_to_otel(Some("google-antigravity")), Some("google-antigravity"));
    assert_eq!(map_provider_name_to_otel(Some("google-gemini-cli")), Some("google-gemini-cli"));

    // #8100: ApiKeyResolution
    let bare = ApiKeyResolution::Bare("sk-1".into());
    assert_eq!(bare.api_key(), "sk-1");
    assert_eq!(bare.credential_id(), None);
    let resolved = ApiKeyResolution::Resolved(ResolvedApiKey { api_key: "sk-2".into(), credential_id: Some(42) });
    assert_eq!(resolved.api_key(), "sk-2");
    assert_eq!(resolved.credential_id(), Some(42));
}

#[tokio::test]
async fn provider_resolved_tool_calls_skip_local_execution_and_aborted_placeholders() {
    // 1. Completed message with only a provider-resolved tool call ends directly without running local tools.
    let mut pr_call = ToolCall { id: "pr-1".into(), name: "count".into(), arguments: json!({"x": "1"}), ..Default::default() };
    pr_call.provider_resolved = true;
    let mut done_msg = assistant(vec![AssistantContent::ToolCall(pr_call.clone()), text("finished remotely")], StopReason::Stop);
    done_msg.usage = Usage { input: 1, output: 1, total_tokens: 2, ..Default::default() };

    let (h, ran) = counting_harness(vec![done_msg]);
    let (out, events) = run(&h.cfg, Cancel::new()).await;
    assert_eq!(out.reason, EndReason::Completed);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert!(events.iter().all(|e| !matches!(e, AgentEvent::ToolExecutionStart { .. })));

    // 2. Aborted message with a provider-resolved tool call does NOT synthesize an aborted placeholder ToolResult.
    let mut err_msg = assistant(vec![AssistantContent::ToolCall(pr_call)], StopReason::Aborted);
    err_msg.error_message = Some("interrupted".into());
    let (h2, ran2) = counting_harness(vec![err_msg]);
    let (out2, events2) = run(&h2.cfg, Cancel::new()).await;
    assert_eq!(out2.reason, EndReason::Cancelled);
    assert_eq!(ran2.load(Ordering::SeqCst), 0);
    let turn_end_results = events2.iter().find_map(|e| match e {
        AgentEvent::TurnEnd { tool_results, .. } => Some(tool_results.len()),
        _ => None,
    });
    assert_eq!(turn_end_results, Some(0));
}

#[tokio::test]
async fn aborted_assistant_message_preserves_credential_id_only_when_partial_arrived() {
    // Case A: partial arrived before stream closed -> synthesized aborted message keeps credential_id.
    let mut h_a = harness(vec![]);
    h_a.cfg.options.credential_id = Some(77);
    h_a.cfg.stream_fn = Arc::new(|_m, _c, opts, cancel| {
        assert_eq!(opts.credential_id, Some(77));
        let mut partial = AssistantMessage::empty("anthropic-messages", "anthropic", "m");
        partial.credential_id = opts.credential_id;
        cancel.cancel();
        Box::pin(futures::stream::iter(vec![AssistantMessageEvent::Start { partial: Arc::new(partial) }]))
    });
    let (out_a, _) = run(&h_a.cfg, Cancel::new()).await;
    let assistant_a = out_a.new_messages.iter().find_map(|m| match m {
        Message::Assistant(a) => Some(a),
        _ => None,
    }).expect("assistant message");
    assert_eq!(assistant_a.stop_reason, StopReason::Aborted);
    assert_eq!(assistant_a.credential_id, Some(77));

    // Case B: no partial ever arrived -> synthesized aborted message stays unattributed (credential_id: None).
    let mut h_b = harness(vec![]);
    h_b.cfg.options.credential_id = Some(77);
    h_b.cfg.stream_fn = Arc::new(|_m, _c, opts, cancel| {
        assert_eq!(opts.credential_id, Some(77));
        cancel.cancel();
        Box::pin(futures::stream::empty())
    });
    let (out_b, _) = run(&h_b.cfg, Cancel::new()).await;
    let assistant_b = out_b.new_messages.iter().find_map(|m| match m {
        Message::Assistant(a) => Some(a),
        _ => None,
    }).expect("assistant message");
    assert_eq!(assistant_b.stop_reason, StopReason::Aborted);
    assert_eq!(assistant_b.credential_id, None);
}
