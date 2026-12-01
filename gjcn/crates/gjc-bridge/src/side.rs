//! 곁질문(`/btw`): 진행 중인 작업을 끊지 않고 세션에 따로 묻는다.
//!
//! 세션 호스트의 `btw.ask`(원본 `sdk/host/control/btw-ask.ts`)를 쓴다. 실측(0.20.0, `parity/btw_probe.py`,
//! `appclone/bench/host-btw-original.txt`):
//!
//! - 입력은 `{question, exchanges?: [{question, reply}]}`뿐이고 결과는 `{reply}`다. 그 밖의 필드는 `invalid_input`으로 거절된다.
//! - 턴이 도는 중에도 바로 답한다(순서 줄을 타지 않는다). 세션 기록에는 아무것도 남지 않는다.
//! - 모델에는 도구 없이 간다. 모델이 글 없이 도구만 부르려 하면 `reply`가 빈 글이다.
//! - 한 번에 하나만 돈다. 겹치면 `busy`로 거절된다.
//! - 호스트는 곁대화를 기억하지 않는다. 앞선 곁질문과 답은 묻는 쪽이 `exchanges`로 같이 보낸다.
//!   호스트는 그 가운데 뒤에서부터 12개, 64 KiB까지만 쓴다(원본 `session/btw-contract.ts:5-6,97-113`).
//!
//! 여기서는 붙어 있는 세션의 곁대화를 기억해 두었다가 다음 곁질문에 같이 보낸다. 세션을 옮기거나 대화를 비우면 잊는다.
//!
//! 원본과 다른 점: 원본 TUI의 `/btw` 패널은 곁대화를 본 대화로 넘기는 기능(handoff)이 있다. 여기에는 없다.

use serde_json::{Value, json};
use std::collections::VecDeque;

/// 질문 하나의 크기 상한(UTF-8 바이트). 원본 `session/btw-contract.ts:7`.
pub const MAX_QUESTION_BYTES: usize = 16 * 1024;
/// 기억하는 곁대화 수. 원본 `session/btw-contract.ts:5`.
const MAX_EXCHANGES: usize = 12;
/// 기억하는 곁대화의 전체 크기 상한(UTF-8 바이트). 원본 `session/btw-contract.ts:6`.
const MAX_TOTAL_BYTES: usize = 64 * 1024;

/// 붙어 있는 세션과 나눈 곁대화(질문, 답). 오래된 것이 앞이다.
#[derive(Debug, Default)]
pub struct Side {
    exchanges: VecDeque<(String, String)>,
}

impl Side {
    /// `btw.ask`에 보낼 입력. 앞선 곁대화가 없으면 `exchanges`를 넣지 않는다.
    pub fn input(&self, question: &str) -> Value {
        let mut input = json!({"question": question});
        if !self.exchanges.is_empty() {
            input["exchanges"] = self.exchanges.iter().map(|(question, reply)| json!({"question": question, "reply": reply})).collect();
        }
        input
    }

    /// 곁질문과 그 답을 기억한다. 수나 전체 크기가 상한을 넘으면 오래된 것부터 잊는다.
    /// 이것 하나가 상한보다 크면 아무것도 기억하지 않는다(호스트도 그런 곁대화는 쓰지 않는다).
    pub fn remember(&mut self, question: &str, reply: &str) {
        self.exchanges.push_back((question.to_string(), reply.to_string()));
        while self.exchanges.len() > MAX_EXCHANGES || self.bytes() > MAX_TOTAL_BYTES {
            if self.exchanges.pop_front().is_none() {
                break;
            }
        }
    }

    pub fn clear(&mut self) {
        self.exchanges.clear();
    }

    pub fn len(&self) -> usize {
        self.exchanges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.exchanges.is_empty()
    }

    fn bytes(&self) -> usize {
        self.exchanges.iter().map(|(question, reply)| question.len() + reply.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 첫_곁질문은_질문만_보낸다() {
        assert_eq!(Side::default().input("지금 뭐 해?"), json!({"question": "지금 뭐 해?"}), "호스트는 모르는 필드를 거절하므로 빈 목록도 넣지 않는다");
    }

    #[test]
    fn 앞선_곁대화를_오래된_것부터_같이_보낸다() {
        let mut side = Side::default();
        side.remember("하나", "첫 답");
        side.remember("둘", "");
        assert_eq!(
            side.input("셋"),
            json!({"question": "셋", "exchanges": [{"question": "하나", "reply": "첫 답"}, {"question": "둘", "reply": ""}]}),
            "답이 빈 곁대화도 문자열로 보낸다(호스트는 reply가 문자열이기만 하면 받는다)"
        );
    }

    #[test]
    fn 열두_개를_넘으면_오래된_것부터_잊는다() {
        let mut side = Side::default();
        for i in 0..15 {
            side.remember(&format!("q{i}"), "a");
        }
        assert_eq!(side.len(), 12);
        assert_eq!(side.input("x")["exchanges"][0]["question"], "q3", "앞의 셋을 잊었어야 한다");
    }

    #[test]
    fn 전체_크기가_상한을_넘으면_오래된_것부터_잊는다() {
        let mut side = Side::default();
        let big = "가".repeat(10 * 1024);
        side.remember("처음", &big);
        side.remember("다음", &big);
        assert_eq!(side.len(), 2, "60 KiB 남짓은 다 기억한다");
        side.remember("마지막", &big);
        assert_eq!(side.len(), 2, "90 KiB는 넘친다");
        assert_eq!(side.input("x")["exchanges"][0]["question"], "다음");
    }

    #[test]
    fn 하나가_상한보다_크면_기억하지_않는다() {
        let mut side = Side::default();
        side.remember("작은 것", "답");
        side.remember("큰 것", &"a".repeat(MAX_TOTAL_BYTES + 1));
        assert!(side.is_empty(), "큰 것을 넣느라 앞의 것도 밀려난다. 다음 곁질문은 이력 없이 간다");
        side.remember("다시", "답");
        assert_eq!(side.len(), 1);
    }

    #[test]
    fn 비우면_다음_곁질문은_이력_없이_간다() {
        let mut side = Side::default();
        side.remember("하나", "답");
        side.clear();
        assert_eq!(side.input("둘"), json!({"question": "둘"}));
    }
}
