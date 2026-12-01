//! 스피너 로더(원본 `components/loader.ts`). `Text`를 안에 두고 애니메이션 스케줄러에 등록한다.
//! `renderScope: "layout"`은 레이아웃 전용 렌더가 이식되지 않아 일반 렌더 요청으로 처리한다(출력은 같다).

use std::cell::RefCell;
use std::rc::Rc;

use super::StyleFn;
use super::text::Text;
use crate::animation_scheduler::{AnimationCadence, AnimationScheduler};
use crate::component::Component;
use crate::terminal_capabilities::{is_remote_terminal_session, is_under_terminal_multiplexer};

const SPINNER_ADVANCE_MS: f64 = 80.0;

#[derive(Clone, Copy, Debug, Default)]
pub struct LoaderOptions {
    pub time_dependent_color: bool,
    pub layout_scope: bool,
}

fn resolve_cadence(options: &LoaderOptions, env: &dyn Fn(&str) -> Option<String>) -> AnimationCadence {
    if !options.time_dependent_color {
        return AnimationCadence::Ms80;
    }
    if is_remote_terminal_session(env) || is_under_terminal_multiplexer(env) { AnimationCadence::Ms80 } else { AnimationCadence::Ms16 }
}

struct State {
    text: Text,
    frames: Vec<String>,
    current_frame: usize,
    last_spinner_tick: f64,
    last_displayed: Option<String>,
    message: String,
    spinner_color: StyleFn,
    message_color: StyleFn,
    request_render: Rc<dyn Fn()>,
}

impl State {
    fn update_display(&mut self) {
        let frame = &self.frames[self.current_frame];
        let next = format!("{} {}", (self.spinner_color)(frame), (self.message_color)(&self.message));
        if self.last_displayed.as_deref() == Some(next.as_str()) {
            return;
        }
        self.text.set_text(next.clone());
        self.last_displayed = Some(next);
        (self.request_render)();
    }
}

pub struct Loader {
    state: Rc<RefCell<State>>,
    scheduler: Rc<RefCell<AnimationScheduler>>,
    cadence: AnimationCadence,
    animation: Option<u64>,
}

pub const DEFAULT_SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

impl Loader {
    /// `now_ms`는 시작 시각(원본 `performance.now()`), `request_render`는 `ui.requestRender`에 해당한다.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        scheduler: Rc<RefCell<AnimationScheduler>>,
        request_render: Rc<dyn Fn()>,
        spinner_color: StyleFn,
        message_color: StyleFn,
        message: &str,
        spinner_frames: Option<Vec<String>>,
        options: LoaderOptions,
        env: &dyn Fn(&str) -> Option<String>,
        now_ms: u64,
    ) -> Self {
        let frames = match spinner_frames {
            Some(f) if !f.is_empty() => f,
            _ => DEFAULT_SPINNER_FRAMES.iter().map(|s| s.to_string()).collect(),
        };
        let state = Rc::new(RefCell::new(State {
            text: Text::new("", 1, 0, None),
            frames,
            current_frame: 0,
            last_spinner_tick: 0.0,
            last_displayed: None,
            message: message.to_string(),
            spinner_color,
            message_color,
            request_render,
        }));
        let mut loader = Self { state, scheduler, cadence: resolve_cadence(&options, env), animation: None };
        loader.start(now_ms);
        loader
    }

    pub fn start(&mut self, now_ms: u64) {
        if self.animation.is_some() {
            return;
        }
        {
            let mut s = self.state.borrow_mut();
            s.last_spinner_tick = now_ms as f64;
            s.update_display();
        }
        let state = self.state.clone();
        let cb = Box::new(move |now: f64| {
            let mut s = state.borrow_mut();
            if now - s.last_spinner_tick >= SPINNER_ADVANCE_MS {
                s.current_frame = (s.current_frame + 1) % s.frames.len();
                s.last_spinner_tick = now;
            }
            s.update_display();
        });
        self.animation = Some(self.scheduler.borrow_mut().register(cb, self.cadence, now_ms));
    }

    pub fn stop(&mut self) {
        if let Some(id) = self.animation.take() {
            self.scheduler.borrow_mut().unregister(id);
        }
    }

    pub fn set_message(&mut self, message: &str) {
        let mut s = self.state.borrow_mut();
        s.message = message.to_string();
        s.update_display();
    }

    pub fn is_running(&self) -> bool {
        self.animation.is_some()
    }
}

impl Component for Loader {
    fn render(&mut self, width: usize) -> Vec<String> {
        // 맨 앞 빈 줄이 간격이다. `Text`가 이미 각 줄을 `width`에 맞춘다.
        let mut out = vec![String::new()];
        out.extend(self.state.borrow_mut().text.render(width));
        out
    }
    fn invalidate(&mut self) {
        self.state.borrow_mut().text.invalidate();
    }
    fn dispose(&mut self) {
        self.stop();
    }
    fn name(&self) -> &'static str {
        "Loader"
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn make(opts: LoaderOptions, env: &dyn Fn(&str) -> Option<String>) -> (Loader, Rc<RefCell<AnimationScheduler>>, Rc<Cell<usize>>) {
        let sched = Rc::new(RefCell::new(AnimationScheduler::new()));
        let n = Rc::new(Cell::new(0));
        let n2 = n.clone();
        let id: StyleFn = Rc::new(|s: &str| s.to_string());
        let l = Loader::new(sched.clone(), Rc::new(move || n2.set(n2.get() + 1)), id.clone(), id, "작업 중", None, opts, env, 1000);
        (l, sched, n)
    }

    #[test]
    fn 처음_표시와_프레임_전진() {
        let (mut l, sched, n) = make(LoaderOptions::default(), &|_| None);
        assert_eq!(n.get(), 1);
        assert_eq!(l.render(20), vec!["".to_string(), " ⠋ 작업 중".to_string() + &" ".repeat(10)]);
        sched.borrow_mut().tick(1080);
        assert_eq!(n.get(), 2);
        assert!(l.render(20)[1].starts_with(" ⠙ "));
        // 80ms 안에 다시 틱해도 프레임은 그대로이고 렌더도 요청하지 않는다.
        sched.borrow_mut().tick(1100);
        assert_eq!(n.get(), 2);
    }

    #[test]
    fn 메시지_바꾸면_렌더_요청하고_중지하면_등록_해제() {
        let (mut l, sched, n) = make(LoaderOptions::default(), &|_| None);
        l.set_message("끝");
        assert_eq!(n.get(), 2);
        assert!(l.render(20)[1].contains("끝"));
        l.stop();
        assert_eq!(sched.borrow().registrant_count(None), 0);
        assert!(!l.is_running());
    }

    #[test]
    fn 시간_의존_색은_로컬에서만_16ms() {
        let o = LoaderOptions { time_dependent_color: true, layout_scope: false };
        let (_l, sched, _) = make(o, &|_| None);
        assert_eq!(sched.borrow().registrant_count(Some(AnimationCadence::Ms16)), 1);
        let (_l2, sched2, _) = make(o, &|k| (k == "SSH_TTY").then(|| "/dev/pts/1".to_string()));
        assert_eq!(sched2.borrow().registrant_count(Some(AnimationCadence::Ms80)), 1);
    }
}
