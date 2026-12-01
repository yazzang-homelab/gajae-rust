//! 브리지가 듣지 못한 동안(꺼져 있었거나 채팅 서비스와의 연결이 끊겨 있던 동안) 온 글을 어떻게 할지.
//!
//! - 온 지 [`WINDOW`] 안의 글은 뒤늦게라도 세션에 넘긴다. 브리지를 다시 띄우는 몇 초 사이에 보낸 글이 사라지지 않게.
//! - 그보다 오래된 글은 넘기지 않는다. 몇 시간 전의 지시가 뒤늦게 실행되면 안 된다. 대신 몇 개를 넘기지 않았는지 대화 창에 알린다([`notice`]).
//!
//! 원본과 다른 점: 원본 텔레그램 데몬은 밀린 글을 나이와 상관없이 모두 처리한다(텔레그램이 24시간까지 보관한다).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 뒤늦게 받은 글을 세션에 넘기는 한도.
pub const WINDOW: Duration = Duration::from_secs(600);

/// 지금 시각(유닉스 밀리초). 시계가 1970년 전이면 0.
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `sent_ms`에 보낸 글이 `now_ms`에 받기에는 너무 오래됐는지.
pub fn is_late(sent_ms: u64, now_ms: u64) -> bool {
    u128::from(now_ms.saturating_sub(sent_ms)) > WINDOW.as_millis()
}

/// 넘기지 않은 글이 있다는 알림.
pub fn notice(count: usize) -> String {
    format!("꺼져 있는 동안 받은 글 {count}개는 온 지 {}분이 넘어 세션에 넘기지 않았습니다. 필요하면 다시 보내 주세요.", WINDOW.as_secs() / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 한도_안의_글은_늦지_않았고_넘으면_늦었다() {
        let now = 1_800_000_000_000;
        assert!(!is_late(now, now));
        assert!(!is_late(now - 600_000, now), "딱 한도는 넘긴다");
        assert!(is_late(now - 600_001, now));
        assert!(!is_late(now + 5_000, now), "시계가 조금 어긋나 미래로 보여도 늦은 것은 아니다");
    }

    #[test]
    fn 알림에는_개수와_한도가_들어간다() {
        assert_eq!(notice(2), "꺼져 있는 동안 받은 글 2개는 온 지 10분이 넘어 세션에 넘기지 않았습니다. 필요하면 다시 보내 주세요.");
    }
}
