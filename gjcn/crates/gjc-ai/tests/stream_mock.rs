//! `gjc_ai::stream` 종단 간 테스트. 손으로 짠 HTTP/1.1 모의 서버(청크 SSE)를 상대로 정상, 429 재시도, 400 본문,
//! 스트림 중간 끊김, 취소, 키 누락 경로를 검증한다. 네트워크는 127.0.0.1만 쓴다.

use futures::StreamExt;
use gjc_ai::{default_client, stream};
use gjc_core::{
    Api, AssistantMessage, AssistantMessageEvent as E, Cancel, Context, Message, Model, ModelCost, StopReason, StreamOptions,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy)]
enum End {
    Finish,
    Cut,
    Hang,
}

#[derive(Clone)]
enum Reply {
    Sse { chunks: Vec<&'static str>, end: End },
    Status { code: u16, headers: Vec<(&'static str, &'static str)>, body: &'static str },
}

const DELTA_HEL: &str = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n";
const DELTA_LO: &str = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n";
const FINISH: &str = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\ndata: [DONE]\n\n";

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

async fn read_request(sock: &mut TcpStream) -> bool {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(end) = header_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            if buf.len() >= end + len {
                return true;
            }
        }
        let n = sock.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            return false;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn handle(mut sock: TcpStream, reply: Reply) {
    if !read_request(&mut sock).await {
        return;
    }
    match reply {
        Reply::Status { code, headers, body } => {
            let mut head = format!("HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(body.as_bytes()).await;
            let _ = sock.flush().await;
        }
        Reply::Sse { chunks, end } => {
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes()).await;
            for c in chunks {
                let _ = sock.write_all(format!("{:x}\r\n{c}\r\n", c.len()).as_bytes()).await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            match end {
                End::Finish => {
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                    let _ = sock.flush().await;
                }
                End::Cut => {}
                End::Hang => tokio::time::sleep(Duration::from_secs(60)).await,
            }
        }
    }
}

/// 연결마다 `replies`를 차례로 쓴다(넘치면 마지막 것을 반복). 반환값은 `baseUrl`과 연결 횟수 카운터.
async fn serve(replies: Vec<Reply>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("바인드 실패");
    let addr = listener.local_addr().expect("주소 조회 실패");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { return };
            let idx = counter.fetch_add(1, Ordering::SeqCst);
            if let Some(r) = replies.get(idx).or(replies.last()).cloned() {
                tokio::spawn(handle(sock, r));
            }
        }
    });
    (format!("http://{addr}/v1"), hits)
}

fn model(base_url: String) -> Model {
    Model {
        id: "mock-model".into(),
        name: "mock".into(),
        api: Api::OpenAiCompletions,
        provider: "mock".into(),
        base_url,
        reasoning: false,
        input: vec!["text".into()],
        cost: ModelCost { input: 1.0, output: 2.0, cache_read: 0.0, cache_write: 0.0 },
        context_window: 100_000,
        max_tokens: 4096,
        headers: Default::default(),
        compat: serde_json::Value::Null,
        thinking: None,
        wire_model_id: None,
        max_tokens_configured: false,
        apply_patch_tool_type: None, is_oauth: false, long_context_pricing: None, cache_retention: None, stream_idle_timeout_ms: None, request_transform: None, context_promotion_target: None,
    }
}

fn context() -> Context {
    Context { system_prompt: vec!["sys".into()], messages: vec![Message::user_text("hi")], tools: None }
}

fn options() -> StreamOptions {
    StreamOptions { api_key: Some("test-key".into()), ..Default::default() }
}

async fn run(m: &Model, opts: &StreamOptions) -> Vec<E> {
    let fut = stream(&default_client(), m, &context(), opts, Cancel::new()).collect::<Vec<_>>();
    tokio::time::timeout(Duration::from_secs(20), fut).await.expect("스트림이 제한 시간 안에 끝나지 않았다")
}

