//! 안쪽 여백과 배경을 자식 전체에 적용하는 상자(원본 `components/box.ts`).
//! 원본의 해시 캐시 대신 같은 입력(폭·자식 줄·배경 표본)을 줄 그대로 견줘 이전 결과를 쓴다(해시 충돌이 없다).

use super::StyleFn;
use crate::component::{Component, ComponentRef};
use crate::utils::{apply_background_to_line, padding, visible_width};

/// 마지막 렌더의 입력과 결과. 입력이 같으면 배경 입히기를 건너뛴다.
struct Memo {
    width: usize,
    bg_sample: Option<String>,
    child_lines: Vec<String>,
    result: Vec<String>,
}

pub struct Box {
    memo: Option<Memo>,
    pub children: Vec<ComponentRef>,
    disposed: bool,
    padding_x: usize,
    padding_y: usize,
    bg_fn: Option<StyleFn>,
}

impl Box {
    pub fn new(padding_x: usize, padding_y: usize, bg_fn: Option<StyleFn>) -> Self {
        Self { memo: None, children: Vec::new(), disposed: false, padding_x, padding_y, bg_fn }
    }
    pub fn with_defaults() -> Self {
        Self::new(1, 1, None)
    }
    pub fn add_child(&mut self, c: ComponentRef) {
        self.children.push(c);
        self.memo = None;
    }
    pub fn remove_child(&mut self, c: &ComponentRef) {
        if let Some(i) = self.children.iter().position(|x| std::rc::Rc::ptr_eq(x, c)) {
            let removed = self.children.remove(i);
            self.memo = None;
            removed.borrow_mut().dispose();
        }
    }
    /// 자식을 `dispose` 없이 뺀다(떼었다 다시 붙이는 재사용용).
    pub fn detach_child(&mut self, c: &ComponentRef) {
        if let Some(i) = self.children.iter().position(|x| std::rc::Rc::ptr_eq(x, c)) {
            self.children.remove(i);
            self.memo = None;
        }
    }
    pub fn clear(&mut self) {
        self.memo = None;
        for c in self.children.drain(..) {
            c.borrow_mut().dispose();
        }
    }
    pub fn detach_all(&mut self) {
        self.memo = None;
        self.children.clear();
    }
    pub fn set_bg_fn(&mut self, f: Option<StyleFn>) {
        self.bg_fn = f;
    }

    fn apply_bg(&self, line: &str, width: usize) -> String {
        match &self.bg_fn {
            Some(f) => apply_background_to_line(line, width, |s| f(s)),
            None => {
                let need = width.saturating_sub(visible_width(line));
                format!("{line}{}", padding(need))
            }
        }
    }
}

impl Component for Box {
    fn render(&mut self, width: usize) -> Vec<String> {
        if self.children.is_empty() {
            return Vec::new();
        }
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let left = padding(self.padding_x);
        let mut child_lines: Vec<String> = Vec::new();
        for child in &self.children {
            for line in child.borrow_mut().render(content_width) {
                child_lines.push(format!("{left}{line}"));
            }
        }
        if child_lines.is_empty() {
            return Vec::new();
        }
        // 배경 함수가 바뀌었는지는 원본처럼 출력 표본으로 알아낸다.
        let bg_sample = self.bg_fn.as_ref().map(|f| f("test"));
        if let Some(m) = &self.memo
            && m.width == width
            && m.bg_sample == bg_sample
            && m.child_lines == child_lines
        {
            return m.result.clone();
        }
        let mut result = Vec::new();
        for _ in 0..self.padding_y {
            result.push(self.apply_bg("", width));
        }
        for line in &child_lines {
            result.push(self.apply_bg(line, width));
        }
        for _ in 0..self.padding_y {
            result.push(self.apply_bg("", width));
        }
        self.memo = Some(Memo { width, bg_sample, child_lines, result: result.clone() });
        result
    }
    fn invalidate(&mut self) {
        self.memo = None;
        for c in &self.children {
            c.borrow_mut().invalidate();
        }
    }
    fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        for c in &self.children {
            c.borrow_mut().dispose();
        }
    }
    fn name(&self) -> &'static str {
        "Box"
    }
}
