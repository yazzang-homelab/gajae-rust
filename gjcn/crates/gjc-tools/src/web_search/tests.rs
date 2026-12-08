use super::chain::{ActiveModel, Provider, SearchSettings, resolve_chain};
use super::*;

fn ids(chain: &[Provider]) -> Vec<&str> {
    chain.iter().map(Provider::id).collect()
}

fn model(provider: &str, id: &str, api: &str, base: &str, key: Option<&str>) -> ActiveModel {
    ActiveModel { provider: provider.into(), model_id: id.into(), api: api.into(), base_url: base.into(), api_key: key.map(str::to_string), ..ActiveModel::default() }
}

#[test]
fn 모델이_없으면_사슬은_덕덕고뿐이다() {
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), None)), ["duckduckgo"]);
}

#[test]
fn 자격이_있는_사용자_정의_모델은_openai_compatible이_먼저다() {
    let m = model("mock", "m", "openai-completions", "http://127.0.0.1:1/v1", Some("sk"));
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&m))), ["openai-compatible", "duckduckgo"]);
    let no_key = model("mock", "m", "openai-completions", "http://127.0.0.1:1/v1", None);
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&no_key))), ["duckduckgo"]);
    let mut off = m.clone();
    off.web_search = Some("off".into());
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&off))), ["duckduckgo"]);
    let anthropic = model("mock", "claude-x", "anthropic-messages", "http://x", Some("k"));
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&anthropic))), ["anthropic", "duckduckgo"], "claude 계열 모델은 키만 있으면 anthropic을 먼저 시도한다");
}

#[test]
fn 강제_공급자는_모델_규칙을_건너뛴다() {
    let m = model("mock", "m", "openai-completions", "http://127.0.0.1:1/v1", Some("sk"));
    let s = SearchSettings { preferred: "duckduckgo".into(), ..SearchSettings::default() };
    assert_eq!(ids(&resolve_chain(&s, Some(&m))), ["duckduckgo"]);
    let s = SearchSettings { fallback: vec!["insane".into(), "openai-compatible".into(), "duckduckgo".into()], ..SearchSettings::default() };
    assert_eq!(ids(&resolve_chain(&s, Some(&m))), ["openai-compatible", "insane", "duckduckgo"], "대체 목록의 내부 어댑터 id는 무시한다");
}

#[test]
fn 올해로_바꾸는_것은_202x_네_자리뿐이다() {
    assert_eq!(rewrite_years("best of 2023 and 2029 vs 20245 and 2030", 2026), "best of 2026 and 2026 vs 20265 and 2030");
}

#[test]
fn 결과_글은_원본_모양이다() {
    let r = SearchResponse {
        provider: "x".into(),
        answer: Some("답".into()),
        sources: vec![Source { title: "t".into(), url: "https://a".into(), snippet: Some("s".repeat(300)), age_seconds: Some(90_000), ..Source::default() }, Source { title: "u".into(), url: "https://b".into(), published_date: Some("2024".into()), ..Source::default() }],
        ..SearchResponse::default()
    };
    let text = format_response(&r);
    assert!(text.starts_with("<untrusted-content>\n답\n\n## Sources\n2 sources\n[1] t (1d ago)\n    https://a\n    "), "{text}");
    assert!(text.contains(&format!("{}…\n[2] u (2024)\n    https://b", "s".repeat(239))), "{text}");
}

#[test]
fn 상태_글은_꼬리_2000자만_남긴다() {
    let long = "가".repeat(2500);
    let framed = frame_status(&long);
    assert_eq!(framed, format!("<untrusted-content>\n{}\n</untrusted-content>", "가".repeat(2000)));
}

#[test]
fn keenable_is_configurable_keyless_and_labeled() {
    assert_eq!(label_of("keenable"), "Keenable");
    let s = SearchSettings { preferred: "keenable".into(), ..SearchSettings::default() };
    assert_eq!(ids(&resolve_chain(&s, None)), ["keenable", "duckduckgo"]);
    let s = SearchSettings { fallback: vec!["keenable".into()], ..SearchSettings::default() };
    assert_eq!(ids(&resolve_chain(&s, None)), ["keenable", "duckduckgo"]);
}

#[test]
fn gemini_drops_antigravity_and_gemini_cli_and_codex_model_prefs_updated() {
    assert_eq!(providers::CODEX_DEFAULT_MODEL_PREFERENCES, ["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-luna"]);
    // google-antigravity and google-gemini-cli are no longer mapped to gemini web search.
    let ag = model("google-antigravity", "gemini-2.5-flash", "google-gemini-cli", "https://daily-cloudcode-pa.googleapis.com", Some("k"));
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&ag))), ["duckduckgo"]);
    let gcli = model("google-gemini-cli", "gemini-2.5-flash", "google-gemini-cli", "https://cloudcode-pa.googleapis.com", Some("k"));
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&gcli))), ["duckduckgo"]);
    // Standard Generative Language google model still resolves to gemini via active context credentials.
    let gl = model("google", "gemini-2.5-flash", "google-generative-ai", "https://generativelanguage.googleapis.com", Some("k"));
    assert_eq!(ids(&resolve_chain(&SearchSettings::default(), Some(&gl))), ["gemini", "duckduckgo"]);
}

