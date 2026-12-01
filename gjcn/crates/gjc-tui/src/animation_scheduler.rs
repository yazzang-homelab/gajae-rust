//! 공유 애니메이션 시계(원본 `packages/tui/src/animation-scheduler.ts`).
//! 같은 주기(16ms/80ms)의 콜백을 하나의 간격 시계로 묶는다. 타이머 스레드 대신 호출자가 `tick(now_ms)`를 부르며,
//! 간격마다 한 번 돌고 첫 등록 때 시계가 시작된다. 출력 대기열이 막혀 있으면(64KiB 초과) 그 틱 전체를 건너뛴다 —
//! 장식용 틱은 버려도 다음 틱이 살아 있는 상태로 다시 그리지만, 내용 렌더에는 이 건너뜀을 쓰면 안 된다.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnimationCadence {
    Ms16 = 16,
    Ms80 = 80,
}

impl AnimationCadence {
    pub const fn ms(self) -> u64 {
        self as u64
    }
}

pub const DEFAULT_CONGESTION_THRESHOLD_BYTES: usize = 64 * 1024;

pub type AnimationCallback = Box<dyn FnMut(f64)>;

struct Bucket {
    callbacks: Vec<(u64, AnimationCallback)>,
    /// 시계가 돌고 있으면 다음 틱 시각(ms).
    next_due: Option<u64>,
    started_timers: usize,
}

pub struct AnimationScheduler {
    buckets: BTreeMap<AnimationCadence, Bucket>,
    next_id: u64,
    skipped_ticks: usize,
    /// 출력 대기 바이트 조회기. `None`이면 막히지 않은 것으로 본다.
    buffered_output_bytes: Option<Box<dyn Fn() -> Option<usize>>>,
}

impl Default for AnimationScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl AnimationScheduler {
    pub fn new() -> Self {
        Self { buckets: BTreeMap::new(), next_id: 0, skipped_ticks: 0, buffered_output_bytes: None }
    }

    fn output_is_congested(&self) -> bool {
        self.buffered_output_bytes.as_ref().and_then(|p| p()).is_some_and(|b| b > DEFAULT_CONGESTION_THRESHOLD_BYTES)
    }

    pub fn set_buffered_output_bytes_probe(&mut self, probe: Option<Box<dyn Fn() -> Option<usize>>>) {
        self.buffered_output_bytes = probe;
    }

