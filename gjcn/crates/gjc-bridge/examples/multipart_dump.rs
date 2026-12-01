//! 브리지가 파일을 올릴 때 만드는 `multipart/form-data` 본문([`gjc_bridge::multipart::encode`])을 파일로 떨군다.
//! 실제 채팅 서비스가 그 본문을 받아들이는지 `curl --data-binary`로 확인할 때 쓴다(가짜 서버는 같은 모듈로 본문을 풀기 때문에 그것만으로는 확인이 안 된다).
//!
//! `multipart_dump <본문을 쓸 파일> <payload_json 파일> <올릴 파일>...`
//! 올릴 파일은 디스코드와 같은 이름(`files[0]`, `files[1]`, …)으로 넣는다. 표준 출력에는 `Content-Type` 값 한 줄을 찍는다.

use gjc_bridge::multipart::{self, Part};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(out), Some(payload_path)) = (args.first(), args.get(1)) else {
        eprintln!("사용법: multipart_dump <본문을 쓸 파일> <payload_json 파일> <올릴 파일>...");
        return ExitCode::from(2);
    };
    let payload = match std::fs::read(payload_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("{payload_path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut files = Vec::new();
    for (index, path) in args.iter().skip(2).enumerate() {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("{path}: {e}");
                return ExitCode::FAILURE;
            }
        };
        let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_string());
        files.push((format!("files[{index}]"), name, bytes));
    }
    let mut parts = vec![Part { name: "payload_json", filename: None, content_type: Some("application/json"), bytes: &payload }];
    for (field, name, bytes) in &files {
        parts.push(Part { name: field, filename: Some(name), content_type: Some("application/octet-stream"), bytes });
    }
    let (content_type, body) = match multipart::encode(&parts) {
        Ok(encoded) => encoded,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = std::fs::write(out, &body) {
        eprintln!("{out}: {e}");
        return ExitCode::FAILURE;
    }
    println!("{content_type}");
    ExitCode::SUCCESS
}
