//! `sanitize_text`를 원본 식(`Bun.stripANSI` + 제어 문자 제거)의 결과와 표본마다 견준다.
//! 픽스처는 `parity/sanitize_fixture.gen.ts`가 만든 `[입력, 기대 출력]` 목록이다.

use gjc_core::sanitize_text;

#[test]
fn 원본_식의_결과와_표본마다_같다() {
    let raw = include_str!("fixtures/sanitize-text.json");
    let cases: Vec<(String, String)> = serde_json::from_str(raw).expect("픽스처 JSON을 읽지 못했다");
    assert!(cases.len() > 6000, "픽스처 표본 수가 모자란다: {}", cases.len());
    let mut bad = Vec::new();
    for (input, want) in &cases {
        let got = sanitize_text(input);
        if &got != want {
            bad.push(format!("입력 {input:?}\n  기대 {want:?}\n  실제 {got:?}"));
        }
    }
    assert!(bad.is_empty(), "원본과 다른 표본 {}개 / {}개. 앞 20개:\n{}", bad.len(), cases.len(), bad.iter().take(20).cloned().collect::<Vec<_>>().join("\n"));
}