fn final_message(events: &[E]) -> AssistantMessage {
    let last = events.last().cloned().expect("이벤트가 비었다");
    assert_eq!(events.iter().filter(|e| e.is_terminal()).count(), 1, "종결 이벤트는 정확히 하나");
    assert!(matches!(events.first(), Some(E::Start { .. })), "첫 이벤트는 Start");
    assert_eq!(events.iter().filter(|e| matches!(e, E::Start { .. })).count(), 1, "Start는 한 번만");
    last.into_final().expect("마지막 이벤트가 종결이 아니다")
}

/// 응답을 받기 전에 끝난 요청: `Start` 없이 오류 이벤트 하나만 나온다(원본 프로바이더는 응답을 받은 뒤에야 `start`를 낸다).
fn request_failure_message(events: &[E]) -> AssistantMessage {
    assert_eq!(events.len(), 1, "요청 단계의 실패는 이벤트 하나: {events:?}");
    assert!(matches!(events.first(), Some(E::Error { .. })));
    events.first().cloned().and_then(E::into_final).expect("오류 이벤트에 메시지가 있어야 한다")
}

#[tokio::test]
async fn normal_stream_completes() {
    let (base, hits) = serve(vec![Reply::Sse { chunks: vec![DELTA_HEL, DELTA_LO, FINISH], end: End::Finish }]).await;
    let events = run(&model(base), &options()).await;
    let msg = final_message(&events);
    assert!(matches!(events.last(), Some(E::Done { .. })));
    assert_eq!(msg.text(), "hello");
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!((msg.usage.input, msg.usage.output, msg.usage.total_tokens), (3, 2, 5));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(events.iter().any(|e| matches!(e, E::TextDelta { delta, .. } if delta == "hel")));
}

const RESPONSES_ITEM: &str = "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"msg_1\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello\",\"annotations\":[]}]}}\n\n";
const RESPONSES_DONE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5}}}\n\n";

#[tokio::test]
async fn responses_응답을_끝까지_받아야_세션_상태가_덥혀진다() {
    let state = gjc_core::ProviderSessionState::new();
    let opts = StreamOptions { provider_state: Some(state.clone()), ..options() };
    let key = "openai-responses:mock";
    // 끝 이벤트 없이 끊긴 응답은 덥히지 않는다.
    let (base, _) = serve(vec![Reply::Sse { chunks: vec![RESPONSES_ITEM], end: End::Finish }]).await;
    let mut m = model(base);
    m.api = Api::OpenAiResponses;
    let events = run(&m, &opts).await;
    assert!(matches!(events.last(), Some(E::Error { .. })));
    assert!(final_message(&events).extra.get("providerPayload").is_none());
    assert!(!state.is_warmed(key));
    // 끝까지 받으면 덥혀지고, 끝난 출력 항목이 메시지에 실린다.
    let (base, _) = serve(vec![Reply::Sse { chunks: vec![RESPONSES_ITEM, RESPONSES_DONE], end: End::Finish }]).await;
    m.base_url = base;
    let events = run(&m, &opts).await;
    let msg = final_message(&events);
    assert!(matches!(events.last(), Some(E::Done { .. })));
    assert_eq!(msg.text(), "hello");
    assert_eq!(msg.extra["providerPayload"]["items"][0]["id"], "msg_1");
    assert!(state.is_warmed(key));
}

#[tokio::test]
async fn retries_429_then_succeeds() {
    let (base, hits) = serve(vec![
        Reply::Status { code: 429, headers: vec![("retry-after-ms", "20")], body: "{\"error\":{\"message\":\"slow down\"}}" },
        Reply::Sse { chunks: vec![DELTA_HEL, DELTA_LO, FINISH], end: End::Finish },
    ])
    .await;
    let events = run(&model(base), &options()).await;
    let msg = final_message(&events);
    assert_eq!(msg.text(), "hello");
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "429 한 번 뒤 재시도로 성공해야 한다");
}

