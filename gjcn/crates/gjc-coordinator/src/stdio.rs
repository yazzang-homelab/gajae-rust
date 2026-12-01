//! stdio 서버 진입. 원본 `runCoordinatorMcpStdio`(server.ts 12109-12125).
//!
//! 원본은 서버를 띄우면 저널을 재생해 webhook·Codex로 다시 보낸다(계획 R3·R4). 그 길은 아직 없으므로 webhook 설정이 잡히면 기동을 거절한다.
//! 세션 reaper는 점검 주기마다 도는 분리 스레드로 켠다(원본 `sessionReaper.start()`, unref된 타이머).

use std::io::{BufReader, Write};
use std::sync::Arc;

use gjc_session::{CredentialEnv, Paths};

use crate::broker_read::BrokerAccess;
use crate::env::Env;
use crate::policy::build_config;
use crate::pump::{Handler, PumpOptions, pump};
use crate::server::Server;
use crate::webhook_config::parse_event_webhook_config;

/// 신뢰 출처에서 webhook 변수를 찾는 조회기(원본 `$credentialEnv`: 프로세스 환경, 에이전트·설정 루트·홈 `.env`. cwd `.env`는 보지 않는다).
pub fn trusted_env() -> CredentialEnv {
    match Paths::from_env() {
        Ok(paths) => CredentialEnv::from_paths(&paths),
        Err(_) => CredentialEnv::from_map(std::env::vars().collect()),
    }
}

/// 서버를 돌리고 종료 코드를 돌려준다(EOF·`EPIPE`는 0, 시작 거절·쓰기 오류는 1).
pub fn run_stdio(access: Arc<dyn BrokerAccess>) -> u8 {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            eprintln!("gjcn: coordinator: cannot resolve the working directory: {error}");
            return 1;
        }
    };
    let credentials = trusted_env();
    // 설정이 잘못되면 원본은 전달만 끄고 계속한다. 정상 설정이면 S4 전까지 기동을 거절한다.
    if let Ok(Some(_)) = parse_event_webhook_config(&|name| credentials.get(name)) {
        eprintln!("gjcn: coordinator: event webhook delivery is not ported yet (S4); unset GJC_COORDINATOR_MCP_EVENT_WEBHOOK_URL to start the server");
        return 1;
    }
    let config = build_config(&Env::load(&cwd), &cwd);
    let config_root = match Paths::from_env() {
        Ok(paths) => paths.config_root().to_path_buf(),
        Err(error) => {
            eprintln!("gjcn: coordinator: cannot resolve the configuration root: {error}");
            return 1;
        }
    };
    let server = Arc::new(Server::new(config, access, cwd, config_root, Arc::new(|line| eprintln!("{line}"))));
    crate::server::start_reaper(server.clone());
    let handler: Handler = Arc::new(move |request| server.handle_json_rpc(request));
    let output: Box<dyn Write + Send> = Box::new(std::io::stdout());
    match pump(handler, BufReader::new(std::io::stdin()), output, PumpOptions::default()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("gjcn: coordinator: {error}");
            1
        }
    }
}
