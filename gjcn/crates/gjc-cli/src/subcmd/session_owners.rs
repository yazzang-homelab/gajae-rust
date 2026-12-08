//! `gjc session owners [--json]` CLI subcommand wrapper.
//!
//! Delegates all read-only sidecar inspection and formatting to
//! `gjc_session::owners_report`. Wired into `gjc-cli/src/subcmd/mod.rs`
//! and `gjc-cli/src/subcmd/session.rs` in Wave 2.

use gjc_session::owners_report::{
    collect_session_owners_report, render_session_owners_error_json, render_session_owners_json,
    render_session_owners_text,
};
use std::process::ExitCode;

/// Run `gjc session owners [--json]` asynchronously.
///
/// A refused or unreadable owners directory exits with code 1 and emits a
/// fixed machine code (JSON) or fixed operator message (stderr), never a stack or path.
pub async fn run_session_owners_async(json: bool) -> ExitCode {
    match collect_session_owners_report(None).await {
        Ok(report) => {
            if json {
                println!("{}", render_session_owners_json(&report));
            } else {
                for line in render_session_owners_text(&report) {
                    println!("{line}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(failure) => {
            if json {
                println!("{}", render_session_owners_error_json(&failure));
            } else {
                eprintln!("{}", failure.message);
            }
            ExitCode::FAILURE
        }
    }
}

/// Synchronous entry point for CLI callers without an active Tokio runtime.
pub fn run_session_owners(json: bool) -> ExitCode {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(run_session_owners_async(json))),
        Err(_) => match tokio::runtime::Runtime::new() {
            Ok(rt) => rt.block_on(run_session_owners_async(json)),
            Err(e) => {
                eprintln!("gjc could not start async runtime for session owners: {e}");
                ExitCode::FAILURE
            }
        },
    }
}