/// 원본 `startTime`은 stream 호출에 들어올 때 한 번 잡는다: 재시도 대기와 응답 머리 전 시간도 `duration`·`ttft`에 든다.
#[tokio::test]
async fn duration과_ttft는_재시도를_지나도_호출_시작부터_잰다() {
    let (base, _) = serve(vec![
        Reply::Status { code: 429, headers: vec![("retry-after-ms", "300")], body: "{\"error\":{\"message\":\"slow down\"}}" },
        Reply::Sse { chunks: vec![DELTA_HEL, DELTA_LO, FINISH], end: End::Finish },
    ])
    .await;
    let msg = final_message(&run(&model(base), &options()).await);
    let (duration, ttft) = (msg.duration.expect("duration"), msg.ttft.expect("ttft"));
    assert!(ttft >= 300, "ttft {ttft}ms에 재시도 대기 300ms가 빠졌다");
    assert!(duration >= ttft + 15, "duration {duration}ms는 첫 토큰 {ttft}ms 뒤 청크 간격만큼 길어야 한다");
}

#[tokio::test]
async fn http_400_becomes_error_event_without_retry() {
    let (base, hits) = serve(vec![Reply::Status {
        code: 400,
        headers: vec![],
        body: "{\"error\":{\"message\":\"bad input\",\"type\":\"invalid_request_error\"}}",
    }])
    .await;
    let events = run(&model(base), &options()).await;
    let msg = request_failure_message(&events);
    assert!(matches!(events.last(), Some(E::Error { .. })));
    assert_eq!(msg.stop_reason, StopReason::Error);
    assert_eq!(msg.error_status, Some(400));
    // Chat Completions는 SDK 문구 다음 줄에 본문에서 뽑은 줄을 붙인다(실측 `parity/out/stability-orig.json`).
    assert_eq!(msg.error_message.as_deref(), Some("400 bad input\nbad input (type=invalid_request_error)"));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "400은 재시도하지 않는다");
}

#[tokio::test]
async fn http_400은_보낸_요청을_덤프하고_경로를_문구에_붙인다() {
    let dir = tempfile::tempdir().unwrap();
    let dumps = dir.path().join("http-400-requests");
    let body = "{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"refused\"}}";
    let (base, _) = serve(vec![Reply::Status { code: 400, headers: vec![], body }]).await;
    let mut m = model(base.clone());
    m.api = Api::AnthropicMessages;
    let opts = StreamOptions { http_400_dump_dir: Some(dumps.clone()), ..options() };
    let msg = request_failure_message(&run(&m, &opts).await);
    let text = msg.error_message.expect("오류 문구");
    let lines: Vec<&str> = text.split('\n').collect();
    // Anthropic은 본문을 통째로 싣는다(실측 `parity/compaction_probe.py` sumfail).
    assert_eq!(lines.first().copied(), Some(format!("400 {body}").as_str()));
    let path = lines.get(1).and_then(|l| l.strip_prefix("raw-http-request=")).expect("둘째 줄은 덤프 경로");
    assert!(lines.get(2).is_some_and(|l| l.starts_with("note: this local file is for your own debugging")));
    let dump: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!((dump["provider"].as_str(), dump["api"].as_str(), dump["method"].as_str()), (Some("mock"), Some("anthropic-messages"), Some("POST")));
    // 모의 서버의 주소는 `/v1`로 끝난다. 덤프에는 요청을 보낸 주소가 적힌다.
    assert_eq!(dump["url"].as_str(), Some(format!("{base}/messages").as_str()));
    assert_eq!(dump["body"]["messages"][0]["role"], "user");
    assert!(dump.get("headers").is_none(), "Anthropic 덤프에는 헤더가 없다");
    assert!(!std::fs::read_to_string(path).unwrap().contains("test-key"), "덤프에 키가 없어야 한다");
}

#[tokio::test]
async fn http_error_without_body_uses_status_wording() {
    let (base, _) = serve(vec![Reply::Status { code: 401, headers: vec![], body: "" }]).await;
    let msg = request_failure_message(&run(&model(base), &options()).await);
    assert_eq!(msg.error_message.as_deref(), Some("401 status code (no body)"));
    assert_eq!(msg.error_status, Some(401));
}

