//! 컴포넌트 계약과 컨테이너(원본 `packages/tui/src/tui.ts`의 `Component`·`Container`·렌더 안전 래퍼).
//! 뷰포트 앵커는 `render_with_viewport_anchors`(원본 `renderWithViewportAnchors`)로 싣는다. 복사 주석은 마크다운이 줄 끝 APC로 붙이고([`crate::copy_annotation`]) 쓰기 출구가 지운다([`strip_copy_apcs`]).

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

/// 하드웨어 커서를 놓을 자리를 알리는 표지(원본 `CURSOR_MARKER`, APC).
pub const CURSOR_MARKER: &str = "\x1b_pi:c\x07";

/// 모든 컴포넌트가 구현하는 계약.
pub trait Component {
    /// 주어진 폭에 맞는 줄들을 그린다.
    fn render(&mut self, width: usize) -> Vec<String>;
    /// 포커스를 받았을 때의 키 입력. 처리기가 있는 컴포넌트는 항상 `true`를 돌려준다
    /// (원본의 `handleInput?`이 정의된 경우에 해당하며, `true`일 때만 입력 뒤 렌더가 요청된다).
    fn handle_input(&mut self, _data: &str) -> bool {
        false
    }
    /// 포커스를 받았을 때의 마우스 사건(원본 `handleMouse?`). 오버레이에는 `local_x`·`local_y`가 채워져 온다.
    fn handle_mouse(&mut self, _event: &crate::mouse::MouseEvent) {}
    /// 키 해제 이벤트도 받으려면 `true`.
    fn wants_key_release(&self) -> bool {
        false
    }
    /// 그린 줄 수. 줄을 만들어 보지 않고 셀 수 있는 컴포넌트는 덮어 쓴다(긴 대화를 줄 단위로 복제하지 않으려는 것이다).
    fn rendered_rows(&mut self, width: usize) -> usize {
        self.render(width).len()
    }
    /// 앵커를 아는 렌더(원본 `renderWithViewportAnchors`): 줄과 평행한 앵커 배열을 돌려준다.
    /// 앵커를 모르는 컴포넌트는 이 기본 구현(모두 `None`)을 쓴다. 컨테이너는 자식 것을 이어 붙이고,
    /// 의미 줄을 아는 컴포넌트(사용자 메시지의 마크다운)는 자기 줄에 앵커를 단다.
    fn render_with_viewport_anchors(&mut self, width: usize) -> crate::viewport_anchor::ViewportAnchorRender {
        let lines = self.render(width);
        let anchors = vec![None; lines.len()];
        crate::viewport_anchor::ViewportAnchorRender { lines, anchors }
    }
    /// 캐시를 비운다.
    fn invalidate(&mut self) {}
    fn dispose(&mut self) {}
    /// 렌더 실패 대체 줄에 쓰는 이름(원본은 클래스 이름).
    fn name(&self) -> &'static str {
        "Component"
    }
    /// `Focusable` 구현 여부. 구현하면 `set_focused`가 호출된다.
    fn is_focusable(&self) -> bool {
        false
    }
    fn set_focused(&mut self, _focused: bool) {}
    /// 자신의 후손에 `target`이 있는가(고정 꼬리의 포커스 자식을 찾는 데 쓴다). 자식을 갖는 컴포넌트만 덮어 쓴다.
    fn contains_component(&self, _target: &ComponentRef) -> bool {
        false
    }
}

pub type ComponentRef = Rc<RefCell<dyn Component>>;

/// 컴포넌트를 공유 참조로 감싼다.
pub fn component_ref<C: Component + 'static>(c: C) -> ComponentRef {
    Rc::new(RefCell::new(c))
}

fn csi_final(v: u32) -> bool {
    (0x40..=0x7e).contains(&v)
}
fn csi_param_or_intermediate(v: u32) -> bool {
    (0x20..=0x3f).contains(&v)
}

/// 시작 위치 `start`부터 CSI 끝(최종 바이트) 위치를 찾는다.
fn csi_end(units: &[u16], start: usize) -> Option<usize> {
    for (i, &v) in units.iter().enumerate().skip(start) {
        let v = u32::from(v);
        if csi_final(v) {
            return Some(i);
        }
        if !csi_param_or_intermediate(v) {
            return None;
        }
    }
    None
}

