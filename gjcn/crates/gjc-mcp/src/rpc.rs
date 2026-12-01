//! JSON-RPC 공용 조각: 서버가 보낸 요청에 답하기(`ping`·`roots/list`)와 `file://` 주소 만들기.
//! 원본 `runtime-mcp/client.ts` `defaultRequestHandler`, `manager.ts` `#handleServerRequest`·`#getRoots`.

use serde_json::{Value, json};
use std::path::Path;

/// 원본 `url.pathToFileURL(path).href`: 경로를 퍼센트 부호화한다.
pub fn path_to_file_url(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::from("file://");
    for b in text.bytes() {
        let keep = b.is_ascii_alphanumeric() || b"-._~/!$&'()*+,;=:@".contains(&b);
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 서버→클라이언트 요청에 답한다. 모르는 메소드는 `-32601`. `roots`가 거짓이면(`--mcp-config`의 tools-only 관리자,
/// 원본 `manager.ts` `#handleServerRequest` 1998) `ping`만 받는다.
pub fn handle_server_request(method: &str, cwd: &Path, roots: bool) -> Result<Value, (i64, String)> {
    match method {
        "ping" => Ok(json!({})),
        "roots/list" if roots => {
            let name = cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Ok(json!({"roots": [{"uri": path_to_file_url(cwd), "name": name}]}))
        }
        other => Err((-32601, format!("Unsupported server request: {other}"))),
    }
}

/// 응답 줄: 결과 또는 오류.
pub fn response_line(id: &Value, outcome: Result<Value, (i64, String)>) -> String {
    let body = match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    };
    format!("{body}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 경로는_퍼센트_부호화한다() {
        assert_eq!(path_to_file_url(Path::new("/a b/한")), "file:///a%20b/%ED%95%9C");
    }

    #[test]
    fn roots는_작업_폴더를_알린다() {
        let r = handle_server_request("roots/list", Path::new("/tmp/work"), true).unwrap();
        assert_eq!(r, json!({"roots": [{"uri": "file:///tmp/work", "name": "work"}]}));
        assert_eq!(handle_server_request("x", Path::new("/"), true).unwrap_err().0, -32601);
        assert_eq!(handle_server_request("roots/list", Path::new("/"), false).unwrap_err().0, -32601, "tools-only는 roots를 받지 않는다");
    }
}
