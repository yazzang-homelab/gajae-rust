// 출처: gjc b412788 crates/pi-shell (oh-my-pi a85bd522 계보, MIT). 소스는 원본 그대로이고 Cargo.toml만 gjcn 워크스페이스에 맞게 풀었다.
pub mod cancel;
pub mod fixup;
pub mod minimizer;
mod output_decode;
pub mod process;
pub mod shell;
#[cfg(windows)]
pub mod windows;

pub use brush_core::commands::{ChildSessionAction, CommandWindowControlExt, child_session_action};
pub use shell::{
	MinimizerResult, Shell, ShellExecuteOptions, ShellExecuteResult, ShellOptions, ShellRunOptions,
	ShellRunResult, StreamSinks, execute_shell, execute_shell_streams,
};
