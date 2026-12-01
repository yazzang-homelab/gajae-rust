//! HTTP 전송의 독립 SSE 수신(GET)과 닫기(DELETE). 원본 `transports/http.ts` `startSSEListener`·`#terminateSession`·`close`.

use crate::http::HttpTransport;
use crate::sse::SseParser;
use futures::StreamExt;
use reqwest::Method;

impl HttpTransport {
    /// legacy에서 서버가 먼저 보내는 메시지를 받으려고 GET 스트림을 연다. 405이거나 실패하면 조용히 없던 일로 한다.
    /// 연결이 되면 읽기는 배경에서 계속한다.
    pub async fn start_sse_listener(&self) {
        if !self.connected() || self.is_modern() {
            return;
        }
        let mut headers = vec![("Accept".to_string(), "text/event-stream".to_string())];
        for (k, v) in self.core_headers() {
            headers.retain(|(e, _)| !e.eq_ignore_ascii_case(&k));
            headers.push((k, v));
        }
        if let Some(s) = self.session_id() {
            headers.push(("Mcp-Session-Id".to_string(), s));
        }
        let cancel = self.streams_cancel().clone();
        let response = tokio::select! {
            r = tokio::time::timeout(self.timeout_duration(), self.raw_fetch(Method::GET, &headers)) => match r { Ok(Ok(resp)) => resp, _ => return },
            _ = cancel.cancelled() => return,
        };
        if response.status().as_u16() == 405 || !response.status().is_success() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let mut parser = SseParser::new(None);
            let mut stream = response.bytes_stream();
            loop {
                let chunk = tokio::select! {
                    c = stream.next() => c,
                    _ = cancel.cancelled() => return,
                };
                let Some(Ok(chunk)) = chunk else { return };
                let Ok(messages) = parser.push(&chunk) else { return };
                for message in messages {
                    this.dispatch_message(message);
                }
            }
        });
    }

    /// 세션을 끝낸다(legacy만): 서버에 `DELETE`를 보낸다. 오류는 무시한다.
    async fn terminate_session(&self) {
        if self.is_modern() {
            return;
        }
        let Some(session) = self.take_session() else { return };
        let mut headers: Vec<(String, String)> = self.core_headers();
        headers.push(("Mcp-Session-Id".to_string(), session));
        let _ = tokio::time::timeout(self.timeout_duration(), self.raw_fetch(Method::DELETE, &headers)).await;
    }

    pub async fn close(&self) {
        self.streams_cancel().cancel();
        if !self.mark_closed() && self.session_id().is_none() {
            return;
        }
        self.terminate_session().await;
    }
}
