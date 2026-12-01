//! 편집 엔진 공용 오류. `Display`가 곧 모델에 가는 문구다(원본 pi-edit `EditError`에서 이 이식에 쓰는 갈래만 남겼다).

/// 파싱·위치 찾기·적용 중 실패.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    /// 패치 본문을 읽지 못했다. `line`은 알 때만 있다.
    #[error("{message}")]
    Parse { message: String, line: Option<u32> },
    /// 읽었으나 적용하지 못했다(없는 파일, 겹침, 변경 없음 …).
    #[error("{0}")]
    Apply(String),
    /// 검색 앵커를 본문에서 찾지 못했다.
    #[error("{0}")]
    Match(String),
}

impl EditError {
    pub fn parse(message: impl Into<String>) -> Self {
        Self::Parse { message: message.into(), line: None }
    }

    pub fn apply(message: impl Into<String>) -> Self {
        Self::Apply(message.into())
    }

    pub fn matched(message: impl Into<String>) -> Self {
        Self::Match(message.into())
    }
}