/// 컴포넌트가 낸 지우기 제어(`CSI J`/`CSI K`)와 끊긴 CSI 조각을 지운다.
/// 지우기 제어는 네이티브 스크롤백을 고칠 수 없고, 제어만 버려야 둘레 글자와 다음 프레임이 살아남는다.
pub fn strip_terminal_erase_controls(bytes: &str) -> String {
    let units: Vec<u16> = bytes.encode_utf16().collect();
    let n = units.len();
    let mut out: Vec<u16> = Vec::new();
    let mut span_start = 0usize;
    let mut i = 0usize;
    while i < n {
        let v = units[i];
        let is_esc_csi = v == 0x1b && units.get(i + 1) == Some(&0x5b);
        let is_8bit = v == 0x9b;
        if v == 0x1b && i == n - 1 {
            out.extend_from_slice(&units[span_start..i]);
            span_start = n;
            break;
        }
        if !is_esc_csi && !is_8bit {
            i += 1;
            continue;
        }
        let start = if is_8bit { i + 1 } else { i + 2 };
        match csi_end(&units, start) {
            None => {
                let mut next = start;
                while next < n && csi_param_or_intermediate(u32::from(units[next])) {
                    next += 1;
                }
                out.extend_from_slice(&units[span_start..i]);
                span_start = next;
                i = next;
            }
            Some(end) => {
                let fin = units[end];
                if fin == 0x4a || fin == 0x4b {
                    out.extend_from_slice(&units[span_start..i]);
                    span_start = end + 1;
                }
                i = end + 1;
            }
        }
    }
    if span_start == 0 {
        return bytes.to_string();
    }
    out.extend_from_slice(&units[span_start..]);
    String::from_utf16_lossy(&out)
}

