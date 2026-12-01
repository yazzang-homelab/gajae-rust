//! 채팅 창으로 나가는 일을 순서대로 처리하는 줄.
//!
//! 채팅 서비스의 속도 제한(429)이나 지연으로 보내기가 몇 초씩 걸릴 수 있다. 전송 계층의 본 루프가 그것을 기다리면
//! 그동안 온 명령·버튼에 답하지 못한다(디스코드는 3초 안에 첫 응답이 없으면 인터랙션을 버린다).
//! 그래서 대화 창에 올리는 글과 카드는 이 줄에 넣어 따로 보내고, 본 루프는 바로 다음 입력을 본다.
//! 한 줄이므로 넣은 순서대로 나간다.

use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};

type Job = Box<dyn FnOnce() + Send>;

pub struct Outbox {
    /// 여러 스레드가 같이 쓰도록 잠근다.
    jobs: Mutex<Sender<Job>>,
}

impl Default for Outbox {
    fn default() -> Self {
        Outbox::new()
    }
}

impl Outbox {
    /// 처리 스레드를 띄운다. `Outbox`를 버리면 남은 일을 마저 하고 끝난다.
    pub fn new() -> Outbox {
        let (jobs, rx) = channel::<Job>();
        std::thread::spawn(move || {
            for job in rx {
                job();
            }
        });
        Outbox { jobs: Mutex::new(jobs) }
    }

    /// 일을 줄 끝에 넣고 바로 돌아온다. 넣지 못했으면(처리 스레드가 끝났음) `false`.
    pub fn push(&self, job: impl FnOnce() + Send + 'static) -> bool {
        match self.jobs.lock() {
            Ok(jobs) => jobs.send(Box::new(job)).is_ok(),
            Err(_) => false,
        }
    }

    /// 일을 줄 끝에 넣고 그 결과를 기다린다. 앞에 넣은 일이 다 끝난 뒤에 돈다. 처리 스레드가 끝났으면 `None`.
    pub fn call<R: Send + 'static>(&self, job: impl FnOnce() -> R + Send + 'static) -> Option<R> {
        let (done, result) = channel();
        let pushed = self.push(move || {
            let _ = done.send(job());
        });
        if pushed { result.recv().ok() } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn 넣은_순서대로_돌고_push는_기다리지_않는다() {
        let outbox = Outbox::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let started = Instant::now();
        for n in 0..3 {
            let seen = seen.clone();
            assert!(outbox.push(move || {
                std::thread::sleep(Duration::from_millis(60));
                seen.lock().unwrap().push(n);
            }));
        }
        assert!(started.elapsed() < Duration::from_millis(50), "push는 일이 끝나기를 기다리지 않는다");
        // call은 앞의 일이 모두 끝난 뒤에 돈다.
        let before = outbox.call({
            let seen = seen.clone();
            move || seen.lock().unwrap().clone()
        });
        assert_eq!(before, Some(vec![0, 1, 2]));
        assert!(started.elapsed() >= Duration::from_millis(180));
    }
}