#[test]
fn keenable_request_body_validation_and_bound_error_message() {
    let now_ms = 1_700_000_000_000i64; // 2023-11-14T22:13:20.000Z
    let body = providers::build_keenable_request_body("rust", Some(25.0), Some("week"), now_ms);
    assert_eq!(body, json!({"query": "rust", "max_results": 25, "published_after": "2023-11-07T22:13:20.000Z"}));
    let clamped = providers::build_keenable_request_body("rust", Some(200.0), None, now_ms);
    assert_eq!(clamped, json!({"query": "rust", "max_results": 50}));

    // Empty results array is a valid no-hit response.
    assert!(providers::parse_keenable_response(&json!({"results": []}), 10).unwrap().is_empty());
    // Non-empty results with zero usable URLs must fail as 502 malformed response (#7849).
    let err = providers::parse_keenable_response(&json!({"results": [{"title": "missing url"}, {"url": ""}]}), 10).unwrap_err();
    assert_eq!(err.status, Some(502));
    assert!(err.message.contains("no result has a URL"), "{}", err.message);
    // Non-array results / non-object body rejected.
    assert_eq!(providers::parse_keenable_response(&json!({"results": "bad"}), 10).unwrap_err().status, Some(502));
    assert_eq!(providers::parse_keenable_response(&json!([]), 10).unwrap_err().status, Some(502));
    // Valid rows map title fallback, collapsed snippet, and published_at.
    let rows = providers::parse_keenable_response(
        &json!({"results": [
            {"title": "  Hello  ", "url": "https://example.com/a", "snippet": "one\n\t two", "published_at": "2024-01-02T00:00:00Z"},
            {"url": "https://example.com/b"}
        ]}),
        10,
    )
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title, "Hello");
    assert_eq!(rows[0].snippet.as_deref(), Some("one two"));
    assert_eq!(rows[0].published_date.as_deref(), Some("2024-01-02T00:00:00Z"));
    assert_eq!(rows[1].title, "https://example.com/b");

    // bound_error_message collapses control/format chars and caps to 200 UTF-16 code units.
    assert_eq!(providers::bound_error_message("bad\x00\u{200b}\n\t  input"), "bad input");
    let bounded = providers::bound_error_message(&"a".repeat(250));
    assert_eq!(bounded.chars().count(), 200);
    assert!(bounded.ends_with('…'));
}

#[tokio::test]
async fn keenable_http_keyless_and_keyed_endpoints_and_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut captured = Vec::new();
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            captured.push(req);
            let body = r#"{"results":[{"title":"Doc","url":"https://keenable.example/1","snippet":"ok"}]}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
        captured
    });

    let p = SearchParams {
        query: "test query".into(),
        limit: Some(5.0),
        recency: None,
        system_prompt: "",
        max_output_tokens: None,
        num_search_results: None,
        temperature: None,
        hard_timeout_ms: Some(5_000),
        model: None,
        cancel: gjc_core::Cancel::new(),
    };
    let keyed_url = format!("http://{addr}/v1/search");
    let pub_url = format!("http://{addr}/v1/search/public");

    let r_pub = providers::keenable_at(&p, None, &keyed_url, &pub_url).await.unwrap();
    assert_eq!(r_pub.provider, "keenable");
    assert_eq!(r_pub.auth_mode, None);
    assert_eq!(r_pub.sources.len(), 1);

    let r_key = providers::keenable_at(&p, Some("secret-k".into()), &keyed_url, &pub_url).await.unwrap();
    assert_eq!(r_key.auth_mode.as_deref(), Some("api_key"));

    let reqs = server.await.unwrap();
    assert!(reqs[0].starts_with("POST /v1/search/public HTTP/1.1"), "{}", reqs[0]);
    assert!(reqs[0].to_ascii_lowercase().contains("x-keenable-title: gajae-code"), "{}", reqs[0]);
    assert!(!reqs[0].to_ascii_lowercase().contains("x-api-key:"), "{}", reqs[0]);
    assert!(reqs[1].starts_with("POST /v1/search HTTP/1.1"), "{}", reqs[1]);
    assert!(reqs[1].to_ascii_lowercase().contains("x-api-key: secret-k"), "{}", reqs[1]);
}
