//! `gjc doctor` 인자 해석. 원본 `cli/doctor/args.ts`의 `parseDoctorArgs`(오류 문구까지 그대로)와 도움말(`doctor-cli.ts`의 `doctorHelp`).

use super::doctor_core::is_target_id;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Diagnose,
    DryRun,
    Fix,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Diagnose => "diagnose",
            Mode::DryRun => "dry-run",
            Mode::Fix => "fix",
        }
    }
}

/// 원본 `DoctorOptions` 중 진단이 쓰는 값. 보수 전용 값(--set-value-json·--ref·--sha256·--allow-risk·--yes·--drain)은 검증만 하고 담지 않는다(보수는 옮기지 않았다).
#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    pub json: bool,
    pub checks: Vec<String>,
    pub scope: Option<String>,
    pub timeout_ms: Option<u64>,
    pub repair: Option<String>,
    pub target_id: Option<String>,
    /// `--drain`(service.restart-owned 전용): 비우기를 기다리는 초.
    pub drain_seconds: Option<u64>,
}

const ACTIONS: &[(&str, &str)] = &[
    ("config.set-validated", "config"),
    ("mcp.set-startup-policy", "mcp"),
    ("permissions.restrict-owned-config", "permission"),
    ("install.restore-binary", "binary"),
    ("install.repair-managed-link", "link"),
    ("plugin.restore-known-artifact", "plugin"),
    ("plugin.quarantine-selected", "plugin"),
    ("service.restart-owned", "service"),
    ("service.detach-owned-stale-artifact", "artifact"),
];

const RISKS: &[&str] = &["config-change", "permission-change", "install-replace", "plugin-change", "service-interruption", "artifact-detach", "network", "external-execution"];

/// 원본 `value()`: 다음 토큰이 없거나 `-`로 시작하면 값 없음.
fn next_value(argv: &[String], i: usize) -> Option<&String> {
    argv.get(i + 1).filter(|v| !v.is_empty() && !v.starts_with('-'))
}

fn link_candidate_id(value: &str) -> bool {
    // ^c1:link:r[0-9a-f]{64}:(source|wrapper|binary):p[0-9a-f]{64}$
    let parts: Vec<&str> = value.split(':').collect();
    let digest = |s: &str, prefix: char| s.len() == 65 && s.starts_with(prefix) && s[1..].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    parts.len() == 5 && parts[0] == "c1" && parts[1] == "link" && digest(parts[2], 'r') && matches!(parts[3], "source" | "wrapper" | "binary") && digest(parts[4], 'p')
}