#[tokio::test]
async fn disconnect_mid_stream_keeps_partial_and_errors() {
    let (base, hits) = serve(vec![Reply::Sse { chunks: vec![DELTA_HEL], end: End::Cut }]).await;
    let mut opts = options();
    opts.request_max_retries = Some(0);
    let events = run(&model(base), &opts).await;
    let msg = final_message(&events);
    assert!(matches!(events.last(), Some(E::Error { .. })));
    assert_eq!(msg.stop_reason, StopReason::Error);
    assert_eq!(msg.text(), "hel", "끊기기 전까지 받은 내용은 보존한다");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "콘텐츠가 나간 뒤에는 재시도하지 않는다");
}

#[tokio::test]
async fn cancel_ends_with_aborted_error() {
    let (base, _) = serve(vec![Reply::Sse { chunks: vec![DELTA_HEL], end: End::Hang }]).await;
    let m = model(base);
    let cancel = Cancel::new();
    let mut s = stream(&default_client(), &m, &context(), &options(), cancel.clone());
    let mut events: Vec<E> = Vec::new();
    let collect = async {
        while let Some(ev) = s.next().await {
            let is_delta = matches!(ev, E::TextDelta { .. });
            events.push(ev);
            if is_delta {
                cancel.cancel();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), collect).await.expect("취소 후 스트림이 끝나지 않았다");
    let msg = final_message(&events);
    assert!(matches!(events.last(), Some(E::Error { reason: gjc_core::ErrorReason::Aborted, .. })));
    assert_eq!(msg.stop_reason, StopReason::Aborted);
    assert_eq!(msg.error_message.as_deref(), Some("Request was aborted"));
    assert_eq!(msg.text(), "hel");
}

#[tokio::test]
async fn already_cancelled_never_hits_the_server() {
    let (base, hits) = serve(vec![Reply::Sse { chunks: vec![FINISH], end: End::Finish }]).await;
    let cancel = Cancel::new();
    cancel.cancel();
    let events = stream(&default_client(), &model(base), &context(), &options(), cancel).collect::<Vec<_>>().await;
    let msg = request_failure_message(&events);
    assert_eq!(msg.stop_reason, StopReason::Aborted);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_api_key_is_an_error_event() {
    let (base, hits) = serve(vec![Reply::Sse { chunks: vec![FINISH], end: End::Finish }]).await;
    let events = run(&model(base), &StreamOptions::default()).await;
    let msg = request_failure_message(&events);
    assert_eq!(msg.stop_reason, StopReason::Error);
    assert_eq!(
        msg.error_message.as_deref(),
        Some("OpenAI API key is required. Set OPENAI_API_KEY environment variable or pass it as an argument.")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

fn tool_context() -> Context {
    let tool = gjc_core::ToolSpec {
        name: "yield".into(),
        description: "끝".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        ..Default::default()
    };
    Context { system_prompt: vec!["sys".into()], messages: vec![Message::user_text("hi")], tools: Some(vec![tool]) }
}

const FORCED_REJECT: &str = "{\"error\":{\"message\":\"This model does not support forced tool choice\",\"type\":\"invalid_request_error\"}}";

#[tokio::test]
async fn 강제_도구_선택이_거절되면_선택을_빼고_다시_보낸다() {
    let (base, hits) = serve(vec![
        Reply::Status { code: 400, headers: vec![], body: FORCED_REJECT },
        Reply::Sse { chunks: vec![DELTA_HEL, DELTA_LO, FINISH], end: End::Finish },
    ])
    .await;
    let m = model(base);
    let opts = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Required), ..options() };
    let fut = stream(&default_client(), &m, &tool_context(), &opts, Cancel::new()).collect::<Vec<_>>();
    let events = tokio::time::timeout(Duration::from_secs(20), fut).await.expect("제한 시간 초과");
    assert_eq!(final_message(&events).text(), "hello");
    assert_eq!(hits.load(Ordering::SeqCst), 2, "거절 한 번 뒤 강제 선택 없이 성공해야 한다");
    // 이 모델은 이 프로세스에서 `auto`까지만 보낸다.
    assert_eq!(gjc_ai::tool_choice::resolve_tool_choice(&m, Some(gjc_core::ToolChoice::Required)), None);

    // 강제가 아닌 선택이면 같은 거절도 다시 보내지 않는다.
    let (base, hits) = serve(vec![Reply::Status { code: 400, headers: vec![], body: FORCED_REJECT }]).await;
    let m = model(base);
    let opts = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Auto), ..options() };
    let fut = stream(&default_client(), &m, &tool_context(), &opts, Cancel::new()).collect::<Vec<_>>();
    let events = tokio::time::timeout(Duration::from_secs(20), fut).await.expect("제한 시간 초과");
    assert_eq!(request_failure_message(&events).error_status, Some(400));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// 원본 `fallbackManaged`(stream.ts 742): 관리형 폴백 시도는 고침 재전송도, 일시 오류 재시도도 하지 않고 사슬에 맡긴다.
#[tokio::test]
async fn 관리형_폴백_시도는_고침도_재시도도_하지_않는다() {
    let (base, hits) = serve(vec![
        Reply::Status { code: 400, headers: vec![], body: FORCED_REJECT },
        Reply::Sse { chunks: vec![DELTA_HEL, DELTA_LO, FINISH], end: End::Finish },
    ])
    .await;
    let mut m = model(base);
    m.id = "managed-model".into();
    let opts = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Required), fallback_managed: true, ..options() };
    let fut = stream(&default_client(), &m, &tool_context(), &opts, Cancel::new()).collect::<Vec<_>>();
    let events = tokio::time::timeout(Duration::from_secs(20), fut).await.expect("제한 시간 초과");
    assert_eq!(request_failure_message(&events).error_status, Some(400));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "관리형이면 강제 선택을 빼고 다시 보내지 않는다");

    let (base, hits) = serve(vec![
        Reply::Status { code: 429, headers: vec![], body: "{\"error\":{\"message\":\"slow down\"}}" },
        Reply::Sse { chunks: vec![DELTA_HEL, DELTA_LO, FINISH], end: End::Finish },
    ])
    .await;
    let m = model(base);
    let opts = StreamOptions { fallback_managed: true, ..options() };
    let fut = stream(&default_client(), &m, &tool_context(), &opts, Cancel::new()).collect::<Vec<_>>();
    let events = tokio::time::timeout(Duration::from_secs(20), fut).await.expect("제한 시간 초과");
    assert_eq!(request_failure_message(&events).error_status, Some(429));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "관리형이면 429도 사슬에 맡긴다");
}

