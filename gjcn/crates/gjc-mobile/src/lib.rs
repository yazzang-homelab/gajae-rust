//! gajae-mobile 앱과 gjc 세션을 잇는 브리지.
//!
//! 원본은 gajae-mobile의 `bridge/`(TypeScript/Bun, 커밋 `3f85b7287478f86c0f531f33e3472a99785b011a`, AGPL-3.0)다.
//! 앱(iOS, Android)은 고치지 않고 그대로 쓰도록 앱↔브리지 규약을 원본과 같게 맞춘다. 동작 계약은 `appclone/recon/10-app-bridge.md`.
//!
//! - [`crypto`]: 종단 간 암호화 `gjcm-e2ee-v1`(키 유도, 프레임 봉인, 페어링 증명).
//! - [`state`]: 상태 디렉터리(`GJCM_HOME`): 호스트 신원, 기기, 페어링 코드. 원본과 같은 파일 형식.
//! - [`offer`], [`qr`]: 페어링 링크와 QR, 엔드포인트 탐색.
//! - [`handshake`], [`server`]: WebSocket 문(hello/welcome, 봉인 프레임, HTTP 몇 개).
//! - [`router`]: 폰의 RPC 메서드를 허브와 업로드로 나눠 보낸다.
//! - [`hub`]: 세션 허브(gjc ACP 프로세스 하나를 여러 폰에 나눠 준다). [`acp`]는 그 프로세스와의 JSON-RPC.
//! - [`uploads`], [`saved_sessions`], [`throughput`], [`host_asks`], [`tmux`], [`sdk_cli`]: 허브가 쓰는 독립 모듈.
//! - [`cli`]: 명령줄(`serve`, `pair`, `devices`, `revoke`).
//!
//! 실행 모델: tokio `current_thread` 런타임과 `LocalSet`. 상태는 `Rc`·`RefCell`이고 스레드를 넘지 않는다.

pub mod acp;
pub mod cli;
pub mod crypto;
pub mod handshake;
pub mod host_asks;
pub mod hub;
pub mod offer;
pub mod qr;
pub mod router;
pub mod rpc;
pub mod saved_sessions;
pub mod sdk_cli;
pub mod server;
pub mod state;
pub mod throughput;
pub mod tmux;
pub mod uploads;
pub mod util;
