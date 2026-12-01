//! TUI 구간 측정기. 대상 바이너리를 PTY에서 띄우고, 출력을 VT 에뮬레이터(`vt100`)로 해석해
//! "화면에 실제로 보인 시각"을 기준으로 잰다. 프로바이더는 내장 모의 서버(OpenAI Chat Completions SSE)다.
//!
//! 재는 구간:
//! - 시작: 실행 → 첫 바이트 / 첫 프레임 / 화면 안정
//! - 입력→표시: 글자를 보낸 시각 → 그 글자가 화면 격자에 나타난 시각 (대기 중, 턴 뒤, 스트리밍 중)
//! - 전송: Enter → 모의 서버에 요청 도착
//! - 델타→표시: 모의 서버가 델타를 쓴 시각 → 그 토큰이 화면에 나타난 시각
//! - 스트리밍 중 프레임 수·바이트·CPU, 최대 RSS, 종료 시간
//!
//! 프레임은 동기화 출력 구간의 끝(`ESC[?2026l`)으로 센다. 대상이 이 모드를 쓰지 않으면 프레임 수는 0이다.
//!
//! 한계: 측정기와 대상이 같은 호스트에서 돈다. 화면 판정은 PTY 읽기 단위(읽기 스레드가 시각을 찍는다)라
//! 실제 터미널의 그리기 시간은 포함하지 않는다. kitty 키보드 질의에는 답하지 않는다(xterm처럼 동작).

mod mock;
mod sdk;
mod term;

use mock::Mock;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use term::Term;

struct Opts {
    binary: String,
    out: PathBuf,
    runs: usize,
    deltas: usize,
    gap_ms: u64,
    rows: u16,
    cols: u16,
    extra: Vec<String>,
    keep_home: Option<PathBuf>,
    /// 모의 프로바이더에 더 넣을 모델 수(모델이 많은 설정에서의 시작·멈춤을 잴 때).
    extra_models: usize,
    /// 턴마다 글 조각에 앞서 bash 도구로 돌릴 명령(도구 출력이 쏟아질 때의 멈춤·입력 지연을 잴 때).
    tool_cmd: Option<String>,
    /// 턴이 끝난 뒤(긴 대화가 화면에 있는 상태) 창 크기를 이 횟수만큼 번갈아 바꾼다. 0이면 하지 않는다.
    resize_burst: usize,
    /// 크기 변경 사이의 간격.
    resize_gap_ms: u64,
    /// 크기 변경 연타를 두 번째 턴이 스트리밍되는 동안 한다(기본은 턴이 끝난 뒤 한가할 때).
    resize_while_streaming: bool,
    /// 첫 턴이 끝난 뒤(긴 대화가 화면에 있는 상태) 화면을 이 횟수만큼 위로, 다시 그만큼 아래로 넘긴다. 0이면 하지 않는다.
    scroll: usize,
    /// 넘기는 키 사이의 간격.
    scroll_gap_ms: u64,
    /// 화면 넘기기 연타를 두 번째 턴이 스트리밍되는 동안 한다(기본은 첫 턴이 끝난 뒤 한가할 때).
    scroll_while_streaming: bool,
    /// 첫 턴에 `task` 도구로 띄울 서브에이전트 수. 0이면 띄우지 않는다.
    subagents: usize,
    /// 서브에이전트 하나가 받는 글 조각 수. 0이면 두 턴의 스트림에 45초를 더한 만큼(측정 구간 내내 돌게).
    sub_deltas: usize,
    sdk_clients: usize,
    /// SDK 클라이언트가 `turn_stream` 능력 없이 붙는다(링 이벤트만 받는다).
    sdk_lean: bool,
    shape: mock::Shape,
}

