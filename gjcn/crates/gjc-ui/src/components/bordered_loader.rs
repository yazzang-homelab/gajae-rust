//! 테두리로 감싼 로더(원본 `components/bordered-loader.ts`, 훅 UI용).
//! 원본의 `tui` 인자는 애니메이션 시계(`scheduler`)·렌더 요청(`request_render`)·시작 시각(`now_ms`)으로 풀어 받는다.
//! `AbortSignal` 대신 `aborted()`를 둔다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::animation_scheduler::AnimationScheduler;
use gjc_tui::component::{Component, ComponentRef, Container, component_ref};
use gjc_tui::components::{CancellableLoader, Loader, LoaderOptions, Spacer, StyleFn, Text};

use super::dynamic_border::DynamicBorder;
use crate::theme::Theme;
use crate::theme_keys::ThemeColor;

pub struct BorderedLoader {
    container: Container,
    loader: Rc<RefCell<CancellableLoader>>,
}

impl BorderedLoader {
    pub fn new(scheduler: Rc<RefCell<AnimationScheduler>>, request_render: Rc<dyn Fn()>, theme: Rc<Theme>, message: &str, env: &dyn Fn(&str) -> Option<String>, now_ms: u64) -> Self {
        let t = theme.clone();
        let border_color: StyleFn = Rc::new(move |s| t.fg(ThemeColor::Border, s));
        let mut container = Container::new();
        container.add_child(component_ref(DynamicBorder::new(Some(border_color.clone()))));
        let (ta, tm) = (theme.clone(), theme.clone());
        let spinner: StyleFn = Rc::new(move |s| ta.fg(ThemeColor::Accent, s));
        let message_color: StyleFn = Rc::new(move |s| tm.fg(ThemeColor::Muted, s));
        let loader = Rc::new(RefCell::new(CancellableLoader::new(Loader::new(scheduler, request_render, spinner, message_color, message, None, LoaderOptions::default(), env, now_ms))));
        let loader_ref: ComponentRef = loader.clone();
        container.add_child(loader_ref);
        container.add_child(component_ref(Spacer::new(1)));
        container.add_child(component_ref(Text::new(theme.fg(ThemeColor::Muted, "esc cancel"), 1, 0, None)));
        container.add_child(component_ref(Spacer::new(1)));
        container.add_child(component_ref(DynamicBorder::new(Some(border_color))));
        Self { container, loader }
    }

    /// Esc로 취소됐는지(원본 `signal.aborted`).
    pub fn aborted(&self) -> bool {
        self.loader.borrow().aborted()
    }

    pub fn set_on_abort(&mut self, f: Option<Box<dyn FnMut()>>) {
        self.loader.borrow_mut().on_abort = f;
    }
}

impl Component for BorderedLoader {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }
    fn handle_input(&mut self, data: &str) -> bool {
        self.loader.borrow_mut().handle_input(data);
        true
    }
    fn invalidate(&mut self) {
        self.container.invalidate();
    }
    fn dispose(&mut self) {
        self.loader.borrow_mut().dispose();
    }
    fn name(&self) -> &'static str {
        "BorderedLoader"
    }
}
