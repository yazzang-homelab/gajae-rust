//! 전사 턴 이동(원본 `controllers/input-controller.ts`의 `#syncTranscriptTurnPosition`·`#jumpTranscriptTurn`, 279~312).
//!
//! 사용자 턴의 뷰포트 앵커 id 목록(화면에 덧붙인 순서)과 지금 위치를 들고, 이전/다음 턴 키가 눌리면
//! 목표 앵커를 화면 맨 위로 보이게 한다. 위치는 목록 끝을 하나 지난 값(라이브 바닥)까지 가질 수 있다.
//! 원본과 같은 동기화 규칙: 목록이 바뀌면 남은 id는 앞 순서를 지키고 새 id는 뒤에 붙이며, 지금 앵커가
//! 살아 있으면 그 자리를 따라가고, 아니면 `min(위치, 새 길이)`(목록이 한 번도 비지 않았으면 새 길이)로 둔다.

use gjc_tui::viewport_anchor::AnchorAlignment;

use super::driver::App;

/// 원본 `#transcriptTurnAnchorIds`·`#transcriptTurnPosition`.
pub struct TranscriptTurns {
    anchor_ids: Vec<String>,
    /// `anchor_ids` 안의 색인이거나 끝을 하나 지난 값(라이브 바닥). 처음에는 목록 길이와 같아진다.
    position: usize,
}

impl TranscriptTurns {
    pub fn new() -> Self {
        Self { anchor_ids: Vec::new(), position: 0 }
    }

    #[cfg(test)]
    pub fn position(&self) -> usize {
        self.position
    }

    #[cfg(test)]
    pub fn ids(&self) -> &[String] {
        &self.anchor_ids
    }

    /// 원본 `#syncTranscriptTurnPosition`: 들어온 id 목록과 합쳐 위치를 다시 맞춘다.
    /// 들어온 목록이 길이와 id로 이전 목록과 같으면 아무것도 하지 않는다.
    pub fn sync(&mut self, incoming: &[String]) {
        let same_len = incoming.len() == self.anchor_ids.len();
        let all_retained = incoming.iter().all(|id| self.anchor_ids.contains(id));
        if same_len && all_retained {
            return;
        }
        let had_anchors = !self.anchor_ids.is_empty();
        let current_anchor_id = self.anchor_ids.get(self.position).cloned();
        let mut retained: Vec<String> = self.anchor_ids.iter().filter(|id| incoming.contains(id)).cloned().collect();
        let mut new_ids: Vec<String> = incoming.iter().filter(|id| !retained.contains(id)).cloned().collect();
        retained.append(&mut new_ids);
        self.anchor_ids = retained;
        let current_position = current_anchor_id.as_ref().and_then(|id| self.anchor_ids.iter().position(|x| x == id));
        self.position = match (current_position, &current_anchor_id) {
            (Some(pos), _) => pos,
            (None, Some(_)) => self.position.min(self.anchor_ids.len()),
            (None, None) if had_anchors => self.position.min(self.anchor_ids.len()),
            (None, None) => self.anchor_ids.len(),
        };
    }

    /// 원본 `#jumpTranscriptTurn`: 목표 위치가 범위 밖이면 아무 일도 하지 않고, 앵커 보이기에 성공하면 위치를 옮긴다.
    /// `reveal`는 앵커 id를 화면 맨 위로 보이게 하는 함수(성공하면 참).
    pub fn jump(&mut self, direction: i64, incoming: &[String], reveal: impl FnOnce(&str) -> bool) {
        self.sync(incoming);
        let target = self.position as i64 + direction;
        if target < 0 || target as usize >= self.anchor_ids.len() {
            return;
        }
        if reveal(&self.anchor_ids[target as usize]) {
            self.position = target as usize;
        }
    }
}

