//! `PetFramedEditor`(원본 `gajae-pet-widget.ts`의 같은 이름 컴포넌트): 감싼 편집기를 오른쪽
//! `reserve` 열만큼 좁혀 그리고, 마지막 두 줄의 남는 자리에 문자 셀 펫 그림을 덧붙인다.
//!
//! 이 재구현의 펫은 언제나 문자 셀("text" 프로토콜)만 그리므로 래스터 임차·픽셀 오버레이 경로는 없다
//! (원본의 `isRaster`·`leaseColumns` 분기는 모두 픽셀 프로토콜 몫이다).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{Component, ComponentRef, CURSOR_MARKER};
use gjc_tui::utils::{padding, visible_width};

use super::pet_data::{PetFrameName, PetSkinId, TEXT_PET_COLUMNS, text_pet_frame};

/// 펫이 지금 그리는 문자 셀 그림의 재료(스킨 id + 프레임 이름). 위젯이 매 틱 갱신한다.
pub type PetArtState = Rc<RefCell<Option<(PetSkinId, PetFrameName)>>>;

/// 원본 `PetFramedEditor`.
pub struct PetFramedEditor {
    inner: ComponentRef,
    reserve: usize,
    /// 지금 그릴 (스킨, 프레임). `None`이면 그림을 붙이지 않는다.
    art: PetArtState,
    /// 터미널의 truecolor 지원(원본 `TERMINAL.trueColor` — 세션 동안 고정).
    true_color: bool,
}

impl PetFramedEditor {
    /// 원본 `setReserve`와 함께 쓸 수 있는 최초 상태: `reserve` 0, 그림 없음.
    pub fn new(inner: ComponentRef, true_color: bool, art: PetArtState) -> Self {
        Self { inner, reserve: 0, art, true_color }
    }

    /// 원본 `setReserve` — `pixel.columns + PET_SIDE_MARGIN`(문자 펫은 8+1=9) 또는 0.
    pub fn set_reserve(&mut self, reserve: usize) {
        if self.reserve != reserve {
            self.reserve = reserve;
            self.inner.borrow_mut().invalidate();
        }
    }

    /// 원본 `canFit`의 문자 셀 몫(`reserve > 0 && width > reserve + 8`).
    pub fn can_fit(&self, width: usize) -> bool {
        self.reserve > 0 && width > self.reserve + TEXT_PET_COLUMNS
    }
}

impl Component for PetFramedEditor {
    fn render(&mut self, width: usize) -> Vec<String> {
        if !self.can_fit(width) {
            return self.inner.borrow_mut().render(width);
        }
        let lines = self.inner.borrow_mut().render(width - self.reserve);
        let art = self.art.borrow().map(|(skin, frame)| text_pet_frame(skin, frame, self.true_color));
        let Some(art) = art else { return lines };
        let start = lines.len().saturating_sub(art.len());
        lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                if i < start {
                    return line;
                }
                let line_width = visible_width(&line.replace(CURSOR_MARKER, ""));
                format!("{line}{}{}", padding((width - self.reserve).saturating_sub(line_width)), art[i - start])
            })
            .collect()
    }

    fn rendered_rows(&mut self, width: usize) -> usize {
        if self.can_fit(width) { self.inner.borrow_mut().rendered_rows(width - self.reserve) } else { self.inner.borrow_mut().rendered_rows(width) }
    }

    fn handle_input(&mut self, data: &str) -> bool {
        self.inner.borrow_mut().handle_input(data)
    }

    fn invalidate(&mut self) {
        self.inner.borrow_mut().invalidate();
    }

    fn name(&self) -> &'static str {
        "PetFramedEditor"
    }

    /// 포커스는 언제나 안쪽 편집기에 둔다(원본도 `setFocus(editor)`다) — 고정 꼬리의 포커스 자식 탐색용.
    fn contains_component(&self, target: &ComponentRef) -> bool {
        Rc::ptr_eq(&self.inner, target) || self.inner.borrow().contains_component(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub {
        width_seen: Vec<usize>,
    }

    impl Component for Stub {
        fn render(&mut self, width: usize) -> Vec<String> {
            self.width_seen.push(width);
            vec!["box-top".to_string(), "row-b".to_string(), "row-c".to_string()]
        }
    }

    fn framed(width_true_color: bool) -> (PetFramedEditor, PetArtState, std::rc::Rc<std::cell::RefCell<Stub>>) {
        let stub = std::rc::Rc::new(std::cell::RefCell::new(Stub { width_seen: Vec::new() }));
        let inner: ComponentRef = stub.clone();
        let art: PetArtState = Rc::new(RefCell::new(None));
        (PetFramedEditor::new(inner, width_true_color, art.clone()), art, stub)
    }

    #[test]
    fn 예비폭이_없거나_좁으면_편집기를_그대로_그린다() {
        let (mut f, _art, stub) = framed(false);
        assert_eq!(f.render(100), vec!["box-top", "row-b", "row-c"]);
        f.set_reserve(9);
        // 원본 `width > reserve + 8`: 18이면 낀다(9+8+1), 17 이하면 못 낀다.
        assert!(!f.can_fit(17) && f.can_fit(18));
        let out = f.render(17);
        assert_eq!(out.len(), 3);
        assert!(stub.borrow().width_seen.contains(&17));
    }

    #[test]
    fn 펫_그림은_마지막_두_줄의_오른쪽_자리에_덧붙인다() {
        let (mut f, art, _) = framed(false);
        f.set_reserve(9);
        *art.borrow_mut() = Some(("red", "base"));
        let out = f.render(30);
        assert_eq!(out.len(), 3);
        // 첫 줄은 그대로, 마지막 두 줄 끝에 8셀 그림이 붙는다.
        assert_eq!(out[0], "box-top");
        for l in &out[1..] {
            assert!(l.contains("\x1b["), "{l:?}");
            let plain = l.replace("\x1b", "");
            assert!(plain.len() > 4, "{l:?}");
        }
        // 편집기는 reserve만큼 좁혀 그린다.
    }

    #[test]
    fn 편집기가_예비폭만큼_좁아진다() {
        let (mut f, art, stub) = framed(false);
        f.set_reserve(9);
        *art.borrow_mut() = Some(("red", "base"));
        f.render(30);
        assert_eq!(*stub.borrow().width_seen.last().unwrap(), 21);
    }
}
