//! 세션 목록의 출력 속도("working · 42 tok/s") 계산. 원본 `bridge/src/throughput.ts`(전체)를 옮긴 것이다.
//!
//! ACP 스트림에는 토큰 수가 없고, 추론 모델은 생각도 도구 인자도 스트리밍하지 않는다. 그래서 기준값은 gjc가 알려주는
//! 사용량(`session.stats`의 출력 토큰 누계)이고, 마지막 사용량 이후에 흘러온 글자는 어림잡아(ASCII 약 4글자, 그 밖의 글자
//! 하나에 0.7토큰) 더한다. 다음 사용량이 오면 어림값은 버린다. 도구 실행 시간은 모델 시간이 아니므로 뺀다.
//!
//! 원본은 생성자에서 시계 함수(`now: () => number`)를 받지만, 여기서는 시각이 필요한 메서드마다 `now_ms`(밀리초)를 인자로 받는다.
//!
//! 미구현: 원본 시험 파일의 `outputTokens`(`hub.ts`) 시험은 `hub`에 속한 함수라 여기에 옮기지 않았다.

use std::collections::HashSet;

/// 글자 수로 토큰 수를 어림잡는다. `throughput.ts:15-22`.
///
/// 코드 포인트 하나씩 세며 `charCodeAt(0) < 0x80`이면 ASCII(1/4토큰), 아니면 0.7토큰이다(astral 문자는 상위 surrogate가 0x80 이상이라 후자).
pub fn estimate_tokens(text: &str) -> f64 {
    let mut ascii = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        if u32::from(ch) < 0x80 {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii as f64 / 4.0 + other as f64 * 0.7
}

/// 한 번의 턴. `throughput.ts:24-36`.
#[derive(Debug)]
struct Turn {
    started_at: u64,
    /// 턴이 시작될 때의 세션 출력 누계. 첫 사용량 표본이 오기 전에는 없다.
    baseline: Option<f64>,
    /// gjc 사용량 기준 이번 턴의 출력 토큰.
    reported: f64,
    /// 마지막 사용량 증가 뒤에 흘러온 글자의 어림 토큰.
    pending: f64,
    tools: HashSet<String>,
    tool_since: Option<u64>,
    tool_ms: f64,
    ended_at: Option<u64>,
}

/// 출력 속도 계산기. `throughput.ts:38-107`.
#[derive(Debug, Default)]
pub struct Throughput {
    turn: Option<Turn>,
    active: bool,
}

/// 열려 있던 도구 구간을 닫아 `tool_ms`에 더한다. `throughput.ts:109-113`.
fn close_tool_time(turn: &mut Turn, now_ms: u64) {
    let Some(since) = turn.tool_since else { return };
    turn.tool_ms += now_ms as f64 - since as f64;
    turn.tool_since = None;
}

impl Throughput {
    /// 새 계산기. 턴이 없다.
    pub fn new() -> Throughput {
        Throughput::default()
    }

    /// 턴이 진행 중인지. `throughput.ts:46-48`.
    pub fn active(&self) -> bool {
        self.active
    }

    /// 새 턴을 시작한다. 이전 턴의 값은 버린다. `throughput.ts:50-53`.
    pub fn start(&mut self, now_ms: u64) {
        self.turn = Some(Turn {
            started_at: now_ms,
            baseline: None,
            reported: 0.0,
            pending: 0.0,
            tools: HashSet::new(),
            tool_since: None,
            tool_ms: 0.0,
            ended_at: None,
        });
        self.active = true;
    }

    /// 턴을 끝낸다. 그 값은 쉬는 동안의 속도로 남고 마지막 사용량 표본도 받는다. `throughput.ts:56-63`.
    pub fn finish(&mut self, now_ms: u64) {
        if !self.active {
            return;
        }
        let Some(turn) = self.turn.as_mut() else { return };
        close_tool_time(turn, now_ms);
        turn.tools.clear();
        turn.ended_at = Some(now_ms);
        self.active = false;
    }

    /// gjc가 알려주는 세션의 출력 토큰 누계(`session.stats`). 턴이 없으면 무시한다. `throughput.ts:66-77`.
    pub fn usage(&mut self, total: f64) {
        let Some(turn) = self.turn.as_mut() else { return };
        let Some(baseline) = turn.baseline else {
            turn.baseline = Some(total);
            return;
        };
        let reported = total - baseline;
        if reported > turn.reported {
            turn.reported = reported;
            turn.pending = 0.0;
        }
    }

    /// 흘러온 글자를 어림 토큰으로 더한다. 턴이 끝났거나 없으면 무시한다. `throughput.ts:79-82`.
    pub fn add(&mut self, text: &str) {
        if !self.active {
            return;
        }
        let Some(turn) = self.turn.as_mut() else { return };
        turn.pending += estimate_tokens(text);
    }

    /// 도구 시작. 이미 있는 id거나 턴이 끝났으면 무시한다. 실행 중인 도구가 없다가 처음 생기면 그 시각부터 센다. `throughput.ts:84-89`.
    pub fn tool_started(&mut self, id: &str, now_ms: u64) {
        if !self.active {
            return;
        }
        let Some(turn) = self.turn.as_mut() else { return };
        if turn.tools.contains(id) {
            return;
        }
        if turn.tools.is_empty() {
            turn.tool_since = Some(now_ms);
        }
        turn.tools.insert(id.to_string());
    }

    /// 도구 끝. 모르는 id거나 턴이 끝났으면 무시한다. 마지막 도구가 끝나면 도구 시간을 닫는다. `throughput.ts:91-96`.
    pub fn tool_ended(&mut self, id: &str, now_ms: u64) {
        if !self.active {
            return;
        }
        let Some(turn) = self.turn.as_mut() else { return };
        if !turn.tools.remove(id) {
            return;
        }
        if turn.tools.is_empty() {
            close_tool_time(turn, now_ms);
        }
    }

    /// 모델 시간 1초당 출력 토큰(진행 중) 또는 마지막 턴 전체의 값(쉬는 중). 소수 첫째 자리까지 반올림한다.
    /// 턴이 없으면 `None`. 토큰이 0 이하이면 진행 중엔 `Some(0.0)`, 끝난 턴은 `None`.
    /// 모델 시간이 1초보다 짧으면(같은 틱에 시작·종료한 0 포함) 1초로 본다. `throughput.ts:99-107`.
    pub fn rate(&self, now_ms: u64) -> Option<f64> {
        let turn = self.turn.as_ref()?;
        let tokens = turn.reported + turn.pending;
        let open_tool_ms = match turn.tool_since {
            None => 0.0,
            Some(since) => now_ms as f64 - since as f64,
        };
        let end = turn.ended_at.unwrap_or(now_ms);
        let model_ms = end as f64 - turn.started_at as f64 - turn.tool_ms - open_tool_ms;
        if tokens <= 0.0 {
            return if self.active { Some(0.0) } else { None };
        }
        // 양수만 오므로 JS `Math.round`(반올림, 동률은 위로)와 `f64::round`가 같다.
        Some((tokens / (model_ms / 1000.0).max(1.0) * 10.0).round() / 10.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 원본 시험 "token estimate weighs ASCII ..." (`throughput.test.ts:5-9`).
    #[test]
    fn 토큰_어림은_ascii_4글자당_1토큰_한글_1글자당_0점7토큰() {
        assert_eq!(estimate_tokens("abcdefgh"), 2.0);
        assert!((estimate_tokens("가나") - 1.4).abs() < 1e-9, "한글 두 글자는 1.4토큰이어야 한다");
        assert_eq!(estimate_tokens(""), 0.0);
    }

    #[test]
    fn 토큰_어림에서_astral_문자는_한글처럼_센다() {
        // 원본 `charCodeAt(0)`은 상위 surrogate(0xD83D)를 보므로 0x80 이상이다.
        assert!((estimate_tokens("😀") - 0.7).abs() < 1e-9);
    }

    /// 원본 시험 "gjc usage drives the rate ..." (`throughput.test.ts:11-41`).
    #[test]
    fn gjc_사용량이_글자가_없어도_속도를_이끈다() {
        let mut meter = Throughput::new();
        assert_eq!(meter.rate(0), None);
        meter.usage(500.0); // 턴 전: 무시
        meter.start(0);
        meter.usage(1000.0); // 기준값
        assert_eq!(meter.rate(5000), Some(0.0)); // 추론 중, 아직 아무것도 없다
        meter.usage(1100.0); // 첫 메시지(도구 호출) 완료: 글자 없이 100토큰
        assert_eq!(meter.rate(5000), Some(20.0));
        meter.tool_started("t1", 5000);
        assert_eq!(meter.rate(8000), Some(20.0)); // 도구 3초는 모델 시간이 아니다
        meter.tool_ended("t1", 8000);
        assert_eq!(meter.rate(10_000), Some(14.3)); // 100토큰 / 모델 시간 7초
        meter.add(&"a".repeat(400)); // 답이 흘러온다: 어림 약 100토큰
        assert_eq!(meter.rate(10_000), Some(28.6));
        meter.usage(1250.0); // 실제 값이 어림값을 대체한다
        assert_eq!(meter.rate(10_000), Some(35.7));
        meter.finish(12_000);
        assert!(!meter.active());
        meter.usage(1450.0); // 턴이 끝난 뒤 마지막 표본
        assert_eq!(meter.rate(60_000), Some(50.0)); // 450토큰 / 9초, 쉰 시간은 희석하지 않는다
        meter.add("ignored while idle");
        meter.tool_started("ignored", 60_000);
        assert_eq!(meter.rate(60_000), Some(50.0));
    }

    /// 원본 시험 "without usage ..." (`throughput.test.ts:43-54`).
    #[test]
    fn 사용량이_없어도_글자_어림이_센다() {
        let mut meter = Throughput::new();
        meter.start(0);
        meter.add(&"a".repeat(80)); // 20토큰
        assert_eq!(meter.rate(2000), Some(10.0));
        meter.finish(2000);
        assert_eq!(meter.rate(2000), Some(10.0));
        meter.start(2000);
        assert_eq!(meter.rate(2000), Some(0.0)); // 새 턴은 이전 값이 아니라 0에서 시작한다
    }

    /// 원본 시험 "a turn that produced output within one clock tick ..." (`throughput.test.ts:56-62`).
    #[test]
    fn 한_틱_안에_끝난_턴도_속도를_낸다() {
        let mut meter = Throughput::new();
        meter.start(1000);
        meter.add(&"a".repeat(40)); // 10토큰
        meter.finish(1000);
        assert_eq!(meter.rate(1000), Some(10.0)); // 1초 바닥
    }

    /// 원본 시험 "a tool still running at turn end ..." (`throughput.test.ts:64-76`).
    #[test]
    fn 턴이_끝날_때_돌던_도구는_도구_시간으로_닫힌다() {
        let mut meter = Throughput::new();
        meter.start(0);
        meter.usage(0.0);
        meter.tool_started("t", 1000);
        meter.usage(30.0);
        meter.finish(4000); // 도구 도중 취소
        assert_eq!(meter.rate(9000), Some(30.0)); // 30토큰 / 모델 시간 1초
    }

    #[test]
    fn 토큰이_없는_끝난_턴은_속도가_없다() {
        let mut meter = Throughput::new();
        meter.start(0);
        meter.finish(3000);
        assert_eq!(meter.rate(3000), None);
    }

    #[test]
    fn 같은_도구_id_중복_시작과_모르는_id_종료는_무시한다() {
        let mut meter = Throughput::new();
        meter.start(0);
        meter.usage(0.0);
        meter.usage(100.0);
        meter.tool_started("a", 1000);
        meter.tool_started("a", 5000); // 중복: 시작 시각이 바뀌지 않는다
        meter.tool_ended("zzz", 6000); // 모르는 id: 무시
        meter.tool_ended("a", 6000);
        // 모델 시간 = 10000 - 5000(도구) = 5초 → 20토큰/초
        assert_eq!(meter.rate(10_000), Some(20.0));
    }

    #[test]
    fn 사용량이_줄어도_보고값은_줄지_않는다() {
        let mut meter = Throughput::new();
        meter.start(0);
        meter.usage(100.0);
        meter.usage(160.0);
        meter.usage(130.0); // 누계가 되돌아가도 무시
        assert_eq!(meter.rate(2000), Some(30.0));
    }
}
