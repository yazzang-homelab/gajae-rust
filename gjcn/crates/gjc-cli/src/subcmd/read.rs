//! `gjc read <경로|URL> [--truncation head|last|both]`. 원본 `commands/read.ts`·`cli/read-cli.ts`.
//!
//! 재구현 `read` 도구(`gjc-tools::ReadTool`)를 결과 마무리(`WithMetaNotice`)로 감싸 한 번 실행하고, 모델이 받을 내용 블록을 그대로 쓴다.
//! 원본과 다른 점: 도구 자체가 아직 옮기지 못한 경로(아카이브·SQLite·URL·문서 변환·코드 요약·`read.*` 설정 반영)는 도구가 돌려주는 대로 나온다
//! (`crates/gjc-tools/src/read.rs` 머리말의 "미구현" 목록). 이 명령 자신의 입출력 규칙은 원본과 같다.

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, chalk, parse};
use base64::Engine as _;
use gjc_core::{ToolContext, UserContentBlock};
use serde_json::json;

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("read", "Show what the read tool will return for a path or URL");
    d.args = vec![ArgDef::new("path", "Path or URL to read (append :sel for line ranges or raw mode, e.g. src/foo.ts:50-100)").required()];
    d.flags = vec![FlagDef::string("truncation", "Which end of an over-budget result to keep").options(&["head", "last", "both"])];
    d.examples = vec![
        "gjc read src/foo.ts",
        "gjc read src/foo.ts --truncation head",
        "gjc read src/foo.ts:50-100",
        "gjc read src/foo.ts:raw",
        "gjc read https://example.com",
        "gjc read path/to/archive.zip:dir/file.ts",
        "gjc read path/to/db.sqlite:users:42",
    ];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let path = parsed.arg("path").unwrap_or("").to_string();
    if path.is_empty() {
        io.eprint(&chalk::red("error: path is required\n"));
        io.code = 1;
        return Ok(());
    }
    let mut args = json!({"path": path});
    if let Some(truncation) = parsed.flag_str("truncation") {
        args["truncation"] = json!(truncation);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let tool = gjc_tools::tool_by_name("read").expect("read 도구는 항상 있다");
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            io.eprintln(&chalk::red(&e.to_string()));
            io.code = 1;
            return Ok(());
        }
    };
    let outcome = runtime.block_on(tool.execute("gjc-read", args, ToolContext::new(cwd)));
    let result = match outcome {
        Ok(result) if !result.is_error => result,
        Ok(result) => {
            let text: Vec<String> = result.content.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.clone()) } else { None }).collect();
            io.eprintln(&chalk::red(&text.join("\n")));
            io.code = 1;
            return Ok(());
        }
        Err(e) => {
            io.eprintln(&chalk::red(&e.0));
            io.code = 1;
            return Ok(());
        }
    };
    for block in &result.content {
        match block {
            UserContentBlock::Text(t) => {
                io.print(&t.text);
                if !t.text.ends_with('\n') {
                    io.print("\n");
                }
            }
            UserContentBlock::Image(image) => {
                let bytes = base64::engine::general_purpose::STANDARD.decode(image.data.as_bytes()).map(|b| b.len()).unwrap_or(0);
                io.print(&chalk::dim(&format!("[image content: {}, {bytes} bytes base64-decoded]\n", image.mime_type)));
            }
        }
    }
    Ok(())
}
