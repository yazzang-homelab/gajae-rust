//! 중단 신호: 호출자 취소와 도구 시간 제한을 합친 것(원본 `AbortSignal.any([caller, timeout])`).

use std::future::Future;
use std::time::Instant;

use gjc_core::Cancel;

/// LSP 작업 오류.
#[derive(Debug, Clone)]
pub enum LspErr {
    /// 취소 또는 시간 제한(원본 `ToolAbortError`).
    Abort,
    /// 서버·전송 오류 글.
    Msg(String),
    /// 원본 `ToolError`: 모델에게 그대로 던지는 오류.
    Tool(String),
}

impl std::fmt::Display for LspErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Abort => f.write_str("Operation aborted"),
            Self::Msg(m) | Self::Tool(m) => f.write_str(m),
        }
    }
}

impl From<String> for LspErr {
    fn from(m: String) -> Self {
        Self::Msg(m)
    }
}

pub type R<T> = Result<T, LspErr>;

/// 호출 하나의 중단 신호.
#[derive(Clone)]
pub struct Sig {
    pub cancel: Cancel,
    pub deadline: Instant,
}

impl Sig {
    pub fn new(cancel: Cancel, deadline: Instant) -> Self {
        Self { cancel, deadline }
    }

    /// 호출자가 취소했는가(시간 제한과 구분한다).
    pub fn caller_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn is_aborted(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }

    /// 원본 `throwIfAborted`.
    pub fn check(&self) -> R<()> {
        if self.is_aborted() { Err(LspErr::Abort) } else { Ok(()) }
    }

    /// 신호가 서는 순간까지 기다린다.
    pub async fn aborted(&self) {
        let deadline = tokio::time::Instant::from_std(self.deadline);
        tokio::select! {
            () = self.cancel.cancelled() => {}
            () = tokio::time::sleep_until(deadline) => {}
        }
    }

    /// 원본 `untilAborted`: 작업을 신호와 겨룬다.
    pub async fn run<T>(&self, fut: impl Future<Output = T>) -> R<T> {
        self.check()?;
        tokio::select! {
            v = fut => Ok(v),
            () = self.aborted() => Err(LspErr::Abort),
        }
    }
}

/// 신호가 없을 수도 있는 호출을 위한 도우미.
pub fn check(sig: Option<&Sig>) -> R<()> {
    sig.map_or(Ok(()), Sig::check)
}