fn parse_opts() -> Result<Opts, String> {
    let mut o = Opts { scroll: 0, scroll_gap_ms: 30, scroll_while_streaming: false, subagents: 0, sub_deltas: 0, extra_models: 0, tool_cmd: None, resize_burst: 0, resize_gap_ms: 50, resize_while_streaming: false, binary: String::new(), out: PathBuf::from("tuibench.json"), runs: 3, deltas: 400, gap_ms: 20, rows: 50, cols: 160, extra: Vec::new(), keep_home: None, sdk_clients: 0, sdk_lean: false, shape: mock::Shape::Mixed };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().ok_or(format!("{name} 뒤에 값이 필요합니다"));
        match a.as_str() {
            "--binary" => o.binary = val("--binary")?,
            "--out" => o.out = PathBuf::from(val("--out")?),
            "--runs" => o.runs = val("--runs")?.parse().map_err(|e| format!("--runs: {e}"))?,
            "--deltas" => o.deltas = val("--deltas")?.parse().map_err(|e| format!("--deltas: {e}"))?,
            "--gap-ms" => o.gap_ms = val("--gap-ms")?.parse().map_err(|e| format!("--gap-ms: {e}"))?,
            "--rows" => o.rows = val("--rows")?.parse().map_err(|e| format!("--rows: {e}"))?,
            "--cols" => o.cols = val("--cols")?.parse().map_err(|e| format!("--cols: {e}"))?,
            "--sdk-lean" => o.sdk_lean = true,
            "--sdk-clients" => o.sdk_clients = val("--sdk-clients")?.parse().map_err(|e| format!("--sdk-clients: {e}"))?,
            "--shape" => {
                o.shape = match val("--shape")?.as_str() {
                    "mixed" => mock::Shape::Mixed,
                    "single-paragraph" => mock::Shape::SingleParagraph,
                    "korean" => mock::Shape::Korean,
                    other => return Err(format!("--shape: mixed, single-paragraph, korean 중 하나 (받은 값 {other})")),
                }
            }
            "--home" => o.keep_home = Some(PathBuf::from(val("--home")?)),
            "--tool-cmd" => o.tool_cmd = Some(val("--tool-cmd")?),
            "--resize-burst" => o.resize_burst = val("--resize-burst")?.parse().map_err(|_| "--resize-burst에는 횟수를 줍니다".to_string())?,
            "--resize-gap-ms" => o.resize_gap_ms = val("--resize-gap-ms")?.parse().map_err(|_| "--resize-gap-ms에는 밀리초를 줍니다".to_string())?,
            "--resize-while-streaming" => o.resize_while_streaming = true,
            "--scroll" => o.scroll = val("--scroll")?.parse().map_err(|_| "--scroll에는 횟수를 줍니다".to_string())?,
            "--scroll-while-streaming" => o.scroll_while_streaming = true,
            "--scroll-gap-ms" => o.scroll_gap_ms = val("--scroll-gap-ms")?.parse().map_err(|_| "--scroll-gap-ms에는 밀리초를 줍니다".to_string())?,
            "--subagents" => o.subagents = val("--subagents")?.parse().map_err(|_| "--subagents에는 수를 줍니다".to_string())?,
            "--sub-deltas" => o.sub_deltas = val("--sub-deltas")?.parse().map_err(|_| "--sub-deltas에는 수를 줍니다".to_string())?,
            "--extra-models" => o.extra_models = val("--extra-models")?.parse().map_err(|_| "--extra-models: 수가 아닙니다".to_string())?,
            "--" => o.extra = it.by_ref().collect(),
            other => return Err(format!("모르는 옵션: {other}")),
        }
    }
    if o.subagents > 0 && o.tool_cmd.is_some() {
        return Err("--subagents와 --tool-cmd는 함께 쓸 수 없습니다".into());
    }
    if o.binary.is_empty() {
        return Err("사용법: tuibench --binary <경로> [--out f.json] [--runs N] [--deltas N] [--gap-ms M] [--rows R --cols C] [--home DIR] [--extra-models N] [--tool-cmd CMD] [--resize-burst N] [--resize-gap-ms MS] [--resize-while-streaming] [--subagents N] [--sub-deltas N] [--sdk-clients N] [--sdk-lean] [--shape mixed|single-paragraph|korean] [-- 대상 인자...]".into());
    }
    Ok(o)
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 10_000.0).round() / 10.0
}

fn since(a: Instant, b: Option<Instant>) -> Value {
    b.map_or(Value::Null, |b| json!(ms(b.saturating_duration_since(a))))
}

/// 표본의 중앙값·p95·최댓값.
fn stats(mut v: Vec<f64>, misses: usize) -> Value {
    v.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f64| v.get(((v.len() as f64 * q).ceil() as usize).saturating_sub(1)).copied();
    json!({"samples": v.len(), "misses": misses, "median_ms": at(0.5), "p95_ms": at(0.95), "max_ms": v.last().copied()})
}