impl App {
    /// 원본 `#jumpTranscriptTurn`의 실행기 배선: 대화의 사용자 턴 앵커로 이전/다음 턴을 화면 맨 위로 맞춘다.
    /// 목표가 없거나(범위 밖) 앵커가 지금 프레임에 없으면(접힘) 아무 일도 하지 않는다.
    pub(super) fn jump_transcript_turn(&mut self, direction: i64) {
        let ids: Vec<String> = self.shared.chat.borrow().user_turn_anchor_ids().to_vec();
        self.turns.jump(direction, &ids, |id| self.tui.reveal_viewport_anchor(id, AnchorAlignment::Top));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    struct Reveal {
        ok: bool,
    }
    impl Reveal {
        fn ok() -> Self {
            Self { ok: true }
        }
        fn fail() -> Self {
            Self { ok: false }
        }
        fn f<'a>(&'a self) -> impl FnOnce(&str) -> bool + 'a {
            let ok = self.ok;
            move |_| ok
        }
    }

    #[test]
    fn 첫_목록은_위치가_끝_하나_지남() {
        let mut t = TranscriptTurns::new();
        t.sync(&ids(&["a", "b"]));
        assert_eq!(t.position(), 2);
    }

    #[test]
    fn 이전_턴은_끝에서_마지막_턴으로() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b"]), Reveal::ok().f());
        assert_eq!(t.position(), 1);
        // 한 번 더 가면 첫 턴.
        t.jump(-1, &ids(&["a", "b"]), Reveal::ok().f());
        assert_eq!(t.position(), 0);
        // 첫 턴 앞은 범위 밖: 아무 일도 없다.
        t.jump(-1, &ids(&["a", "b"]), Reveal::ok().f());
        assert_eq!(t.position(), 0);
    }

    #[test]
    fn 다음_턴은_끝까지_가고_그_앞은_무동작() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b"]), Reveal::ok().f());
        assert_eq!(t.position(), 1);
        t.jump(1, &ids(&["a", "b"]), Reveal::ok().f());
        // position 2가 아니라 2는 끝 하나 지남이 아니라 범위 밖이므로 — 목록 길이 2, target 2는 len과 같아 밖이다.
        assert_eq!(t.position(), 1);
    }

    #[test]
    fn 새_턴이_오면_끝_위치는_유지된다() {
        // 원본 분기: 끝 하나 지남(현재 앵커 없음)·목록은 비지 않음 → min(이전 위치, 새 길이).
        let mut t = TranscriptTurns::new();
        t.sync(&ids(&["a", "b"]));
        assert_eq!(t.position(), 2);
        t.sync(&ids(&["a", "b", "c"]));
        assert_eq!(t.position(), 2);
        // 그대로이므로 다음 이전 키는 c(색인 2)가 아니라 b(색인 1)로 간다 — 원본 그대로다.
        t.jump(-1, &ids(&["a", "b", "c"]), Reveal::ok().f());
        assert_eq!(t.position(), 1);
    }

    #[test]
    fn 현재_앵커가_남아_있으면_자리를_따라간다() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b", "c"]), Reveal::ok().f());
        assert_eq!(t.position(), 2); // c
        // a가 빠진 재구성: c는 색인 1이 된다.
        t.sync(&ids(&["b", "c"]));
        assert_eq!(t.position(), 1);
    }

    #[test]
    fn 현재_앵커가_빠지면_min위치() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b", "c"]), Reveal::ok().f());
        assert_eq!(t.position(), 2); // c
        // c가 빠진 재구성: 현재 앵커가 있었으니 min(2, 2) = 2.
        t.sync(&ids(&["a", "b"]));
        assert_eq!(t.position(), 2);
    }

    #[test]
    fn 앵커_보이기가_실패하면_위치는_그대로() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b"]), Reveal::fail().f());
        assert_eq!(t.position(), 2); // 움직이지 않았다
    }

    #[test]
    fn 빈_목록에서는_아무것도_안한다() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &[], Reveal::ok().f());
        assert_eq!(t.position(), 0);
    }

    #[test]
    fn 같은_목록은_동기화가_위치를_건드리지_않는다() {
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b"]), Reveal::ok().f());
        assert_eq!(t.position(), 1);
        // 같은 id·같은 길이: 동기화 조기 반환, 위치 유지.
        t.sync(&ids(&["a", "b"]));
        assert_eq!(t.position(), 1);
    }

    #[test]
    fn 새_id만_달라도_재배치된다() {
        // 원본: 길이가 같아도 모르는 id가 있으면 재배치(남은 것 먼저, 새 것 뒤).
        let mut t = TranscriptTurns::new();
        t.jump(-1, &ids(&["a", "b"]), Reveal::ok().f());
        assert_eq!(t.position(), 1); // b
        t.sync(&ids(&["a", "x"]));
        // b가 빠졌다: min(1, 2) = 1. 목록은 [a, x].
        assert_eq!(t.position(), 1);
        assert_eq!(t.ids(), &ids(&["a", "x"]));
    }
}
