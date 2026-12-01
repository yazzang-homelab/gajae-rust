//! 진단 기다리기(원본 `lsp/index.ts`의 `waitForDiagnostics`·`getAcceptedDiagnostics`).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::client::LspClient;
use super::sig::{R, Sig};
use super::utils::Diagnostic;

pub struct WaitOptions<'a> {
    pub timeout_ms: u64,
    pub sig: Option<&'a Sig>,
    pub min_version: Option<u64>,
    pub expected_document_version: Option<i64>,
    pub allow_unversioned: bool,
}

impl Default for WaitOptions<'_> {
    fn default() -> Self {
        Self { timeout_ms: 3000, sig: None, min_version: None, expected_document_version: None, allow_unversioned: true }
    }
}

fn accepted(client: &LspClient, uri: &str, expected: Option<i64>, allow_unversioned: bool) -> Option<Vec<Diagnostic>> {
    let map = client.diagnostics.lock().expect("락");
    let published = map.get(uri)?;
    let Some(expected) = expected else { return Some(published.diagnostics.clone()) };
    if published.version == Some(expected) || (allow_unversioned && published.version.is_none()) {
        return Some(published.diagnostics.clone());
    }
    None
}

/// 새 진단이 올 때까지 100ms마다 본다. 시간이 다 되면 마지막으로 받아들일 수 있는 것(없으면 빈 목록).
pub async fn wait_for_diagnostics(client: &Arc<LspClient>, uri: &str, opts: WaitOptions<'_>) -> R<Vec<Diagnostic>> {
    let start = Instant::now();
    let version_ok = |min: Option<u64>| min.is_none_or(|m| client.diagnostics_version.load(Ordering::SeqCst) > m);
    while start.elapsed() < Duration::from_millis(opts.timeout_ms) {
        super::sig::check(opts.sig)?;
        if let Some(d) = accepted(client, uri, opts.expected_document_version, opts.allow_unversioned)
            && version_ok(opts.min_version)
        {
            return Ok(d);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !version_ok(opts.min_version) {
        return Ok(Vec::new());
    }
    Ok(accepted(client, uri, opts.expected_document_version, opts.allow_unversioned).unwrap_or_default())
}