/// 글자를 하나씩 보내고, 누적 토큰이 화면에 나타날 때까지의 시간을 잰다.
/// 먼저 측정하지 않는 머리말 `lead`를 넣는다. 한 글자짜리 접두는 화면의 다른 글자와 구별되지 않기 때문이다.
/// 머리말이 화면에 나타나지 않으면(입력창이 없음) 전부 놓친 것으로 보고한다.
fn type_token(term: &mut Term, lead: &str, token: &str, per_key_timeout: Duration, pace: Option<Duration>) -> Value {
    term.send(lead.as_bytes());
    if term.wait_for(per_key_timeout, |t| t.screen_contains(lead)).is_none() {
        let mut v = stats(Vec::new(), token.len());
        if let Some(o) = v.as_object_mut() {
            o.insert("error".into(), json!("머리말이 화면에 나타나지 않았다(입력창이 입력을 받지 않음)"));
        }
        return v;
    }
    term.pump_for(Duration::from_millis(150));
    let mut lat = Vec::new();
    let mut misses = 0;
    for i in 1..=token.len() {
        let (Some(prefix), Some(ch)) = (token.get(..i), token.get(i - 1..i)) else { break };
        let want = format!("{lead}{prefix}");
        let sent = Instant::now();
        term.send(ch.as_bytes());
        match term.wait_for(per_key_timeout, |t| t.screen_contains(&want)) {
            Some(seen) => lat.push(ms(seen.saturating_duration_since(sent))),
            None => misses += 1,
        }
        // 다음 글자 전에 화면이 가라앉게 둔다(연속 입력의 묶음 처리와 섞이지 않게).
        term.pump_for(pace.map_or(Duration::from_millis(60), |p| p.saturating_sub(sent.elapsed())));
    }
    stats(lat, misses)
}

/// 입력창이 화면에 보이는지. 원본은 빈 입력창에 이 안내문을 그린다.
const INPUT_HINT: &str = "Type your message";
const DONE_CHOICE: &str = "I'm experienced with GJC";

/// 화면의 선택 대화상자를 닫는다. 온보딩의 "I'm experienced with GJC" 항목이 있으면 그것을 골라 설정에 남기고(Esc와 "Later"는 다음 실행에 다시 뜬다), 없으면 Esc를 누른다.
/// 닫은 횟수를 돌려준다.
fn dismiss_dialogs(term: &mut Term) -> usize {
    let mut n = 0;
    while n < 8 && (term.screen_contains("Enter choose") || term.screen_contains("Esc cancel") || term.screen_contains("Esc use English")) {
        if term.screen_text().lines().any(|l| l.trim().trim_start_matches("❯ ") == DONE_CHOICE) {
            for _ in 0..8 {
                if term.screen_contains(&format!("❯ {DONE_CHOICE}")) {
                    break;
                }
                term.send(b"\x1b[B");
                term.pump_for(Duration::from_millis(150));
            }
            term.send(b"\r");
        } else {
            term.send(b"\x1b");
        }
        term.pump_until_quiet(Duration::from_millis(700), Duration::from_secs(10));
        n += 1;
    }
    n
}

