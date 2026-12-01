//! `gjc-mobile`: gajae-mobile 앱과 gjc 세션을 잇는 브리지. 명령은 [`gjc_mobile::cli`] 참고.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match gjc_mobile::cli::parse_args(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    // 브리지는 한 스레드에서 돈다(허브의 상태가 `Rc`·`RefCell`이다).
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tokio 런타임을 만들지 못했습니다: {error}");
            return ExitCode::from(1);
        }
    };
    let local = tokio::task::LocalSet::new();
    ExitCode::from(local.block_on(&runtime, gjc_mobile::cli::run(parsed)))
}
