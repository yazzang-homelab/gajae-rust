//! 여러 모듈이 같이 쓰는 작은 도구: 한 번 정해지는 값(JS Promise 흉내), 시각, UUID.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;

/// 한 번 정해지고 여러 곳에서 기다릴 수 있는 값. JS의 Promise를 여러 `await`가 같이 기다리는 것과 같다.
pub struct Promise<T: Clone>(Rc<PromiseInner<T>>);

struct PromiseInner<T> {
    value: RefCell<Option<T>>,
    notify: Notify,
}

impl<T: Clone> Clone for Promise<T> {
    fn clone(&self) -> Self {
        Promise(self.0.clone())
    }
}

impl<T: Clone> Default for Promise<T> {
    fn default() -> Self {
        Promise::new()
    }
}

impl<T: Clone> Promise<T> {
    pub fn new() -> Promise<T> {
        Promise(Rc::new(PromiseInner { value: RefCell::new(None), notify: Notify::new() }))
    }

    pub fn resolved(value: T) -> Promise<T> {
        let promise = Promise::new();
        promise.resolve(value);
        promise
    }

    /// 값을 정한다. 이미 정해졌으면 아무것도 하지 않는다.
    pub fn resolve(&self, value: T) {
        let mut slot = self.0.value.borrow_mut();
        if slot.is_none() {
            *slot = Some(value);
            drop(slot);
            self.0.notify.notify_waiters();
        }
    }

    pub fn is_done(&self) -> bool {
        self.0.value.borrow().is_some()
    }

    /// 값이 정해질 때까지 기다린다.
    pub async fn get(&self) -> T {
        loop {
            // 먼저 알림을 받을 준비를 하고 값을 본다: 그 사이에 정해진 값을 놓치지 않는다.
            let notified = self.0.notify.notified();
            if let Some(value) = self.0.value.borrow().clone() {
                return value;
            }
            notified.await;
        }
    }

    /// 같은 Promise인가(JS의 `===`).
    pub fn same(&self, other: &Promise<T>) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

/// 끝났는지만 알리는 Promise.
pub type Flag = Promise<()>;

/// 에포크 밀리초(JS `Date.now()`).
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// UUID v4 글(JS `crypto.randomUUID()`).
pub fn uuid_v4() -> Result<String, getrandom::Error> {
    let mut b: [u8; 16] = crate::crypto::random()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok([hex.get(0..8), hex.get(8..12), hex.get(12..16), hex.get(16..20), hex.get(20..32)].into_iter().flatten().collect::<Vec<_>>().join("-"))
}

/// JS 문자열 길이(UTF-16 단위 수).
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn 정해지기_전에_기다리던_쪽과_뒤에_온_쪽이_같은_값을_받는다() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let promise: Promise<u32> = Promise::new();
                let early = tokio::task::spawn_local({
                    let promise = promise.clone();
                    async move { promise.get().await }
                });
                tokio::task::yield_now().await;
                assert!(!promise.is_done());
                promise.resolve(7);
                promise.resolve(9);
                assert_eq!(early.await.unwrap(), 7);
                assert_eq!(promise.get().await, 7, "두 번째 resolve는 무시된다");
            })
            .await;
    }

    #[test]
    fn uuid는_v4_모양이다() {
        let id = uuid_v4().unwrap();
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert!(parts[2].starts_with('4') && matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'), "{id}");
        assert_ne!(id, uuid_v4().unwrap());
        assert_eq!(utf16_len("a가😀"), 4);
    }
}