/// 원본 Codex `tryRetryWithoutForcedToolChoice`·`tryRetryCodexProviderError`: 내용 전 SSE 오류 이벤트의 복구.
#[tokio::test]
async fn codex_sse_오류_이벤트는_선택을_빼거나_다시_보낸다() {
    const NAMED_MISSING: &str = "data: {\"type\":\"error\",\"code\":\"invalid_request_error\",\"message\":\"Tool choice 'yield' not found in 'tools' parameter.\"}\n\n";
    const SERVER: &str = "data: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"boom\"}\n\n";
    for (first, choice) in [(NAMED_MISSING, Some(gjc_core::ToolChoice::Named("yield"))), (SERVER, None)] {
        let (base, hits) = serve(vec![
            Reply::Sse { chunks: vec![first], end: End::Finish },
            Reply::Sse { chunks: vec![RESPONSES_ITEM, RESPONSES_DONE], end: End::Finish },
        ])
        .await;
        let mut m = model(base);
        m.api = Api::OpenAiCodexResponses;
        // 선택 상한은 모델별 프로세스 등록부에 남으므로 사례마다 다른 id를 쓴다.
        m.id = if choice.is_some() { "codex-named".into() } else { "codex-server".into() };
        let opts = StreamOptions { tool_choice: choice, ..options() };
        let fut = stream(&default_client(), &m, &tool_context(), &opts, Cancel::new()).collect::<Vec<_>>();
        let events = tokio::time::timeout(Duration::from_secs(20), fut).await.expect("제한 시간 초과");
        assert_eq!(final_message(&events).text(), "hello");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }
}

