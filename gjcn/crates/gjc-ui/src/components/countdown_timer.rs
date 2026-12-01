//! 대화상자용 카운트다운(원본 `components/countdown-timer.ts`).
//! 원본은 `setInterval`(1초)·`setTimeout`(만료)을 쓴다. 여기에는 이벤트 루프가 없으므로 시각을 호출자가 주입하고
//! `advance(now_ms)`가 그 시각까지 도래한 타이머 이벤트를 원본 순서(같은 시각이면 만료 먼저)대로 처리한다.
//! 호출자는 `next_wakeup_ms()`까지 기다렸다가 `advance`를 부르면 된다.

use std::rc::Rc;

pub struct CountdownTimer {
    initial_ms: f64,
    remaining_seconds: f64,
    deadline_ms: f64,
    /// 다음 간격 틱 시각. 정지 상태면 `None`.
    next_interval_at: Option<f64>,
    /// 만료 시각. 정지 상태면 `None`.
    expire_at: Option<f64>,
    request_render: Option<Rc<dyn Fn()>>,
    on_tick: Box<dyn FnMut(f64)>,
    on_expire: Box<dyn FnMut()>,
}

impl CountdownTimer {
    /// 원본 생성자: 즉시 시작해 첫 `on_tick`을 부른다.
    pub fn new(timeout_ms: f64, now_ms: f64, request_render: Option<Rc<dyn Fn()>>, on_tick: Box<dyn FnMut(f64)>, on_expire: Box<dyn FnMut()>) -> Self {
        let mut t = Self {
            initial_ms: timeout_ms,
            remaining_seconds: (timeout_ms / 1000.0).ceil(),
            deadline_ms: 0.0,
            next_interval_at: None,
            expire_at: None,
            request_render,
            on_tick,
            on_expire,
        };
        t.start(now_ms);
        t
    }

    fn calculate_remaining_seconds(&self, now: f64) -> f64 {
        ((self.deadline_ms - now).max(0.0) / 1000.0).ceil()
    }

    fn render(&self) {
        if let Some(r) = &self.request_render {
            r();
        }
    }

    fn start(&mut self, now: f64) {
        self.deadline_ms = now + self.initial_ms;
        self.remaining_seconds = self.calculate_remaining_seconds(now);
        (self.on_tick)(self.remaining_seconds);
        self.render();
        self.expire_at = Some(now + self.initial_ms);
        self.next_interval_at = Some(now + 1000.0);
    }

    /// 다음에 깨어나야 할 시각(ms). 정지 상태면 `None`.
    pub fn next_wakeup_ms(&self) -> Option<f64> {
        match (self.expire_at, self.next_interval_at) {
            (Some(e), Some(i)) => Some(e.min(i)),
            (Some(e), None) => Some(e),
            (None, Some(i)) => Some(i),
            (None, None) => None,
        }
    }

    /// `now_ms`까지 도래한 이벤트를 모두 처리한다. 간격 틱은 시각이 정확히 맞는 순간의 값으로 계산한다.
    pub fn advance(&mut self, now_ms: f64) {
        while let Some(at) = self.next_wakeup_ms() {
            if at > now_ms {
                return;
            }
            // 같은 시각이면 만료 타이머가 먼저 만들어졌으므로 먼저 돈다.
            if self.expire_at == Some(at) {
                self.dispose();
                (self.on_expire)();
                continue;
            }
            self.next_interval_at = Some(at + 1000.0);
            let remaining = self.calculate_remaining_seconds(at);
            if remaining != self.remaining_seconds {
                self.remaining_seconds = remaining;
                (self.on_tick)(remaining);
            }
            self.render();
        }
    }

    /// 처음 값으로 되돌려 다시 시작한다.
    pub fn reset(&mut self, now_ms: f64) {
        self.dispose();
        self.start(now_ms);
    }

    pub fn dispose(&mut self) {
        self.next_interval_at = None;
        self.expire_at = None;
    }
}
