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