const RESPONSES_REJECT: &str = "{\"error\":{\"message\":\"tool_choice 'required' is not supported with this model\",\"type\":\"invalid_request_error\"}}";
const GOOGLE_HELLO: &str = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hello\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2,\"totalTokenCount\":5}}\n\n";

#[tokio::test]
async fn responses와_google도_강제_선택_거절_뒤_선택을_빼고_다시_보낸다() {
    for (api, reject, ok) in [
        (Api::OpenAiResponses, RESPONSES_REJECT, vec![RESPONSES_ITEM, RESPONSES_DONE]),
        (Api::GoogleGenerativeAi, "{\"error\":{\"code\":400,\"message\":\"This model does not support forced tool choice.\",\"status\":\"INVALID_ARGUMENT\"}}", vec![GOOGLE_HELLO]),
    ] {
        let (base, hits) = serve(vec![Reply::Status { code: 400, headers: vec![], body: reject }, Reply::Sse { chunks: ok, end: End::Finish }]).await;
        let mut m = model(base);
        m.api = api;
        m.provider = format!("mock-{api:?}");
        let opts = StreamOptions { tool_choice: Some(gjc_core::ToolChoice::Required), ..options() };
        let fut = stream(&default_client(), &m, &tool_context(), &opts, Cancel::new()).collect::<Vec<_>>();
        let events = tokio::time::timeout(Duration::from_secs(20), fut).await.expect("제한 시간 초과");
        let last = events.last().cloned().and_then(E::into_final).expect("종결 이벤트");
        assert_eq!(last.text(), "hello", "{api:?}: {:?}", last.error_message);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "{api:?}");
        assert_eq!(gjc_ai::tool_choice::resolve_tool_choice(&m, Some(gjc_core::ToolChoice::Required)), None, "{api:?}");
    }
}

const ROLE_ONLY: &str = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n";
const NETWORK_ERROR: &str = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"network_error\"}]}\n\n";

#[tokio::test]
async fn completions_내용_전_network_error는_다시_받는다() {
    // 내용 전 network_error: 잡아 둔 청크를 버리고 2초 뒤 다시 보낸다.
    let (base, hits) = serve(vec![
        Reply::Sse { chunks: vec![ROLE_ONLY, NETWORK_ERROR, DELTA_HEL], end: End::Finish },
        Reply::Sse { chunks: vec![ROLE_ONLY, DELTA_HEL, DELTA_LO, FINISH], end: End::Finish },
    ])
    .await;
    let events = run(&model(base), &options()).await;
    let msg = final_message(&events);
    assert_eq!((msg.text(), msg.stop_reason), ("hello".to_string(), StopReason::Stop));
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 예산 0: 그 자리에서 닫고 finish_reason 오류로 끝난다(뒤 청크는 읽지 않는다).
    let (base, hits) = serve(vec![Reply::Sse { chunks: vec![ROLE_ONLY, NETWORK_ERROR, DELTA_HEL, FINISH], end: End::Finish }]).await;
    let opts = StreamOptions { stream_max_retries: Some(0), ..options() };
    let msg = final_message(&run(&model(base), &opts).await);
    assert_eq!(msg.stop_reason, StopReason::Error);
    assert_eq!(msg.error_message.as_deref(), Some("Provider finish_reason: network_error"));
    assert_eq!(msg.text(), "");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 글이 이미 나왔으면 다시 보내지 않는다.
    let (base, hits) = serve(vec![Reply::Sse { chunks: vec![DELTA_HEL, NETWORK_ERROR], end: End::Finish }]).await;
    let msg = final_message(&run(&model(base), &options()).await);
    assert_eq!((msg.text(), msg.stop_reason), ("hel".to_string(), StopReason::Error));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