/// `strip_terminal_erase_controls`가 줄을 고칠 수 있는가를 바이트만 훑어 가린다(지우기 제어·끊긴 CSI·8비트 CSI가 있으면 `true`).
/// `false`이면 그 함수는 줄을 그대로 돌려주므로 UTF-16 변환 없이 건너뛸 수 있다(스타일 줄은 대부분 여기서 끝난다).
fn may_need_erase_strip(bytes: &str) -> bool {
    let b = bytes.as_bytes();
    let n = b.len();
    let mut i = 0;
    while i < n {
        let v = b[i];
        if v == 0xc2 && b.get(i + 1) == Some(&0x9b) {
            return true;
        }
        if v == 0x1b && i == n - 1 {
            return true;
        }
        if v != 0x1b || b.get(i + 1) != Some(&0x5b) {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        loop {
            match b.get(j) {
                Some(&c) if (0x40..=0x7e).contains(&c) => {
                    if c == 0x4a || c == 0x4b {
                        return true;
                    }
                    i = j + 1;
                    break;
                }
                Some(&c) if (0x20..=0x3f).contains(&c) => j += 1,
                _ => return true,
            }
        }
    }
    false
}

/// 터미널 쓰기 경계에서 복사 APC(`ESC _ AGJC_COPY…: … ESC \`)를 지운다.
pub fn strip_copy_apcs(data: &str) -> String {
    const MARKER: &str = "\x1b_AGJC_COPY";
    if !data.contains(MARKER) {
        return data.to_string();
    }
    let mut out = String::with_capacity(data.len());
    let mut rest = data;
    while let Some(i) = rest.find(MARKER) {
        out.push_str(&rest[..i]);
        let tail = &rest[i + MARKER.len()..];
        // `[A-Z_]*:[^\x1b]*\x1b\\`
        let kind = tail.bytes().take_while(|b| b.is_ascii_uppercase() || *b == b'_').count();
        let ok = tail.as_bytes().get(kind) == Some(&b':') && {
            let body = &tail[kind + 1..];
            let body_len = body.bytes().take_while(|b| *b != 0x1b).count();
            body.as_bytes().get(body_len) == Some(&0x1b) && body.as_bytes().get(body_len + 1) == Some(&b'\\')
        };
        if ok {
            let body = &tail[kind + 1..];
            let body_len = body.bytes().take_while(|b| *b != 0x1b).count();
            rest = &body[body_len + 2..];
        } else {
            out.push_str(MARKER);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn render_failure(name: &str) -> Vec<String> {
    vec![format!("[render error: {name}]")]
}

/// 렌더가 패닉해도 TUI가 죽지 않게 대체 줄을 낸다. 지우기 제어는 제거한다.
pub fn safe_render_component(component: &ComponentRef, width: usize) -> Vec<String> {
    let name = component.try_borrow().map_or("Component", |c| c.name());
    match catch_unwind(AssertUnwindSafe(|| component.borrow_mut().render(width))) {
        Ok(lines) => lines.into_iter().map(|l| if may_need_erase_strip(&l) { strip_terminal_erase_controls(&l) } else { l }).collect(),
        Err(_) => render_failure(name),
    }
}

thread_local! {
    static RESIZE_INVALIDATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 지금 도는 `invalidate`가 창 크기 변화 때문인가. 크기 변화는 테마·터미널 정보가 그대로라, 폭에 매이지 않는 기억(마크다운 코드 강조·다른 폭의 렌더 결과)은
/// 지킬 수 있다(원본은 `invalidate`가 컴포넌트별 기억만 비우고 모듈 수준 LRU 렌더 캐시는 폭을 키에 넣어 그대로 둔다). 테마 변경 등 다른 `invalidate`는 모두 비운다.
pub fn invalidating_for_resize() -> bool {
    RESIZE_INVALIDATION.with(std::cell::Cell::get)
}

/// `f` 안에서 `invalidating_for_resize()`가 참이다.
pub fn with_resize_invalidation<R>(f: impl FnOnce() -> R) -> R {
    let prev = RESIZE_INVALIDATION.with(|c| c.replace(true));
    let out = f();
    RESIZE_INVALIDATION.with(|c| c.set(prev));
    out
}

/// 렌더만 안전하게(지우기 제어 제거 없이) 부른다. 컨테이너가 자식을 이어 붙일 때 쓴다.
fn safe_render_raw(component: &ComponentRef, width: usize) -> Vec<String> {
    let name = component.try_borrow().map_or("Component", |c| c.name());
    match catch_unwind(AssertUnwindSafe(|| component.borrow_mut().render(width))) {
        Ok(lines) => lines,
        Err(_) => render_failure(name),
    }
}

/// 앵커 렌더도 패닉을 가둔다(실패하면 대체 줄 하나에 앵커 없음). 컨테이너가 자식을 이어 붙일 때 쓴다.
fn safe_render_raw_with_anchors(component: &ComponentRef, width: usize) -> crate::viewport_anchor::ViewportAnchorRender {
    let name = component.try_borrow().map_or("Component", |c| c.name());
    match catch_unwind(AssertUnwindSafe(|| component.borrow_mut().render_with_viewport_anchors(width))) {
        Ok(rendered) => rendered,
        Err(_) => crate::viewport_anchor::ViewportAnchorRender { lines: render_failure(name), anchors: vec![None] },
    }
}

/// TUI가 루트 자식을 앵커 렌더할 때 쓰는 안전 래퍼: 지우기 제어는 줄에서 지운다(줄 수는 그대로라 앵커 평행은 유지된다).
pub fn safe_render_component_with_anchors(component: &ComponentRef, width: usize) -> crate::viewport_anchor::ViewportAnchorRender {
    let mut rendered = safe_render_raw_with_anchors(component, width);
    for line in rendered.lines.iter_mut() {
        if may_need_erase_strip(line) {
            *line = strip_terminal_erase_controls(line);
        }
    }
    rendered
}

/// 줄 수 세기도 렌더처럼 패닉을 가둔다(실패하면 대체 줄 하나로 센다).
fn safe_rendered_rows(component: &ComponentRef, width: usize) -> usize {
    let name = component.try_borrow().map_or("Component", |c| c.name());
    match catch_unwind(AssertUnwindSafe(|| component.borrow_mut().rendered_rows(width))) {
        Ok(rows) => rows,
        Err(_) => render_failure(name).len(),
    }
}

/// 자식을 세로로 쌓는 컨테이너.
#[derive(Default)]
pub struct Container {
    pub children: Vec<ComponentRef>,
    disposed: bool,
    render_revision: u64,
}

impl Container {
    pub fn new() -> Self {
        Self::default()
    }
    fn advance(&mut self) {
        self.render_revision += 1;
    }
    pub fn render_revision(&self) -> u64 {
        self.render_revision
    }
    pub fn add_child(&mut self, c: ComponentRef) {
        self.children.push(c);
        self.advance();
    }
    /// 자식을 빼고 `dispose`를 부른다.
    pub fn remove_child(&mut self, c: &ComponentRef) {
        if let Some(i) = self.children.iter().position(|x| Rc::ptr_eq(x, c)) {
            let removed = self.children.remove(i);
            removed.borrow_mut().dispose();
            self.advance();
        }
    }
    /// 자식을 빼되 `dispose`는 부르지 않는다.
    pub fn detach_child(&mut self, c: &ComponentRef) {
        if let Some(i) = self.children.iter().position(|x| Rc::ptr_eq(x, c)) {
            self.children.remove(i);
            self.advance();
        }
    }
    pub fn has_live_child(&self, c: &ComponentRef) -> bool {
        !self.disposed && self.children.iter().any(|x| Rc::ptr_eq(x, c))
    }
    pub fn clear(&mut self) {
        for c in self.children.drain(..) {
            c.borrow_mut().dispose();
        }
        self.advance();
    }
    pub fn detach_all(&mut self) {
        self.children.clear();
        self.advance();
    }
    pub fn replace_children(&mut self, children: Vec<ComponentRef>) {
        self.children = children;
        self.advance();
    }
    pub fn dispose_all(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        for c in &self.children {
            c.borrow_mut().dispose();
        }
        self.advance();
    }
    pub fn invalidate_all(&mut self) {
        for c in &self.children {
            c.borrow_mut().invalidate();
        }
        self.advance();
    }
}

impl Component for Container {
    fn render(&mut self, width: usize) -> Vec<String> {
        let width = width.max(1);
        let mut lines = Vec::new();
        for c in &self.children {
            lines.extend(safe_render_raw(c, width));
        }
        lines
    }
    /// 원본 `Container.renderWithViewportAnchors`: 자식마다 앵커 렌더를 부르고 줄·앵커를 평행하게 이어 붙인다.
    fn render_with_viewport_anchors(&mut self, width: usize) -> crate::viewport_anchor::ViewportAnchorRender {
        let width = width.max(1);
        let mut lines = Vec::new();
        let mut anchors = Vec::new();
        for c in &self.children {
            let rendered = safe_render_raw_with_anchors(c, width);
            lines.extend(rendered.lines);
            anchors.extend(rendered.anchors);
        }
        crate::viewport_anchor::ViewportAnchorRender { lines, anchors }
    }
    fn rendered_rows(&mut self, width: usize) -> usize {
        let width = width.max(1);
        self.children.iter().map(|c| safe_rendered_rows(c, width)).sum()
    }
    fn invalidate(&mut self) {
        self.invalidate_all();
    }
    fn dispose(&mut self) {
        self.dispose_all();
    }
    fn name(&self) -> &'static str {
        "Container"
    }
    fn contains_component(&self, target: &ComponentRef) -> bool {
        self.children.iter().any(|c| Rc::ptr_eq(c, target) || c.borrow().contains_component(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 지우기_제거_사전_검사는_전체_함수와_어긋나지_않는다() {
        // 조각을 이어 붙인 문자열 전부에서: 사전 검사가 `false`이면 전체 함수는 줄을 그대로 돌려준다.
        let parts = ["", "a", "평", "\x1b", "\x1b[", "[", "31", "m", "J", "K", ";", "?", "\u{9b}", "\u{9b}2K", "\x1b[2K", "\x1b[31m", "\x1b_x\x07", "\x1b]8;;u\x1b\\", "\x1b[1;2", "\t", "~", "\x1b[!p"];
        let mut checked = 0;
        for a in parts {
            for b in parts {
                for c in parts {
                    for d in parts {
                        let line = format!("{a}{b}{c}{d}");
                        if !may_need_erase_strip(&line) {
                            assert_eq!(strip_terminal_erase_controls(&line), line, "{line:?}");
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 1000);
    }

    #[test]
    fn 지우기_제어만_제거한다() {
        assert_eq!(strip_terminal_erase_controls("a\x1b[2Jb\x1b[Kc\x1b[31md"), "abc\x1b[31md");
        assert_eq!(strip_terminal_erase_controls("x\x1b"), "x");
        assert_eq!(strip_terminal_erase_controls("y\x1b[12"), "y");
        assert_eq!(strip_terminal_erase_controls("평문"), "평문");
    }

    #[test]
    fn 복사_apc_제거() {
        assert_eq!(strip_copy_apcs("a\x1b_AGJC_COPY:id:x:y\x1b\\b"), "ab");
        assert_eq!(strip_copy_apcs("a\x1b_AGJC_COPY_ORIGIN:n\x1b\\b"), "ab");
        assert_eq!(strip_copy_apcs("a\x1b_AGJC_COPYx"), "a\x1b_AGJC_COPYx");
    }

    struct Panics;
    impl Component for Panics {
        fn render(&mut self, _: usize) -> Vec<String> {
            panic!("고의")
        }
        fn name(&self) -> &'static str {
            "Panics"
        }
    }

    #[test]
    fn 렌더_패닉은_대체_줄() {
        let c = component_ref(Panics);
        assert_eq!(safe_render_component(&c, 10), vec!["[render error: Panics]".to_string()]);
    }
}