/// 화면을 `up` 키로 `--scroll`번 위로, `down` 키로 그만큼 아래로 넘긴다(키 사이 `--scroll-gap-ms`).
/// 키마다 그 뒤 첫 출력까지의 시간을 재고, 방향마다 가장 긴 출력 공백·CPU·마지막 키 뒤 화면이 잠잠해질 때까지의 시간을 낸다.
/// 화면이 실제로 움직였는지(위로 넘긴 뒤 화면 글이 달라졌는지)와 끝에 처음 화면으로 돌아왔는지도 적는다.
/// 키에 답이 없으면(대상이 그 키로 화면을 넘기지 않으면) `unanswered`가 횟수와 같고 `moved`가 거짓이다.
/// 스트리밍 중(`--scroll-while-streaming`)에는 출력이 그치지 않으므로 잠잠해지기를 기다리지 않고, 스트림의 출력도 "첫 출력"에
/// 잡히며 화면 비교(`moved`·`returned_to_start`)는 뜻이 없다. 그때 볼 값은 최대 출력 공백과 CPU다.
fn scroll_burst(term: &mut Term, o: &Opts, up: &[u8], down: &[u8]) -> Value {
    let gap = Duration::from_millis(o.scroll_gap_ms);
    let start_screen = term.screen_text();
    let direction = |term: &mut Term, key: &[u8]| -> (Value, String) {
        let (cpu0, bytes0, frames0) = (term.cpu_seconds(), term.bytes, term.frames);
        let mut first_output = Vec::new();
        let mut unanswered = 0usize;
        term.reset_gap();
        let began = Instant::now();
        let mut last_key = began;
        for _ in 0..o.scroll {
            let before = term.bytes;
            last_key = Instant::now();
            term.send(key);
            match term.wait_for(gap.max(Duration::from_millis(250)), |t| t.bytes > before) {
                Some(seen) => first_output.push(ms(seen.saturating_duration_since(last_key))),
                None => unanswered += 1,
            }
            term.pump_for(gap.saturating_sub(last_key.elapsed()));
        }
        let burst_gap = term.max_gap;
        let long_gaps: Vec<Value> = term.long_gaps.iter().map(|(at, len)| json!({"at_ms": at.round(), "ms": len.round()})).collect();
        let settled = if o.scroll_while_streaming {
            None
        } else {
            term.pump_until_quiet(Duration::from_millis(400), Duration::from_secs(20));
            term.last_output.map(|t| ms(t.saturating_duration_since(last_key)))
        };
        let screen = term.screen_text();
        let measured = json!({
            "burst_ms": ms(last_key.saturating_duration_since(began)),
            "first_output_after_key": stats(first_output, unanswered),
            "max_output_gap_ms": ms(burst_gap), "output_gaps_over_200ms": long_gaps,
            "settled_after_last_key_ms": settled,
            "cpu_s": ((term.cpu_seconds() - cpu0) * 100.0).round() / 100.0, "pty_bytes": term.bytes - bytes0, "frames": term.frames - frames0,
        });
        (measured, screen)
    };
    let (up_measured, top_screen) = direction(term, up);
    let (down_measured, end_screen) = direction(term, down);
    json!({
        "count": o.scroll, "gap_ms": o.scroll_gap_ms, "while_streaming": o.scroll_while_streaming,
        "moved": top_screen != start_screen, "returned_to_start": end_screen == start_screen,
        "up": up_measured, "down": down_measured,
        "screen_after_up": tail(&top_screen, 4),
    })
}

/// 창 크기를 원래 크기와 좁힌 크기(40칸·10줄 작게) 사이에서 번갈아 바꾼다. 마지막은 원래 크기로 돌아온다.
/// 변경마다 그 뒤 첫 출력까지의 시간을 재고, 연타 전체의 가장 긴 출력 공백과 CPU, 마지막 변경 뒤 화면이 잠잠해질 때까지의 시간을 낸다.
fn resize_burst(term: &mut Term, o: &Opts) -> Value {
    let gap = Duration::from_millis(o.resize_gap_ms);
    let small = (o.rows.saturating_sub(10).max(10), o.cols.saturating_sub(40).max(40));
    let (cpu0, bytes0, frames0) = (term.cpu_seconds(), term.bytes, term.frames);
    let mut first_output = Vec::new();
    let mut unanswered = 0usize;
    let mut failed: Option<String> = None;
    term.reset_gap();
    let began = Instant::now();
    let mut last_resize = began;
    for i in 0..o.resize_burst {
        // 짝수 번째에 좁히고 홀수 번째에 되돌린다. 횟수가 홀수면 마지막에 한 번 더 되돌린다.
        let (rows, cols) = if i % 2 == 0 { small } else { (o.rows, o.cols) };
        let before = term.bytes;
        last_resize = Instant::now();
        if let Err(e) = term.resize(rows, cols) {
            failed = Some(e);
            break;
        }
        match term.wait_for(gap, |t| t.bytes > before) {
            Some(seen) => first_output.push(ms(seen.saturating_duration_since(last_resize))),
            None => unanswered += 1,
        }
        term.pump_for(gap.saturating_sub(last_resize.elapsed()));
    }
    if o.resize_burst % 2 == 1 && failed.is_none() {
        last_resize = Instant::now();
        if let Err(e) = term.resize(o.rows, o.cols) {
            failed = Some(e);
        }
    }
    let burst_gap = term.max_gap;
    let long_gaps: Vec<Value> = term.long_gaps.iter().map(|(at, len)| json!({"at_ms": at.round(), "ms": len.round()})).collect();
    term.pump_until_quiet(Duration::from_millis(600), Duration::from_secs(20));
    let settled = term.last_output.map(|t| ms(t.saturating_duration_since(last_resize)));
    json!({
        "count": o.resize_burst, "gap_ms": o.resize_gap_ms, "while_streaming": o.resize_while_streaming, "small": [small.0, small.1], "error": failed,
        "burst_ms": ms(last_resize.saturating_duration_since(began)),
        "first_output_after_resize": stats(first_output, unanswered),
        "max_output_gap_ms": ms(burst_gap), "output_gaps_over_200ms": long_gaps,
        "settled_after_last_resize_ms": settled,
        "cpu_s": ((term.cpu_seconds() - cpu0) * 100.0).round() / 100.0, "pty_bytes": term.bytes - bytes0, "frames": term.frames - frames0,
        "screen_tail": tail(&term.screen_text(), 4),
    })
}