/// 원본 `parseDoctorArgs`. 오류는 문구만 돌려준다.
pub fn parse(argv: &[String]) -> Result<Options, String> {
    let mut mode = Mode::Diagnose;
    let mut json = false;
    let mut scope: Option<String> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut repair: Option<String> = None;
    let mut target_id: Option<String> = None;
    let mut set_value: Option<bool> = None;
    let mut reference: Option<String> = None;
    let mut sha256: Option<String> = None;
    let mut drain: Option<u64> = None;
    let mut checks: Vec<String> = Vec::new();
    let mut allow: Vec<String> = Vec::new();
    let singleton = ["--repair", "--target", "--set-value-json", "--ref", "--sha256", "--scope", "--timeout-ms"];
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        i += 1;
        let at = i - 1;
        match arg {
            "--json" => {
                json = true;
                continue;
            }
            "--help" | "-h" => continue,
            "--fix" => {
                if mode != Mode::DryRun {
                    mode = Mode::Fix;
                }
                continue;
            }
            "--dry-run" => {
                mode = Mode::DryRun;
                continue;
            }
            "--yes" => continue,
            _ => {}
        }
        let (flag, inline) = match arg.find('=') {
            Some(eq) => (&arg[..eq], Some(arg[eq + 1..].to_string())),
            None => (arg, None),
        };
        if flag == "--check" || flag == "--allow-risk" {
            let value = match &inline {
                Some(v) => Some(v.clone()),
                None => next_value(argv, at).cloned(),
            };
            let Some(value) = value.filter(|v| !v.is_empty()) else { return Err(format!("{flag} requires a value")) };
            if inline.is_none() {
                i += 1;
            }
            if flag == "--check" {
                if !checks.contains(&value) {
                    checks.push(value);
                }
            } else {
                if !RISKS.contains(&value.as_str()) {
                    return Err("unknown risk class".to_string());
                }
                if !allow.contains(&value) {
                    allow.push(value);
                }
            }
            continue;
        }
        if singleton.contains(&flag) {
            let repeated = match flag {
                "--repair" => repair.as_ref().is_some_and(|v| !v.is_empty()),
                "--target" => target_id.as_ref().is_some_and(|v| !v.is_empty()),
                "--set-value-json" => set_value.is_some(),
                "--ref" => reference.as_ref().is_some_and(|v| !v.is_empty()),
                "--sha256" => sha256.as_ref().is_some_and(|v| !v.is_empty()),
                "--scope" => scope.is_some(),
                _ => timeout_ms.is_some(),
            };
            if repeated {
                return Err(format!("{flag} may be specified only once"));
            }
            let value = match &inline {
                Some(v) => Some(v.clone()),
                None => next_value(argv, at).cloned(),
            };
            let Some(value) = value.filter(|v| !v.is_empty()) else { return Err(format!("{flag} requires a value")) };
            if inline.is_none() {
                i += 1;
            }
            match flag {
                "--repair" => {
                    if !ACTIONS.iter().any(|(a, _)| *a == value) {
                        return Err("unknown repair action".to_string());
                    }
                    repair = Some(value);
                }
                "--target" => target_id = Some(value),
                "--set-value-json" => {
                    if value != "true" && value != "false" {
                        return Err("--set-value-json accepts only true or false".to_string());
                    }
                    set_value = Some(value == "true");
                }
                "--ref" => reference = Some(value),
                "--sha256" => {
                    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err("--sha256 must be 64 hexadecimal characters".to_string());
                    }
                    sha256 = Some(value.to_lowercase());
                }
                "--scope" => {
                    if value != "user" && value != "project" {
                        return Err("--scope must be user or project".to_string());
                    }
                    scope = Some(value);
                }
                _ => {
                    // `Number(v)`: 정수이고 1000..=120000.
                    let n = js_number(&value).filter(|n| n.fract() == 0.0 && (1000.0..=120000.0).contains(n));
                    match n {
                        Some(n) => timeout_ms = Some(n as u64),
                        None => return Err("--timeout-ms must be an integer from 1000 to 120000".to_string()),
                    }
                }
            }
            continue;
        }
        if arg == "--drain" {
            if drain.is_some() {
                return Err("--drain may be specified only once".to_string());
            }
            drain = Some(30);
            continue;
        }
        if arg.starts_with("--") {
            return Err("unknown option".to_string());
        }
        return Err("unexpected argument".to_string());
    }
    let repair_str = repair.as_deref();
    if mode == Mode::Fix && (repair.is_none() || target_id.is_none()) {
        return Err("--fix requires --repair and --target".to_string());
    }
    if mode == Mode::DryRun && repair.is_some() && target_id.is_none() {
        return Err("--repair requires --target".to_string());
    }
    if drain.is_some() && repair_str != Some("service.restart-owned") {
        return Err("--drain is only valid for service.restart-owned".to_string());
    }
    if let Some(t) = &target_id
        && !is_target_id(t)
    {
        return Err("target must be a stable doctor target ID".to_string());
    }
    if let (Some(r), Some(t)) = (repair_str, &target_id) {
        let kind = ACTIONS.iter().find(|(a, _)| *a == r).map(|(_, k)| *k).unwrap_or("");
        if t.split(':').nth(1) != Some(kind) {
            return Err("repair action does not match target kind".to_string());
        }
    }
    if let (Some(s), Some(t)) = (&scope, &target_id) {
        let parts: Vec<&str> = t.split(':').collect();
        let target_scope = if parts.contains(&"user") { Some("user") } else if parts.contains(&"project") { Some("project") } else { None };
        match target_scope {
            None => return Err("--scope is unsupported for this target".to_string()),
            Some(ts) if ts != s => return Err("--scope does not match target scope".to_string()),
            _ => {}
        }
    }
    let config_like = matches!(repair_str, Some("config.set-validated" | "mcp.set-startup-policy"));
    if config_like && set_value.is_none() {
        return Err("this action requires --set-value-json true|false".to_string());
    }
    if !config_like && set_value.is_some() {
        return Err("--set-value-json is only valid for config or MCP repairs".to_string());
    }
    let restore_like = matches!(repair_str, Some("install.restore-binary" | "plugin.restore-known-artifact"));
    if !restore_like && sha256.is_some() {
        return Err("--sha256 is only valid for binary or plugin restore".to_string());
    }
    if !restore_like && reference.is_some() && repair_str != Some("install.repair-managed-link") {
        return Err("--ref is not valid for this repair".to_string());
    }
    if repair_str == Some("install.repair-managed-link") && mode == Mode::Fix && reference.is_none() {
        return Err("install.repair-managed-link requires --ref".to_string());
    }
    if repair_str == Some("install.repair-managed-link")
        && let Some(r) = &reference
        && !link_candidate_id(r)
    {
        return Err("--ref must be a c1 link candidate ID".to_string());
    }
    Ok(Options { mode, json, checks, scope, timeout_ms, repair, target_id, drain_seconds: drain })
}

/// JS `Number(text)`의 10진·16진·지수 표기(공백 제거, 빈 문자열은 0).
fn js_number(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u64::from_str_radix(h, 16).ok().map(|n| n as f64);
    }
    if t.contains(|c: char| c.is_ascii_alphabetic() && c != 'e' && c != 'E') || t.ends_with('_') {
        return None;
    }
    t.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// 원본 `doctorHelp()`.
pub const HELP: &str = "Usage: gjc doctor [options]

Read-only bootstrap diagnostics and explicitly targeted repairs.

Options:
  --json                         Emit machine-readable JSON
  --fix --repair <action>        Apply one approved repair action
  --dry-run                      Preview repair candidates without mutation
  --target <stable-id>           Select the exact report target
  --check <id>                   Select a check (repeatable)
  --scope <user|project>         Constrain target scope
  --set-value-json <true|false>  Boolean value for config/MCP repairs
  --ref <candidate-ref>          Select a repair candidate
  --sha256 <hex>                 Pin an artifact by digest
  --allow-risk <class>           Approve a required risk class (repeatable)
  --yes                          Skip interactive confirmation
  --timeout-ms <n>               Bound diagnostic work
  --drain                        Drain before service restart

Platform notes:
  Repairs fenced by the crash-recovery journal (config.set-validated,
  mcp.set-startup-policy, permissions.restrict-owned-config,
  install.repair-managed-link, plugin.quarantine-selected,
  service.detach-owned-stale-artifact) are unsupported on Windows in this
  release and are refused before any mutation. Diagnosis and --dry-run work
  on every platform.
";