    /// 콜백을 등록한다. 해당 주기 시계가 멈춰 있으면 `now_ms`부터 시작한다. 반환값은 `unregister`에 쓴다.
    pub fn register(&mut self, callback: AnimationCallback, cadence: AnimationCadence, now_ms: u64) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let bucket = self.buckets.entry(cadence).or_insert_with(|| Bucket { callbacks: Vec::new(), next_due: None, started_timers: 0 });
        bucket.callbacks.push((id, callback));
        if bucket.next_due.is_none() {
            bucket.next_due = Some(now_ms + cadence.ms());
            bucket.started_timers += 1;
        }
        id
    }

    /// 등록 해제. 마지막 콜백이면 해당 주기 시계를 멈춘다. 이미 해제됐으면 무시한다.
    pub fn unregister(&mut self, id: u64) {
        for bucket in self.buckets.values_mut() {
            if let Some(i) = bucket.callbacks.iter().position(|(cid, _)| *cid == id) {
                drop(bucket.callbacks.remove(i));
                if bucket.callbacks.is_empty() {
                    bucket.next_due = None;
                }
                return;
            }
        }
    }

    /// 다음 틱 시각(ms). 시계가 하나도 안 돌면 `None`.
    pub fn next_deadline(&self) -> Option<u64> {
        self.buckets.values().filter_map(|b| b.next_due).min()
    }

    /// `now_ms`까지 도래한 틱을 돈다. 한 콜백의 패닉은 다른 콜백을 막지 않는다.
    pub fn tick(&mut self, now_ms: u64) {
        let cadences: Vec<AnimationCadence> = self.buckets.keys().copied().collect();
        for cadence in cadences {
            let due = self.buckets[&cadence].next_due.is_some_and(|d| now_ms >= d);
            if !due {
                continue;
            }
            let b = self.buckets.get_mut(&cadence).expect("버킷");
            b.next_due = Some(b.next_due.unwrap_or(now_ms) + cadence.ms() * ((now_ms - b.next_due.unwrap_or(now_ms)) / cadence.ms() + 1));
            if self.output_is_congested() {
                self.skipped_ticks += 1;
                continue;
            }
            let b = self.buckets.get_mut(&cadence).expect("버킷");
            for (_, cb) in &mut b.callbacks {
                // 한 콜백이 패닉해도 공유 시계는 계속 돈다.
                let _ = catch_unwind(AssertUnwindSafe(|| cb(now_ms as f64)));
            }
        }
    }

    pub fn active_timer_count(&self, cadence: Option<AnimationCadence>) -> usize {
        match cadence {
            Some(c) => usize::from(self.buckets.get(&c).is_some_and(|b| b.next_due.is_some())),
            None => self.buckets.values().filter(|b| b.next_due.is_some()).count(),
        }
    }

    pub fn registrant_count(&self, cadence: Option<AnimationCadence>) -> usize {
        match cadence {
            Some(c) => self.buckets.get(&c).map_or(0, |b| b.callbacks.len()),
            None => self.buckets.values().map(|b| b.callbacks.len()).sum(),
        }
    }

    pub fn started_timer_count(&self, cadence: Option<AnimationCadence>) -> usize {
        match cadence {
            Some(c) => self.buckets.get(&c).map_or(0, |b| b.started_timers),
            None => self.buckets.values().map(|b| b.started_timers).sum(),
        }
    }

    pub fn skipped_tick_count(&self) -> usize {
        self.skipped_ticks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn 같은_주기는_시계_하나를_공유한다() {
        let mut s = AnimationScheduler::new();
        let (a, b) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (a2, b2) = (Rc::clone(&a), Rc::clone(&b));
        let ia = s.register(Box::new(move |_| a2.set(a2.get() + 1)), AnimationCadence::Ms80, 0);
        let _ib = s.register(Box::new(move |_| b2.set(b2.get() + 1)), AnimationCadence::Ms80, 10);
        assert_eq!(s.started_timer_count(None), 1);
        s.tick(79);
        assert_eq!((a.get(), b.get()), (0, 0));
        s.tick(80);
        assert_eq!((a.get(), b.get()), (1, 1));
        s.unregister(ia);
        s.unregister(ia);
        s.tick(160);
        assert_eq!((a.get(), b.get()), (1, 2));
        assert_eq!(s.registrant_count(None), 1);
    }

    #[test]
    fn 마지막_해제는_시계를_멈추고_다시_등록하면_새로_시작한다() {
        let mut s = AnimationScheduler::new();
        let id = s.register(Box::new(|_| {}), AnimationCadence::Ms16, 0);
        assert_eq!(s.active_timer_count(Some(AnimationCadence::Ms16)), 1);
        s.unregister(id);
        assert_eq!(s.active_timer_count(None), 0);
        assert_eq!(s.next_deadline(), None);
        s.register(Box::new(|_| {}), AnimationCadence::Ms16, 1000);
        assert_eq!(s.started_timer_count(Some(AnimationCadence::Ms16)), 2);
        assert_eq!(s.next_deadline(), Some(1016));
    }

    #[test]
    fn 막힌_출력이면_틱_전체를_건너뛴다() {
        let mut s = AnimationScheduler::new();
        let n = Rc::new(Cell::new(0));
        let n2 = Rc::clone(&n);
        s.register(Box::new(move |_| n2.set(n2.get() + 1)), AnimationCadence::Ms16, 0);
        s.set_buffered_output_bytes_probe(Some(Box::new(|| Some(DEFAULT_CONGESTION_THRESHOLD_BYTES + 1))));
        s.tick(16);
        assert_eq!((n.get(), s.skipped_tick_count()), (0, 1));
        s.set_buffered_output_bytes_probe(Some(Box::new(|| Some(DEFAULT_CONGESTION_THRESHOLD_BYTES))));
        s.tick(32);
        assert_eq!(n.get(), 1);
    }

    #[test]
    fn 콜백_패닉은_형제를_막지_않는다() {
        let mut s = AnimationScheduler::new();
        let n = Rc::new(Cell::new(0));
        let n2 = Rc::clone(&n);
        s.register(Box::new(|_| panic!("고의")), AnimationCadence::Ms80, 0);
        s.register(Box::new(move |_| n2.set(n2.get() + 1)), AnimationCadence::Ms80, 0);
        s.tick(80);
        assert_eq!(n.get(), 1);
    }
}
