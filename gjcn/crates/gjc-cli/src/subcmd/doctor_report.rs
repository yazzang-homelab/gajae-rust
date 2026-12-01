//! `gjc doctor` 보고서 마무리와 출력. 원본 `cli/doctor/report.ts`(`finalizeReport`·`renderDoctorJson`·`renderDoctorText`)와 `runner.ts`의 `coverage`.

use serde_json::{Map, Value, json};

pub const EXIT_OK: u8 = 0;
pub const EXIT_FINDINGS: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_INCOMPLETE: u8 = 3;

/// 원본 `EVIDENCE_KEYS`: 보고서에 남기는 증거 키만 통과시킨다.
const EVIDENCE_KEYS: &[&str] = &[
    "runtimeVersion", "platform", "arch", "channel", "schemaCoverage", "startupStatus", "runtimeProbed", "aclCoverage", "mode", "ownerMatches", "contentsRead", "authenticationProbed",
    "present", "errno", "schemaLocation", "enabled", "counts", "fileKind", "version", "integrityResult", "processObservation", "generation", "occupancy", "readiness", "rootId",
    "safeLabel", "candidateCount", "autoload", "hasAuth", "status", "sourceClass", "artifactStatus", "transport", "count", "warningCount",
];

/// 원본 `sanitize`: 깊이 4 넘김은 `"[bounded]"`, 문자열은 제어 문자를 `?`로 바꿔 512 UTF-16 단위까지, 배열·객체는 100개까지.
fn sanitize(value: &Value, depth: u32) -> Value {
    if depth > 4 {
        return json!("[bounded]");
    }
    match value {
        Value::String(s) => {
            let cleaned: String = s.chars().map(|c| if (c as u32) < 0x20 || c as u32 == 0x7f { '?' } else { c }).collect();
            // JS `slice(0, 512)`는 UTF-16 단위 기준이다.
            let mut units = 0;
            let mut out = String::new();
            for c in cleaned.chars() {
                units += c.len_utf16();
                if units > 512 {
                    break;
                }
                out.push(c);
            }
            Value::String(out)
        }
        Value::Number(_) | Value::Bool(_) | Value::Null => value.clone(),
        Value::Array(a) => Value::Array(a.iter().take(100).map(|v| sanitize(v, depth + 1)).collect()),
        Value::Object(m) => Value::Object(m.iter().take(100).map(|(k, v)| (k.clone(), sanitize(v, depth + 1))).collect()),
    }
}

fn sanitize_evidence(value: &Value) -> Value {
    let mut out = Map::new();
    if let Value::Object(m) = value {
        for (k, v) in m {
            if EVIDENCE_KEYS.contains(&k.as_str()) {
                out.insert(k.clone(), sanitize(v, 0));
            }
        }
    }
    Value::Object(out)
}

fn field<'a>(check: &'a Value, key: &str) -> &'a str {
    check.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 원본 `coverage`.
pub fn coverage(checks: &[Value], requested: usize) -> Value {
    let count = |pred: &dyn Fn(&str) -> bool| checks.iter().filter(|c| pred(field(c, "execution"))).count();
    json!({
        "requested": requested,
        "expanded": checks.len(),
        "attempted": count(&|e| e != "not_selected"),
        "completed": count(&|e| e == "completed"),
        "blocked": count(&|e| e == "blocked" || e == "cancelled"),
        "timedOut": count(&|e| e == "timeout"),
        "unsupported": count(&|e| e == "unsupported"),
    })
}

pub struct Finalize {
    pub run_id: String,
    pub mode: &'static str,
    pub generated_at: String,
    pub duration_ms: u64,
    pub subject: Value,
    pub selection: Value,
    pub coverage: Value,
    pub checks: Vec<Value>,
    pub timeout_ms: u64,
    pub invocation_error: Option<String>,
}

/// 원본 `finalizeReport`(보수 없음: 이 구현은 진단·미리보기만 한다).
pub fn finalize(input: Finalize) -> Value {
    let checks: Vec<Value> = input
        .checks
        .into_iter()
        .map(|mut c| {
            if let Value::Object(m) = &mut c {
                let evidence = m.get("evidence").map(sanitize_evidence).unwrap_or_else(|| json!({}));
                m.insert("evidence".into(), evidence);
            }
            c
        })
        .collect();
    let mut verdict = "healthy";
    if checks.iter().any(|c| matches!(field(c, "execution"), "timeout" | "blocked" | "unsupported") || field(c, "health") == "unknown") {
        verdict = "inconclusive";
    } else if checks.iter().any(|c| field(c, "health") == "error") {
        verdict = "unhealthy";
    } else if checks.iter().any(|c| field(c, "health") == "warning") {
        verdict = "degraded";
    }
    let cov = |key: &str| input.coverage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let incomplete = cov("timedOut") > 0 || cov("blocked") > 0 || cov("unsupported") > 0;
    let exit = if input.invocation_error.is_some() {
        EXIT_USAGE
    } else if incomplete || verdict == "inconclusive" {
        EXIT_INCOMPLETE
    } else if verdict == "unhealthy" {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    };
    let mut report = Map::new();
    report.insert("schemaVersion".into(), json!(1));
    report.insert("command".into(), json!("doctor"));
    report.insert("runId".into(), json!(input.run_id));
    report.insert("mode".into(), json!(input.mode));
    report.insert("generatedAt".into(), json!(input.generated_at));
    report.insert("durationMs".into(), json!(input.duration_ms));
    report.insert("subject".into(), input.subject);
    report.insert("selection".into(), input.selection);
    report.insert("coverage".into(), input.coverage);
    report.insert("summary".into(), json!({"verdict": verdict, "exitCode": exit}));
    report.insert("checks".into(), Value::Array(checks));
    report.insert("repairs".into(), json!([]));
    report.insert("limits".into(), json!({"fileBytes": 1024 * 1024, "probeOutputBytes": 64 * 1024, "timeoutMs": input.timeout_ms}));
    if let Some(e) = input.invocation_error {
        report.insert("invocationError".into(), json!(e));
    }
    Value::Object(report)
}

pub fn exit_code(report: &Value) -> u8 {
    report.pointer("/summary/exitCode").and_then(Value::as_u64).unwrap_or(0) as u8
}

/// 원본 `renderDoctorJson`.
pub fn render_json(report: &Value) -> String {
    format!("{}\n", serde_json::to_string(report).unwrap_or_default())
}

/// 원본 `renderDoctorText`.
pub fn render_text(report: &Value) -> String {
    let checks = report.get("checks").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut lines = vec![
        format!("gjc doctor ({})", field(report, "mode")),
        format!("verdict: {}", report.pointer("/summary/verdict").and_then(Value::as_str).unwrap_or("")),
        format!("exit: {}", exit_code(report)),
        format!("checks: {}", checks.len()),
        "repairs: 0".to_string(),
    ];
    for c in &checks {
        lines.push(format!("- {}: {} ({})", field(c, "id"), field(c, "health"), field(c, "execution")));
        lines.push(format!("  target: {}", field(c, "targetId")));
        let reason = field(c, "reasonCode");
        if !reason.is_empty() {
            lines.push(format!("  reason: {reason}"));
        }
    }
    format!("{}\n", lines.join("\n"))
}
