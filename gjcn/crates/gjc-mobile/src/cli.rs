//! 명령줄. 원본 `bridge/src/cli.ts`(`gjcm-bridge`).
//!
//! ```text
//! gjc-mobile serve   [--host 0.0.0.0] [--port 7787] [--cwd DIR] [--gjc "gjc --mode=acp"] [--tmux-session gjcm]
//!                    [--demo-endpoint wss://…/ws] [--demo-privacy FILE]
//! gjc-mobile pair    [--port 7787] [--endpoint ws://host:port/ws ...] [--ttl-min 10] [--png FILE] [--reusable]
//! gjc-mobile devices
//! gjc-mobile revoke  <deviceKeyPrefix|name>
//! ```
//!
//! 상태 디렉터리는 원본과 같은 것(`GJCM_HOME` 또는 `~/.gjc-mobile`)을 같은 형식으로 쓴다. 원본 브리지를 멈추고 이 바이너리를
//! 띄우면 페어링된 폰이 그대로 붙는다.
//!
//! 원본과 다른 점:
//! - `--demo-privacy FILE`: 데모 호스트의 `GET /privacy`가 줄 HTML. 원본은 소스 옆의 `demo/privacy.html`을 준다.
//! - 숨은 명령 `fixture`: 원본의 시험용 `test/serve-fixture.ts`와 같은 환경 변수로 도는 브리지(원본 시험을 이 바이너리에 돌릴 때 쓴다).
//! - `help`와 모르는 명령은 상태 디렉터리를 만들지 않는다(원본은 어느 명령이든 먼저 만든다).
//! - 포트나 `--ttl-min`이 수가 아니면 그렇게 알리고 2로 끝난다(원본은 `NaN`으로 더 가다가 예외로 죽는다).
//! - `host.info`의 `bridgeVersion`은 [`BRIDGE_VERSION`]이다.

use std::io::Write;
use std::rc::Rc;

use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::spawn_local;

use crate::acp::{AcpSpawnOptions, first_utf16_units};
use crate::hub::{Hub, HubOptions, Log};
use crate::offer::{build_offer, discover_endpoints, host_name, offer_url};
use crate::qr::Matrix;
use crate::server::{DemoOptions, ServerOptions, bind, serve};
use crate::state::{Home, HostIdentity, iso_from_ms};
use crate::tmux::TmuxOptions;
use crate::uploads::UploadStore;
use crate::util::now_ms;

/// 폰에 알리는 브리지 버전. 옮긴 원본(`gjcm-bridge` 0.1.3)의 규약을 따른다는 뜻으로 그 번호에 `-rs`를 붙인다.
pub const BRIDGE_VERSION: &str = "0.1.3-rs";

const USAGE: &str = "usage: gjc-mobile <serve|pair|devices|revoke> [options]";

/// 읽은 인자. 원본 `parseArgs`의 옵션표(`cli.ts:21-39`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub positionals: Vec<String>,
    pub host: String,
    pub port: String,
    pub cwd: Option<String>,
    pub gjc: String,
    /// 켜면 폰의 새 세션을 이 tmux 세션의 창으로 연다(tmux 서버가 도는 동안만).
    pub tmux_session: Option<String>,
    pub endpoints: Vec<String>,
    pub ttl_min: String,
    pub png: Option<String>,
    /// 심사용 데모 호스트 전용: 여러 기기가 쓸 수 있는 코드.
    pub reusable: bool,
    /// 심사용 데모 호스트: 이 공개 엔드포인트의 다시 쓸 수 있는 페어링을 `GET /offer`로 내준다.
    pub demo_endpoint: Option<String>,
    pub demo_privacy: Option<String>,
}

impl Default for Args {
    fn default() -> Args {
        Args {
            positionals: Vec::new(),
            host: "0.0.0.0".to_string(),
            port: "7787".to_string(),
            cwd: None,
            gjc: "gjc --mode=acp".to_string(),
            tmux_session: None,
            endpoints: Vec::new(),
            ttl_min: "10".to_string(),
            png: None,
            reusable: false,
            demo_endpoint: None,
            demo_privacy: None,
        }
    }
}

