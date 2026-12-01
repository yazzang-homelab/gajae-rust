//! 시험용 브로커 프로세스: `broker_proc <agent-dir> [run]`. `gjcn sdk broker-internal`(기본)과 `gjcn sdk broker run`(`run`)의 진입부를 그대로 부른다.
//! 프로세스 단위 시험(동시 기동 경합, kill -9 뒤 회수)이 쓴다.

use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let agent_dir = PathBuf::from(args.next().expect("agent dir"));
    let public_run = args.next().as_deref() == Some("run");
    let code = gjc_broker::run::run_broker(agent_dir, public_run).await;
    std::process::exit(code);
}
