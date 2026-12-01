//! 앱에 돌려주는 RPC 오류. 원본의 `AcpError`(`bridge/src/acp.ts:23-31`)와, 그렇지 않은 일반 예외를 한 형으로 다룬다.

use serde_json::Value;

/// RPC 오류. 앱에는 `{code, message, data}`로 간다(`server.ts:258-262`).
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    /// JSON-RPC 오류 코드. 일반 예외는 `-32603`.
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
    /// 원본에서 `AcpError`였는지. 일반 예외(`Error`, `TypeError`)는 `false`다(`error instanceof AcpError`를 가르는 곳이 있다).
    pub acp: bool,
}

/// 일반 예외의 코드(`server.ts:258`).
pub const INTERNAL: i64 = -32603;

impl RpcError {
    /// 원본의 `new AcpError(code, message)`.
    pub fn new(code: i64, message: impl Into<String>) -> RpcError {
        RpcError { code, message: message.into(), data: None, acp: true }
    }

    /// 원본의 `new AcpError(code, message, data)`.
    pub fn with_data(code: i64, message: impl Into<String>, data: Value) -> RpcError {
        RpcError { code, message: message.into(), data: Some(data), acp: true }
    }

    /// 원본의 `new Error(message)`(또는 실행 중 난 `TypeError`). 앱에는 `-32603`으로 간다.
    pub fn plain(message: impl Into<String>) -> RpcError {
        RpcError { code: INTERNAL, message: message.into(), data: None, acp: false }
    }

    /// `data.code`(gjc가 실패 종류를 적는 짧은 식별자).
    pub fn kind(&self) -> Option<&str> {
        self.data.as_ref()?.get("code")?.as_str()
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// RPC 결과.
pub type RpcResult<T = Value> = Result<T, RpcError>;