/// 인자를 읽는다. Node `parseArgs`의 엄격 모드처럼 모르는 옵션, 값 없는 옵션, 값이 붙은 불 옵션은 오류다.
pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            parsed.positionals.extend(rest.cloned());
            break;
        }
        let Some(option) = arg.strip_prefix("--") else {
            if arg.len() > 1 && arg.starts_with('-') {
                return Err(format!("Unknown option '{arg}'"));
            }
            parsed.positionals.push(arg.clone());
            continue;
        };
        let (name, inline) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (option, None),
        };
        if name == "reusable" {
            if inline.is_some() {
                return Err("Option '--reusable' does not take an argument".to_string());
            }
            parsed.reusable = true;
            continue;
        }
        if !["host", "port", "cwd", "gjc", "tmux-session", "endpoint", "ttl-min", "png", "demo-endpoint", "demo-privacy"].contains(&name) {
            return Err(format!("Unknown option '--{name}'"));
        }
        let value = match inline {
            Some(value) => value,
            None => match rest.next() {
                Some(value) if !value.starts_with('-') => value.clone(),
                Some(_) => return Err(format!("Option '--{name}' argument is ambiguous. Use '--{name}=<value>' for a value that starts with a dash.")),
                None => return Err(format!("Option '--{name} <value>' argument missing")),
            },
        };
        match name {
            "host" => parsed.host = value,
            "port" => parsed.port = value,
            "cwd" => parsed.cwd = Some(value),
            "gjc" => parsed.gjc = value,
            "tmux-session" => parsed.tmux_session = Some(value),
            "endpoint" => parsed.endpoints.push(value),
            "ttl-min" => parsed.ttl_min = value,
            "png" => parsed.png = Some(value),
            "demo-endpoint" => parsed.demo_endpoint = Some(value),
            _ => parsed.demo_privacy = Some(value),
        }
    }
    Ok(parsed)
}