/// 서브에이전트 요청들이 지금 어디까지 왔는지: 요청 수, 그 가운데 끝난 수, 보낸 글 조각 수(요청별).
/// 측정 구간 동안 서브에이전트가 실제로 스트리밍 중이었는지를 결과에 남긴다.
fn sub_progress(mock: &Mock) -> Value {
    let log = mock.snapshot();
    let subs: Vec<&mock::RequestLog> = log.iter().filter(|r| r.sub).collect();
    json!({"requests": subs.len(), "finished": subs.iter().filter(|r| r.finished).count(), "deltas_sent": subs.iter().map(|r| r.delta_sent.len()).collect::<Vec<_>>()})
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    lines.iter().skip(lines.len().saturating_sub(n)).copied().collect::<Vec<_>>().join("\n")
}

fn one_run(o: &Opts, run: usize) -> Result<Value, String> {
    let home = match &o.keep_home {
        Some(h) => h.clone(),
        None => std::env::temp_dir().join(format!("tuibench-{}-{run}", std::process::id())),
    };
    let fresh = o.keep_home.is_none();
    if fresh {
        let _ = std::fs::remove_dir_all(&home);
    }
    let agent = home.join("agent");
    let work = home.join("work");
    std::fs::create_dir_all(&agent).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let subs = (o.subagents > 0).then(|| mock::Subs { count: o.subagents, deltas: if o.sub_deltas > 0 { o.sub_deltas } else { o.deltas * 2 + (45_000 / o.gap_ms.max(1)) as usize } });
    let mock = Mock::start(o.deltas, Duration::from_millis(o.gap_ms), o.shape, o.tool_cmd.clone(), subs)?;
    let mut models_yml = format!("providers:\n  mock:\n    baseUrl: http://127.0.0.1:{}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n", mock.port());
    for extra in 0..o.extra_models {
        // 프로바이더 하나에 20개씩 나눠 넣는다(같은 모의 서버를 가리킨다).
        if extra % 20 == 0 {
            models_yml.push_str(&format!("  extra{}:\n    baseUrl: http://127.0.0.1:{}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n", extra / 20, mock.port()));
        }
        models_yml.push_str(&format!("    - id: x{extra}\n      name: extra {extra}\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n"));
    }
    std::fs::write(agent.join("models.yml"), models_yml)
    .map_err(|e| e.to_string())?;

    let mut args = vec!["--model".to_string(), "mock/m".to_string()];
    args.extend(o.extra.iter().cloned());
    let env = [
        ("PATH", std::env::var("PATH").unwrap_or_default()),
        ("HOME", home.to_string_lossy().into_owned()),
        ("GJC_CODING_AGENT_DIR", agent.to_string_lossy().into_owned()),
        ("GJC_NOTIFY", "off".into()),
        ("TERM", "xterm-256color".into()),
        ("COLORTERM", "truecolor".into()),
        ("LANG", "C.UTF-8".into()),
    ];
    let mut res = serde_json::Map::new();
    // 준비 실행(측정 안 함): 새 HOME에서는 언어 선택·온보딩 대화상자가 뜬다. 한 번 띄워 닫고 끝내 설정에 남긴다.
    // 지정한 HOME(`--home`)은 표식 파일이 없을 때 한 번만 준비한다. 준비 실행에는 대상 인자(`-c` 등)를 넘기지 않는다.
    let marker = home.join(".tuibench-prepped");
    if !marker.exists() {
        let prep_args = vec!["--model".to_string(), "mock/m".to_string()];
        let mut prep = Term::spawn(&o.binary, &prep_args, &env, &work, o.rows, o.cols)?;
        prep.pump_until_quiet(Duration::from_millis(1200), Duration::from_secs(45));
        let closed = dismiss_dialogs(&mut prep);
        prep.quit(Duration::from_secs(8));
        res.insert("prep_run_dialogs_closed".into(), json!(closed));
        let _ = std::fs::write(&marker, b"");
    }
    let t0 = Instant::now();
    let mut term = Term::spawn(&o.binary, &args, &env, &work, o.rows, o.cols)?;

    // 1) 시작. 입력 준비는 입력창 안내문이 화면에 나타난 시각이다.
    let input_ready = term.wait_for(Duration::from_secs(60), |t| t.screen_contains(INPUT_HINT));
    term.pump_until_quiet(Duration::from_millis(1200), Duration::from_secs(45));
    res.insert(
        "startup".into(),
        json!({
            "first_byte_ms": since(t0, term.first_byte), "first_frame_ms": since(t0, term.first_frame), "input_ready_ms": since(t0, input_ready), "settled_ms": since(t0, term.last_output),
            "bytes": term.bytes, "frames": term.frames, "cpu_s": term.cpu_seconds(), "rss_mb": term.rss_mb(),
            "queries_seen": term.queries_seen(), "screen_tail": tail(&term.screen_text(), 8),
        }),
    );

    // 측정 실행에서도 대화상자가 남아 있으면 닫고 기록한다(이 경우 시작 시간은 대화상자까지의 시간이다).
    let leftover = dismiss_dialogs(&mut term);
    res.insert("dialogs_closed_in_measured_run".into(), json!(leftover));
    res.insert("screen_before_typing".into(), json!(tail(&term.screen_text(), 6)));

    // SDK 클라이언트: 세션 호스트 endpoint를 찾아 `turn_stream` 능력으로 N개를 붙인다. 이후 구간은 이 연결들이 붙은 상태로 잰다.
    let sdk_clients = if o.sdk_clients > 0 { Some(sdk::attach(&work, o.sdk_clients, !o.sdk_lean)) } else { None };

    // 2) 대기 중 입력→표시
    let key_timeout = Duration::from_secs(2);
    res.insert("keys_idle".into(), type_token(&mut term, "zqj", "qzxjkvwyqzxjkvwypfgh", key_timeout, None));

    // 3) 전송과 스트리밍
    let reqs_before = mock.request_count();
    let (bytes0, frames0, cpu0) = (term.bytes, term.frames, term.cpu_seconds());
    term.reset_gap();
    let enter = Instant::now();
    term.send(b"\r");
    let stream_span = Duration::from_millis(o.gap_ms * o.deltas as u64);
    let mut painted: Vec<Option<Instant>> = vec![None; o.deltas];
    let mut locked: Option<usize> = None;
    let mut next = 0usize;
    // 도구를 먼저 돌리는 턴은 도구가 끝날 때까지를 더 기다린다.
    let tool_first = o.tool_cmd.is_some() || o.subagents > 0;
    let deadline = stream_span + Duration::from_secs(if tool_first { 160 } else { 40 });
    let last_seen = term.wait_for(deadline, |t| {
        if locked.is_none() {
            locked = (reqs_before..mock.request_count()).find(|k| t.screen_contains(&mock::token(*k, 0)));
        }
        let Some(k) = locked else { return false };
        // 화면에 보이는 가장 뒤 토큰까지를 지금 그려진 것으로 친다(한 프레임에 여러 토큰이 한꺼번에 그려질 수 있다).
        if let Some(j) = mock::max_token_index(&t.screen_text(), k).filter(|j| *j >= next && *j < painted.len()) {
            for slot in painted.iter_mut().take(j + 1).skip(next) {
                *slot = Some(t.stamp());
            }
            next = j + 1;
        }
        next >= painted.len()
    });
    let turn_gap = term.max_gap;
    let long_gaps: Vec<Value> = term.long_gaps.iter().map(|(at, len)| json!({"at_ms": at.round(), "ms": len.round()})).collect();
    term.pump_until_quiet(Duration::from_millis(1500), Duration::from_secs(10));
    let log = mock.snapshot();
    let req = locked.and_then(|k| log.get(k));
    let mut lag = Vec::new();
    if let Some(r) = req {
        for (sent, seen) in r.delta_sent.iter().zip(&painted) {
            if let Some(seen) = seen {
                lag.push(ms(seen.saturating_duration_since(*sent)));
            }
        }
    }
    // 도구 왕복: 도구를 부른 요청이 온 때부터 도구 결과가 붙은 다음 요청이 온 때까지.
    // 그 사이에 서브에이전트의 요청이 끼어 있을 수 있으니, 부모의 바로 앞 요청을 찾는다.
    let tool_roundtrip = locked.filter(|_| tool_first).and_then(|k| {
        let before = (reqs_before..k).rev().find(|j| log.get(*j).is_some_and(|r| !r.sub))?;
        Some(ms(log.get(k)?.arrived.saturating_duration_since(log.get(before)?.arrived)))
    });
    let unpainted = painted.iter().filter(|p| p.is_none()).count();
    let stream_s = stream_span.as_secs_f64();
    let cpu_used = term.cpu_seconds() - cpu0;
    let frames = term.frames - frames0;
    res.insert(
        "streaming".into(),
        json!({
            "requests_after_enter": mock.request_count() - reqs_before,
            "tool_cmd": o.tool_cmd, "tool_roundtrip_ms": tool_roundtrip, "turn_ms": last_seen.map(|seen| ms(seen.saturating_duration_since(enter))),
            "enter_to_request_ms": req.map(|r| ms(r.arrived.saturating_duration_since(enter))),
            "enter_to_first_token_painted_ms": painted.first().copied().flatten().map(|p| ms(p.saturating_duration_since(enter))),
            "deltas": o.deltas, "delta_gap_ms": o.gap_ms, "shape": format!("{:?}", o.shape), "stream_s": stream_s, "completed": last_seen.is_some(),
            "max_output_gap_ms": ms(turn_gap), "output_gaps_over_200ms": long_gaps,
            "delta_to_paint": stats(lag, unpainted),
            "frames": frames, "fps": (frames as f64 / stream_s * 10.0).round() / 10.0,
            "pty_bytes": term.bytes - bytes0, "bytes_per_frame": (term.bytes - bytes0).checked_div(frames).unwrap_or(0),
            "cpu_s": (cpu_used * 100.0).round() / 100.0, "cpu_pct_of_one_core": (cpu_used / stream_s * 100.0).round(),
            "rss_mb": term.rss_mb(), "screen_tail": tail(&term.screen_text(), 6),
        }),
    );
    let mut sub_marks = vec![("after_turn", sub_progress(&mock))];

    // 3b) 화면 넘기기 연타(긴 대화가 화면에 있고 입력창이 빈 상태): PageUp/PageDown, 이어서 마우스 휠.
    if o.scroll > 0 && !o.scroll_while_streaming {
        res.insert("scroll_page".into(), scroll_burst(&mut term, o, b"\x1b[5~", b"\x1b[6~"));
        res.insert("scroll_wheel".into(), scroll_burst(&mut term, o, b"\x1b[<64;10;10M", b"\x1b[<65;10;10M"));
    }

    // 4) 턴 뒤 입력→표시
    let (idle_cpu0, idle_began) = (term.cpu_seconds(), Instant::now());
    term.reset_gap();
    res.insert("keys_after_turn".into(), type_token(&mut term, "jzq", "vjkqxzwypfghvjkq", key_timeout, None));
    // 부모 턴이 끝난 뒤의 구간. 서브에이전트가 뒤에서 돌고 있으면 이 구간의 CPU와 출력 공백이 그 부담이다.
    let idle_s = idle_began.elapsed().as_secs_f64();
    res.insert(
        "after_turn_idle".into(),
        json!({"span_s": (idle_s * 100.0).round() / 100.0, "cpu_pct_of_one_core": ((term.cpu_seconds() - idle_cpu0) / idle_s * 100.0).round(), "max_output_gap_ms": ms(term.max_gap)}),
    );
    sub_marks.push(("after_keys", sub_progress(&mock)));

    // 4b) 한가할 때 창 크기 변경 연타(긴 대화가 화면에 있는 상태)
    if o.resize_burst > 0 && !o.resize_while_streaming {
        res.insert("resize".into(), resize_burst(&mut term, o));
        res.insert("keys_after_resize".into(), type_token(&mut term, "zjq", "kvqxjzwypfghkvqx", key_timeout, None));
    }

    // 5) 스트리밍 중 입력→표시: 입력창의 글자를 보낸 채 두 번째 턴을 시작하고 250 ms마다 한 글자씩 친다.
    term.send(b"\r");
    term.pump_for(Duration::from_millis(1500));
    if o.resize_burst > 0 && o.resize_while_streaming {
        res.insert("resize".into(), resize_burst(&mut term, o));
    }
    if o.scroll > 0 && o.scroll_while_streaming {
        res.insert("scroll_page".into(), scroll_burst(&mut term, o, b"\x1b[5~", b"\x1b[6~"));
        res.insert("scroll_wheel".into(), scroll_burst(&mut term, o, b"\x1b[<64;10;10M", b"\x1b[<65;10;10M"));
        // 스트림이 넘기기 연타보다 먼저 끝났으면 "스트리밍 중"의 값이 아니다.
        let still = mock.snapshot().last().is_some_and(|r| !r.finished);
        res.insert("scroll_stream_still_running_after".into(), json!(still));
    }
    res.insert("keys_while_streaming".into(), type_token(&mut term, "qjz", "xqzjwvkyxqzjwvkyxqzj", key_timeout, Some(Duration::from_millis(250))));

    sub_marks.push(("end", sub_progress(&mock)));
    if o.subagents > 0 {
        res.insert("subagents".into(), json!({"asked": o.subagents, "deltas_each": subs.map(|s| s.deltas), "progress": sub_marks.into_iter().map(|(at, p)| json!({"at": at, "state": p})).collect::<Vec<_>>()}));
    }

    // 6) 종료
    let quit = Instant::now();
    let exited = term.quit(Duration::from_secs(8));
    res.insert("exit".into(), json!({"ms": ms(quit.elapsed()), "forced_kill": !exited}));
    res.insert("total_rss_mb".into(), json!(term.rss_peak_mb));
    if let Some(clients) = sdk_clients {
        let log = mock.snapshot();
        res.insert("sdk".into(), clients.finish(locked.and_then(|k| log.get(k)).map(|r| r.delta_sent.as_slice()).unwrap_or_default()));
    }
    drop(term);
    mock.stop();
    if fresh {
        let _ = std::fs::remove_dir_all(&home);
    }
    Ok(Value::Object(res))
}

