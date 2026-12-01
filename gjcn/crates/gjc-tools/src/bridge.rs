//! 클라이언트 위임(원본 `session/client-bridge.ts`의 `ClientBridge`): ACP 클라이언트가 `fs.readTextFile`·`fs.writeTextFile`을 알리면
//! read·write 도구가 디스크 대신 클라이언트의 편집기 버퍼를 읽고 쓴다(`tools/read.ts` 2415 `#routeReadThroughBridge`,
//! `tools/write.ts` 686 `#routeWriteThroughBridge`). 터미널 위임은 원본 세션 호스트가 연결하지 않으므로 없다.
//!
//! 세션 호스트 프로세스에 하나만 있다(원본은 세션마다 `setSdkClientBridge`). 호스트가 임대를 받으면 [`set_client_bridge`]로 넣고 임대가
//! 사라지면 뺀다.

use std::sync::{Arc, RwLock};

use futures::future::BoxFuture;

/// 위임 요청의 실패. `unavailable`이면 전송 경로가 없다는 뜻이라 도구가 디스크로 물러선다(원본 `isExplicitTransportUnavailable`).
/// 그 밖의 실패는 클라이언트의 판단(거절)이므로 디스크로 우회하지 않고 도구 오류로 올린다.
#[derive(Debug, Clone)]
pub struct BridgeError {
    pub unavailable: bool,
    pub message: String,
}

pub trait ClientBridge: Send + Sync {
    /// (읽기, 쓰기) 위임 능력.
    fn capabilities(&self) -> (bool, bool);
    /// `call_id`는 이 위임을 일으킨 도구 호출의 id다(호스트가 그 호출의 시작 이벤트를 내보낸 뒤에 요청을 보내려고 쓴다).
    fn read_text(&self, call_id: Option<String>, path: String) -> BoxFuture<'static, Result<String, BridgeError>>;
    fn write_text(&self, call_id: Option<String>, path: String, content: String) -> BoxFuture<'static, Result<(), BridgeError>>;
}

thread_local! {
    static CALL_ID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// 이 스레드에서 도는 도구 본문이 위임을 부르면 `call_id`를 단다(`spawn_blocking` 안에서 쓴다).
pub(crate) fn with_call<T>(call_id: &str, f: impl FnOnce() -> T) -> T {
    CALL_ID.with(|c| *c.borrow_mut() = Some(call_id.to_string()));
    let out = f();
    CALL_ID.with(|c| *c.borrow_mut() = None);
    out
}

fn current_call() -> Option<String> {
    CALL_ID.with(|c| c.borrow().clone())
}

static BRIDGE: RwLock<Option<Arc<dyn ClientBridge>>> = RwLock::new(None);

pub fn set_client_bridge(bridge: Option<Arc<dyn ClientBridge>>) {
    *BRIDGE.write().unwrap_or_else(std::sync::PoisonError::into_inner) = bridge;
}

pub fn client_bridge() -> Option<Arc<dyn ClientBridge>> {
    BRIDGE.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// 읽기 위임이 있으면 그 파일의 클라이언트 쪽 글을 받는다. 위임이 없으면 `None`.
/// 도구 스레드(`spawn_blocking`)에서 부른다.
pub(crate) fn read_through(path: &str) -> Option<Result<String, BridgeError>> {
    let bridge = client_bridge().filter(|b| b.capabilities().0)?;
    Some(tokio::runtime::Handle::current().block_on(bridge.read_text(current_call(), path.to_string())))
}

/// 쓰기 위임이 있으면 클라이언트에 쓴다. 위임이 없으면 `None`.
pub(crate) fn write_through(path: &str, content: &str) -> Option<Result<(), BridgeError>> {
    let bridge = client_bridge().filter(|b| b.capabilities().1)?;
    Some(tokio::runtime::Handle::current().block_on(bridge.write_text(current_call(), path.to_string(), content.to_string())))
}