fn out(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn err(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// gjc 에이전트 디렉터리: `GJC_CODING_AGENT_DIR` 또는 `~/.gjc/agent`. `cli.ts:51`.
fn agent_dir() -> String {
    env_text("GJC_CODING_AGENT_DIR").unwrap_or_else(|| format!("{}/.gjc/agent", std::env::var("HOME").unwrap_or_default()))
}

fn port_of(args: &Args) -> Result<u16, String> {
    args.port.trim().parse::<u16>().map_err(|_| format!("포트가 0~65535의 수가 아닙니다: {}", args.port))
}

/// 명령을 돌리고 종료 코드를 준다. `LocalSet` 안에서 불러야 한다.
pub async fn run(args: Args) -> u8 {
    let command = args.positionals.first().map_or("help", String::as_str).to_string();
    let outcome = match command.as_str() {
        "serve" => run_serve(&args).await,
        "fixture" => run_fixture().await,
        "pair" => run_pair(&args).await,
        "devices" => run_devices(),
        "revoke" => run_revoke(&args),
        _ => {
            out(USAGE);
            Ok(if command == "help" { 0 } else { 2 })
        }
    };
    outcome.unwrap_or_else(|(code, message)| {
        err(&message);
        code
    })
}

type Outcome = Result<u8, (u8, String)>;

fn failed(error: impl std::fmt::Display) -> (u8, String) {
    (1, error.to_string())
}

/// 서버와 허브를 띄우고 신호를 기다린다. SIGINT·SIGTERM이면 gjc ACP를 끝내고 0으로 끝난다. SIGHUP은 gjc 빌드를 바꾼
/// 쪽(배포 스크립트 등)이 보내는 것으로, 쉬게 되면 gjc ACP를 다시 띄운다. `cli.ts:46-80`.
async fn serve_until_signal(listener: tokio::net::TcpListener, home: Home, host: HostIdentity, hub: Hub, log: Log, demo: Option<DemoOptions>, daemon: bool) -> Outcome {
    let uploads = UploadStore::new(home.uploads_dir());
    let mut server = spawn_local(serve(listener, ServerOptions { home, host, hub: hub.clone(), uploads, log, demo }));
    let (mut interrupt, mut terminate, mut hangup) = match (signal(SignalKind::interrupt()), signal(SignalKind::terminate()), signal(SignalKind::hangup())) {
        (Ok(interrupt), Ok(terminate), Ok(hangup)) => (interrupt, terminate, hangup),
        _ => return Err((1, "신호 처리기를 걸지 못했습니다".to_string())),
    };
    if daemon
        && let Err(error) = hub.agent().await {
            err(&format!("gjc ACP start failed: {}", error.message));
        }
    loop {
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = terminate.recv() => break,
            _ = hangup.recv() => {
                if daemon {
                    out(&format!("{} SIGHUP: restarting gjc ACP once idle", iso_from_ms(now_ms())));
                }
                hub.recycle_when_idle();
            }
            ended = &mut server => {
                hub.stop();
                return Err(match ended {
                    Ok(()) => (1, "서버가 멈췄습니다".to_string()),
                    Err(error) => failed(error),
                });
            }
        }
    }
    hub.stop();
    Ok(0)
}

async fn run_serve(args: &Args) -> Outcome {
    let port = port_of(args).map_err(|message| (2, message))?;
    let home = Home::from_env().map_err(failed)?;
    let log: Log = Rc::new(|line: &str| out(&format!("{} {line}", iso_from_ms(now_ms()))));
    let default_cwd = args.cwd.clone().unwrap_or_else(|| std::env::var("HOME").unwrap_or_default());
    let acp = AcpSpawnOptions { command: args.gjc.split_whitespace().map(str::to_string).collect(), cwd: None, env: Vec::new() };
    let name = host_name(env_text("GJCM_HOST_NAME").as_deref());
    let mut options = HubOptions::new(acp, default_cwd, agent_dir(), BRIDGE_VERSION, name.clone());
    options.tmux = args.tmux_session.as_ref().filter(|session| !session.is_empty()).map(|session| TmuxOptions { session: session.clone(), socket: None, ready_timeout_ms: None });
    options.log = Some(log.clone());
    let hub = Hub::new(options).map_err(failed)?;
    let demo = args.demo_endpoint.as_ref().filter(|endpoint| !endpoint.is_empty()).map(|endpoint| DemoOptions { endpoint: endpoint.clone(), host_name: name, privacy_file: args.demo_privacy.as_ref().map(Into::into) });
    let host = home.host().map_err(failed)?;
    let listener = bind(&args.host, port).await.map_err(|error| (1, format!("{}:{port}에 묶지 못했습니다: {error}", args.host)))?;
    let port = listener.local_addr().map_or(port, |address| address.port());
    out(&format!("gjcm-bridge {BRIDGE_VERSION} listening on {}:{port} (state {})", args.host, home.dir().display()));
    serve_until_signal(listener, home, host, hub, log, demo, true).await
}

/// 원본 시험용 `test/serve-fixture.ts`와 같은 브리지: 설정은 환경 변수로 받고, 127.0.0.1의 빈 포트에 묶고, 표준 출력에는
/// `{"port":N}` 한 줄만 쓰고, 로그는 표준 오류로 보낸다.
///
/// `GJCM_TEST_AGENT`(명령의 JSON 배열), `GJCM_TEST_CWD`, `GJCM_TEST_TMUX`(`{session, socket?, readyTimeoutMs?}`),
/// `GJCM_TEST_STUCK_TURN_MS`, `GJCM_TEST_MAX_BUFFERED_BYTES`, `GJCM_TEST_DEMO_ENDPOINT`, 그리고 이 구현만의
/// `GJCM_TEST_DEMO_PRIVACY`(`GET /privacy`로 줄 파일).
async fn run_fixture() -> Outcome {
    let missing = |name: &str| (2, format!("fixture: 환경 변수 {name}이(가) 없거나 잘못됐습니다"));
    let command: Vec<String> = env_text("GJCM_TEST_AGENT").and_then(|text| serde_json::from_str(&text).ok()).ok_or_else(|| missing("GJCM_TEST_AGENT"))?;
    let cwd = env_text("GJCM_TEST_CWD").ok_or_else(|| missing("GJCM_TEST_CWD"))?;
    let home = Home::from_env().map_err(failed)?;
    let log: Log = Rc::new(|line: &str| err(&format!("[bridge] {line}")));
    let name = host_name(env_text("GJCM_HOST_NAME").as_deref());
    let mut options = HubOptions::new(AcpSpawnOptions { command, cwd: Some(cwd.clone()), env: Vec::new() }, cwd, agent_dir(), "test", name.clone());
    if let Some(text) = env_text("GJCM_TEST_TMUX") {
        let tmux: Value = serde_json::from_str(&text).map_err(|_| missing("GJCM_TEST_TMUX"))?;
        options.tmux = Some(TmuxOptions {
            session: tmux.get("session").and_then(Value::as_str).ok_or_else(|| missing("GJCM_TEST_TMUX"))?.to_string(),
            socket: tmux.get("socket").and_then(Value::as_str).map(str::to_string),
            ready_timeout_ms: tmux.get("readyTimeoutMs").and_then(Value::as_u64),
        });
    }
    if let Some(text) = env_text("GJCM_TEST_STUCK_TURN_MS") {
        options.stuck_turn_check_ms = text.parse().map_err(|_| missing("GJCM_TEST_STUCK_TURN_MS"))?;
    }
    if let Some(text) = env_text("GJCM_TEST_MAX_BUFFERED_BYTES") {
        options.max_buffered_bytes = text.parse().map_err(|_| missing("GJCM_TEST_MAX_BUFFERED_BYTES"))?;
    }
    options.log = Some(log.clone());
    let hub = Hub::new(options).map_err(failed)?;
    let demo = env_text("GJCM_TEST_DEMO_ENDPOINT").map(|endpoint| DemoOptions { endpoint, host_name: name, privacy_file: env_text("GJCM_TEST_DEMO_PRIVACY").map(Into::into) });
    let host = home.host().map_err(failed)?;
    let listener = bind("127.0.0.1", 0).await.map_err(failed)?;
    let port = listener.local_addr().map_err(failed)?.port();
    out(&format!("{{\"port\":{port}}}"));
    serve_until_signal(listener, home, host, hub, log, demo, false).await
}

/// 페어링 코드를 만들고 링크와 QR을 보인다. `cli.ts:82-103`.
async fn run_pair(args: &Args) -> Outcome {
    let port = port_of(args).map_err(|message| (2, message))?;
    let minutes: f64 = args.ttl_min.trim().parse().ok().filter(|minutes: &f64| minutes.is_finite() && *minutes >= 0.0).ok_or_else(|| (2, format!("--ttl-min이 0 이상의 수가 아닙니다: {}", args.ttl_min)))?;
    // 0 이상의 유한한 수임을 위에서 확인했다. 너무 큰 값은 u64 최댓값에 머문다.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ttl_ms = (minutes * 60_000.0) as u64;
    let home = Home::from_env().map_err(failed)?;
    let pairing = home.create_pairing(ttl_ms, args.reusable, now_ms()).map_err(failed)?;
    let endpoints = if args.endpoints.is_empty() { discover_endpoints(port).await } else { args.endpoints.clone() };
    if endpoints.is_empty() {
        return Err((1, "no reachable endpoint found; pass --endpoint ws://<host>:<port>/ws".to_string()));
    }
    let host = home.host().map_err(failed)?;
    let url = offer_url(&build_offer(&host, &pairing, &endpoints, &host_name(env_text("GJCM_HOST_NAME").as_deref())));
    let matrix = Matrix::new(&url).map_err(failed)?;
    out(&matrix.terminal());
    out(&url);
    out(&format!("\n엔드포인트: {}", endpoints.join(", ")));
    out(&if args.reusable {
        format!("이 코드는 {}분 뒤 만료되며 그때까지 여러 기기가 쓸 수 있습니다(데모 호스트 전용).", args.ttl_min)
    } else {
        format!("이 코드는 {}분 뒤 만료되며 한 번만 쓸 수 있습니다.", args.ttl_min)
    });
    if let Some(file) = &args.png {
        std::fs::write(file, matrix.png(512)).map_err(|error| (1, format!("{file}에 QR 그림을 쓰지 못했습니다: {error}")))?;
    }
    Ok(0)
}

/// 페어링된 기기 목록. `cli.ts:104-109`.
fn run_devices() -> Outcome {
    let home = Home::from_env().map_err(failed)?;
    for device in home.devices().map_err(failed)? {
        out(&format!("{}  {}  paired={}  lastSeen={}", first_utf16_units(&device.device_key, 12), device.name, device.paired_at, device.last_seen_at.as_deref().unwrap_or("-")));
    }
    Ok(0)
}

/// 기기 해제. `cli.ts:110-119`.
fn run_revoke(args: &Args) -> Outcome {
    let Some(target) = args.positionals.get(1).filter(|target| !target.is_empty()) else {
        return Err((2, "usage: gjc-mobile revoke <deviceKeyPrefix|name>".to_string()));
    };
    let home = Home::from_env().map_err(failed)?;
    let removed = home.revoke_device(target).map_err(failed)?;
    if removed.is_empty() {
        out("no matching device");
    } else {
        out(&format!("revoked {}", removed.iter().map(|device| device.name.as_str()).collect::<Vec<_>>().join(", ")));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_string()).collect()
    }

    #[test]
    fn 옵션은_띄어_쓰거나_등호로_주고_엔드포인트는_여러_번_준다() {
        let parsed = parse_args(&args(&["pair", "--port=9000", "--endpoint", "ws://a/ws", "--endpoint=ws://b/ws", "--reusable", "--ttl-min", "30", "--", "--png"])).unwrap();
        assert_eq!(parsed.positionals, ["pair", "--png"]);
        assert_eq!((parsed.port.as_str(), parsed.ttl_min.as_str(), parsed.reusable), ("9000", "30", true));
        assert_eq!(parsed.endpoints, ["ws://a/ws", "ws://b/ws"]);
        let defaults = parse_args(&args(&["serve"])).unwrap();
        assert_eq!((defaults.host.as_str(), defaults.port.as_str(), defaults.gjc.as_str(), defaults.ttl_min.as_str()), ("0.0.0.0", "7787", "gjc --mode=acp", "10"));
        assert_eq!(parse_args(&[]).unwrap().positionals.len(), 0);
    }

    #[test]
    fn 모르는_옵션과_값_없는_옵션과_값_붙은_불_옵션은_오류다() {
        assert_eq!(parse_args(&args(&["serve", "--nope"])).unwrap_err(), "Unknown option '--nope'");
        assert_eq!(parse_args(&args(&["serve", "-p"])).unwrap_err(), "Unknown option '-p'");
        assert_eq!(parse_args(&args(&["serve", "--port"])).unwrap_err(), "Option '--port <value>' argument missing");
        assert!(parse_args(&args(&["serve", "--port", "--host"])).unwrap_err().contains("ambiguous"));
        assert_eq!(parse_args(&args(&["pair", "--reusable=1"])).unwrap_err(), "Option '--reusable' does not take an argument");
        assert_eq!(parse_args(&args(&["serve", "--gjc=-x --mode=acp"])).unwrap().gjc, "-x --mode=acp");
    }
}