/// 여러 실행의 같은 경로 값을 모아 중앙값을 낸다.
fn median_of(runs: &[Value], pointer: &str) -> Value {
    let mut v: Vec<f64> = runs.iter().filter_map(|r| r.pointer(pointer).and_then(Value::as_f64)).collect();
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(v.len() / 2).map_or(Value::Null, |m| json!(m))
}

fn binary_info(path: &str) -> Value {
    let size = std::fs::metadata(Path::new(path)).map(|m| m.len()).ok();
    json!({"path": path, "size_bytes": size})
}

fn main() -> std::process::ExitCode {
    let o = match parse_opts() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::from(2);
        }
    };
    let mut runs = Vec::new();
    for i in 0..o.runs {
        match one_run(&o, i) {
            Ok(r) => {
                eprintln!("실행 {}/{} 완료", i + 1, o.runs);
                runs.push(r);
            }
            Err(e) => {
                eprintln!("실행 {} 실패: {e}", i + 1);
                return std::process::ExitCode::from(1);
            }
        }
    }
    const KEYS: [&str; 18] = [
        "/startup/first_byte_ms", "/startup/first_frame_ms", "/startup/input_ready_ms", "/startup/settled_ms", "/startup/cpu_s", "/startup/rss_mb",
        "/keys_idle/median_ms", "/keys_idle/p95_ms", "/streaming/enter_to_request_ms", "/streaming/enter_to_first_token_painted_ms",
        "/streaming/delta_to_paint/median_ms", "/streaming/delta_to_paint/p95_ms", "/streaming/delta_to_paint/max_ms", "/streaming/max_output_gap_ms",
        "/streaming/fps", "/streaming/cpu_pct_of_one_core", "/keys_while_streaming/median_ms", "/exit/ms",
    ];
    let summary: serde_json::Map<String, Value> = KEYS.iter().map(|k| (k.trim_start_matches('/').replace('/', "."), median_of(&runs, k))).collect();
    let doc = json!({
        "tool": "tuibench 0.1.0", "binary": binary_info(&o.binary), "args": o.extra, "terminal": {"rows": o.rows, "cols": o.cols},
        "runs": o.runs, "summary_median": summary, "per_run": runs,
    });
    let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
    if let Err(e) = std::fs::write(&o.out, &text) {
        eprintln!("결과를 쓰지 못했습니다: {e}");
        return std::process::ExitCode::from(1);
    }
    println!("{}", serde_json::to_string_pretty(&doc.get("summary_median")).unwrap_or_default());
    std::process::ExitCode::SUCCESS
}
