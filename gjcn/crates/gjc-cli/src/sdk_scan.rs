//! `sdk session …`·`sdk spawn …`·`sdk broker …` 공개 명령의 인자 문법.
//! 원본 `cli/public-command-entry.ts`의 `scanPublicCommand`(94-262)를 `cli/public-command-registry.ts`의
//! `sdk broker`·`sdk spawn`·`sdk session` 하위 서술자(249-495, 공통 경계 플래그 102-124)에 대해 옮겼다.
//! 값이 아닌 이름만 검사하고 argv 값은 오류에 싣지 않는다.

use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    Str,
    Int,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Validation {
    None,
    Positive,
    SearchLimit,
    Sha256,
}

#[derive(Clone)]
struct Flag {
    name: &'static str,
    kind: Kind,
    ch: Option<char>,
    boundary: bool,
    validation: Validation,
    options: &'static [&'static str],
    conflicts: &'static [&'static str],
    requires: &'static [&'static str],
    required: bool,
    multiple: bool,
    default: Option<&'static str>,
}

fn flag(name: &'static str, kind: Kind) -> Flag {
    Flag {
        name,
        kind,
        ch: None,
        boundary: false,
        validation: Validation::None,
        options: &[],
        conflicts: &[],
        requires: &[],
        required: false,
        multiple: false,
        default: None,
    }
}

const HELP_SECTIONS: &[&str] = &["overview", "usage", "children", "arguments", "options", "examples", "recovery"];
const JSON_INPUT: [&str; 3] = ["json-input", "json-input-file", "json-input-stdin"];

/// 경계 플래그(`PUBLIC_BOUNDARY_FLAGS`): 모든 노드가 가진다.
fn boundary_flags() -> Vec<Flag> {
    let mut help = flag("help", Kind::Bool);
    help.ch = Some('h');
    help.boundary = true;
    let mut json = flag("json", Kind::Bool);
    json.boundary = true;
    let mut section = flag("help-section", Kind::Str);
    section.boundary = true;
    section.options = HELP_SECTIONS;
    section.default = Some("overview");
    section.requires = &["help"];
    let mut page = flag("help-page", Kind::Str);
    page.boundary = true;
    page.validation = Validation::Positive;
    page.default = Some("1");
    page.requires = &["help"];
    let mut revision = flag("help-revision", Kind::Str);
    revision.boundary = true;
    revision.validation = Validation::Sha256;
    revision.requires = &["help"];
    vec![help, json, section, page, revision]
}

fn string(name: &'static str) -> Flag {
    flag(name, Kind::Str)
}

fn positive(name: &'static str) -> Flag {
    let mut f = flag(name, Kind::Str);
    f.validation = Validation::Positive;
    f
}

fn json_input_flags() -> Vec<Flag> {
    let mut file = string("json-input-file");
    let mut inline = string("json-input");
    let mut stdin = flag("json-input-stdin", Kind::Bool);
    inline.conflicts = &["json-input-file", "json-input-stdin"];
    file.conflicts = &["json-input", "json-input-stdin"];
    stdin.conflicts = &["json-input", "json-input-file"];
    debug_assert!(JSON_INPUT.iter().all(|n| [inline.name, file.name, stdin.name].contains(n)));
    vec![inline, file, stdin]
}

/// 한 노드의 서술자.
struct Descriptor {
    command: Vec<&'static str>,
    flags: Vec<Flag>,
    /// `(이름, 필수)`. 순서가 위치 순서다.
    args: Vec<(&'static str, bool)>,
    children: &'static [&'static str],
}

fn session_flags() -> Vec<Flag> {
    vec![string("agent-dir"), flag("attach-only", Kind::Bool)]
}

fn descriptor(path: &[&'static str]) -> Descriptor {
    let mut flags = boundary_flags();
    if path.get(1) != Some(&"broker") {
        flags.extend(session_flags());
    }
    let session_arg = vec![("sessionId", true)];
    let mut args: Vec<(&'static str, bool)> = vec![];
    let mut children: &'static [&'static str] = &[];
    match path {
        // 원본 `node("sdk broker", …)`(249-289).
        ["sdk", "broker"] => children = &["run", "attest-spawn-anchors"],
        ["sdk", "broker", "run"] => {
            flags.push(string("agent-dir"));
        }
        ["sdk", "broker", "attest-spawn-anchors"] => {
            let mut evidence = string("evidence");
            evidence.required = true;
            evidence.multiple = true;
            flags.extend([evidence, flag("write", Kind::Bool), string("agent-dir")]);
        }
        // 원본 `node("sdk spawn", …)`(304-322): 마스터 세션 안에서만 쓸 수 있는 자식 세션 만들기.
        ["sdk", "spawn"] => {
            for name in ["cwd", "prompt"] {
                let mut f = string(name);
                f.required = true;
                flags.push(f);
            }
            flags.extend([string("model"), string("profile"), string("idempotency-key")]);
        }
        ["sdk", "session"] => children = &["list", "inspect", "send", "status", "tail", "close", "retire", "raw"],
        ["sdk", "session", "list"] => {
            let mut scope = string("scope");
            scope.options = &["repo", "cwd", "worktree", "all"];
            scope.default = Some("repo");
            flags.extend([string("repo"), scope]);
        }
        ["sdk", "session", "inspect"] => {
            args = session_arg;
            flags.push(string("repo"));
        }
        ["sdk", "session", "send"] => {
            args = session_arg;
            flags.push(string("repo"));
            flags.extend(json_input_flags());
            flags.extend([string("text"), string("op-ref"), flag("wait", Kind::Bool), positive("timeout-ms")]);
        }
        ["sdk", "session", "status"] => {
            args = vec![("sessionId", true), ("opRef", true)];
            flags.extend([string("repo"), positive("timeout-ms")]);
        }
        ["sdk", "session", "tail"] => {
            args = session_arg;
            flags.extend([
                string("repo"),
                string("cursor"),
                string("after-transcript-id"),
                flag("strict", Kind::Bool),
                flag("until-idle", Kind::Bool),
                flag("all-events", Kind::Bool),
                positive("timeout-ms"),
            ]);
        }
        ["sdk", "session", "close"] => {
            args = session_arg;
            flags.extend(json_input_flags());
            flags.extend([flag("if-idle", Kind::Bool), string("idempotency-key")]);
        }
        ["sdk", "session", "retire"] => {
            args = session_arg;
            flags.extend(json_input_flags());
            let mut key = string("idempotency-key");
            key.required = true;
            flags.push(key);
        }
        ["sdk", "session", "raw"] => children = &["control", "query", "global"],
        ["sdk", "session", "raw", "control"] => {
            args = session_arg;
            flags.extend(json_input_flags());
            let mut op = string("op");
            op.required = true;
            flags.extend([op, flag("confirm", Kind::Bool), string("idempotency-key"), positive("timeout-ms")]);
        }
        ["sdk", "session", "raw", "query"] => {
            args = session_arg;
            flags.push(string("repo"));
            flags.extend(json_input_flags());
            let mut query = string("query");
            query.required = true;
            flags.extend([query, string("cursor"), positive("timeout-ms")]);
        }
        ["sdk", "session", "raw", "global"] => {
            flags.extend(json_input_flags());
            let mut op = string("op");
            op.required = true;
            let mut limit = flag("limit", Kind::Int);
            limit.validation = Validation::SearchLimit;
            flags.extend([op, string("idempotency-key"), flag("page", Kind::Bool), limit, string("cursor")]);
        }
        _ => {}
    }
    Descriptor { command: path.to_vec(), flags, args, children }
}

fn valid_value(value: &str, flag: &Flag) -> bool {
    if !flag.options.is_empty() && !flag.options.contains(&value) {
        return false;
    }
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    if flag.kind == Kind::Int {
        let body = value.strip_prefix('-').unwrap_or(value);
        if !digits(body) || body.parse::<u64>().map_or(true, |n| n > 9_007_199_254_740_991) {
            return false;
        }
    }
    match flag.validation {
        Validation::Sha256 => value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        Validation::Positive => digits(value) && value.parse::<u64>().is_ok_and(|n| n > 0 && n <= 9_007_199_254_740_991),
        Validation::SearchLimit => digits(value) && value.parse::<u64>().is_ok_and(|n| (1..=100).contains(&n)),
        Validation::None => true,
    }
}

/// 스캔 결과. 사용법 오류에는 원본처럼 이름만 있는 이슈 목록이 있지만 출력에는 쓰이지 않아 `Usage`만 둔다.
pub enum Scan {
    /// 해석한 명령 경로가 `command`인 사용법 오류.
    Usage { command: Vec<&'static str>, json: bool },
    /// 도움말 요청(실행하지 않는다).
    Help,
    Operation(Operation),
}

/// 실행할 연산: 명령 경로, 위치 인자, 플래그 값.
pub struct Operation {
    pub command: Vec<&'static str>,
    pub args: HashMap<&'static str, String>,
    strings: HashMap<&'static str, String>,
    multi_strings: HashMap<&'static str, Vec<String>>,
    bools: HashSet<&'static str>,
    pub json: bool,
}

impl Operation {
    pub fn str(&self, name: &str) -> Option<&str> {
        self.strings.get(name).map(String::as_str)
    }

    pub fn multi(&self, name: &str) -> &[String] {
        self.multi_strings.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn has(&self, name: &str) -> bool {
        self.bools.contains(name)
    }
}

/// 원본 `scanPublicCommand("sdk", ["session", …])`. `argv`는 `session` 뒤의 토큰이다.
pub fn scan(argv: &[String]) -> Scan {
    scan_root(&["sdk", "session"], argv)
}

/// 원본 `scanPublicCommand("sdk", ["spawn", …])`. `argv`는 `spawn` 뒤의 토큰이다.
pub fn scan_spawn(argv: &[String]) -> Scan {
    scan_root(&["sdk", "spawn"], argv)
}

/// 원본 `scanPublicCommand("sdk", ["broker", …])`. `argv`는 `broker` 뒤의 토큰이다.
pub fn scan_broker(argv: &[String]) -> Scan {
    scan_root(&["sdk", "broker"], argv)
}

fn scan_root(root: &[&'static str], argv: &[String]) -> Scan {
    let mut desc = descriptor(root);
    let mut strings: HashMap<&'static str, String> = HashMap::new();
    let mut multi_strings: HashMap<&'static str, Vec<String>> = HashMap::new();
    let mut bools: HashSet<&'static str> = HashSet::new();
    let mut seen: Vec<&'static str> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut issues: Vec<&'static str> = Vec::new();
    let mut json = false;
    let mut help_requested = false;
    let mut ended = false;
    let mut path_closed = false;
    macro_rules! issue {
        ($code:expr) => {
            if !issues.contains(&$code) {
                issues.push($code)
            }
        };
    }
    let mut i = 0;
    while let Some(token_owned) = argv.get(i) {
        let token = token_owned.as_str();
        if !ended && token == "--" {
            ended = true;
            path_closed = true;
            i += 1;
            continue;
        }
        if !ended && token.starts_with('-') && token != "-" {
            let long = token.starts_with("--");
            let (names, inline_val): (Vec<String>, Option<String>) = if let Some(rest) = token.strip_prefix("--") {
                match rest.split_once('=') {
                    Some((name, val)) => (vec![name.to_string()], Some(val.to_string())),
                    None => (vec![rest.to_string()], None),
                }
            } else {
                let short_chars: Vec<String> = token.strip_prefix('-').unwrap_or("").chars().map(String::from).collect();
                (short_chars, None)
            };
            let mut short_index = 0;
            while let Some(raw) = names.get(short_index).cloned() {
                let found = if long {
                    desc.flags.iter().find(|f| f.name == raw).cloned()
                } else {
                    desc.flags.iter().find(|f| f.ch.is_some_and(|c| raw.starts_with(c))).cloned()
                };
                let Some(found) = found else {
                    issue!("unknown-flag");
                    short_index += 1;
                    continue;
                };
                let mut inline = long && inline_val.is_some();
                let mut value: Option<String> = if inline { inline_val.clone() } else { None };
                if found.kind != Kind::Bool {
                    if !long && short_index + 1 < names.len() {
                        inline = true;
                        value = names.get(short_index + 1..).map(|slice| slice.concat());
                        short_index = names.len();
                    }
                    if !inline && argv.get(i + 1).is_some_and(|next| next == "-" || !next.starts_with('-')) {
                        i += 1;
                        value = argv.get(i).cloned();
                    }
                }
                // consumeFlag
                if seen.contains(&found.name) && found.boundary {
                    issue!("duplicate-flag");
                }
                if !seen.contains(&found.name) {
                    seen.push(found.name);
                }
                if found.kind == Kind::Bool {
                    if inline {
                        issue!("invalid-value");
                    } else {
                        bools.insert(found.name);
                        if found.name == "json" {
                            json = true;
                        }
                        if found.name == "help" {
                            help_requested = true;
                        }
                    }
                } else {
                    match value {
                        None => issue!("missing-value"),
                        Some(v) => {
                            if !valid_value(&v, &found) {
                                issue!("invalid-value");
                            }
                            if found.multiple {
                                multi_strings.entry(found.name).or_default().push(v.clone());
                            }
                            strings.insert(found.name, v);
                        }
                    }
                }
                short_index += 1;
            }
            i += 1;
            continue;
        }
        if !path_closed && desc.children.contains(&token) {
            let child: &'static str = desc.children.iter().find(|c| **c == token).copied().unwrap_or_default();
            let mut path = desc.command.clone();
            path.push(child);
            desc = descriptor(&path);
            i += 1;
            continue;
        }
        path_closed = true;
        positionals.push(token.to_string());
        if !desc.children.is_empty() {
            issue!("unknown-path");
        }
        i += 1;
    }
    for f in &desc.flags {
        if !strings.contains_key(f.name)
            && !bools.contains(f.name)
            && let Some(default) = f.default
        {
            strings.insert(f.name, default.to_string());
        }
        if !help_requested && f.required && !seen.contains(&f.name) {
            issue!("missing-flag");
        }
        if !seen.contains(&f.name) {
            continue;
        }
        if f.requires.iter().any(|r| !seen.contains(r)) {
            issue!("requires");
        }
        if f.conflicts.iter().any(|c| seen.contains(c)) {
            issue!("conflict");
        }
    }
    let mut args = HashMap::new();
    for (index, (name, required)) in desc.args.iter().enumerate() {
        match positionals.get(index) {
            Some(value) => {
                args.insert(*name, value.clone());
            }
            None if !help_requested && *required => issue!("missing-argument"),
            None => {}
        }
    }
    if positionals.len() > desc.args.len() && !issues.contains(&"unknown-path") {
        issue!("unexpected-argument");
    }
    if !help_requested && !desc.children.is_empty() && positionals.is_empty() {
        issue!("unknown-path");
    }
    for name in &seen {
        if !desc.flags.iter().any(|f| f.name == *name) {
            issue!("unknown-flag");
        }
    }
    let command = desc.command.clone();
    if !issues.is_empty() {
        return Scan::Usage { command, json };
    }
    if help_requested {
        return Scan::Help;
    }
    Scan::Operation(Operation { command, args, strings, multi_strings, bools, json })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn op(args: &[&str]) -> Operation {
        match scan(&v(args)) {
            Scan::Operation(op) => op,
            Scan::Usage { command, .. } => panic!("usage {command:?}"),
            Scan::Help => panic!("help"),
        }
    }

    fn usage(args: &[&str]) -> Vec<&'static str> {
        match scan(&v(args)) {
            Scan::Usage { command, .. } => command,
            _ => panic!("usage가 아님"),
        }
    }

    #[test]
    fn list_defaults_scope_to_repo() {
        let o = op(&["list"]);
        assert_eq!(o.command, ["sdk", "session", "list"]);
        assert_eq!(o.str("scope"), Some("repo"));
        assert_eq!(op(&["list", "--scope=cwd", "--json"]).str("scope"), Some("cwd"));
        assert!(op(&["list", "--json"]).json);
    }

    #[test]
    fn raw_paths_and_required_flags() {
        let o = op(&["raw", "query", "abc", "--query", "session.metadata", "--timeout-ms", "50"]);
        assert_eq!(o.command, ["sdk", "session", "raw", "query"]);
        assert_eq!(o.args["sessionId"], "abc");
        assert_eq!(o.str("timeout-ms"), Some("50"));
        assert_eq!(usage(&["raw", "query", "abc"]), ["sdk", "session", "raw", "query"]);
        assert_eq!(usage(&["raw"]), ["sdk", "session", "raw"]);
        assert_eq!(usage(&[]), ["sdk", "session"]);
    }

    #[test]
    fn session_close_accepts_if_idle_and_idempotency_key() {
        let o = op(&["close", "sess-1", "--if-idle", "--idempotency-key", "k1", "--json"]);
        assert_eq!(o.command, ["sdk", "session", "close"]);
        assert_eq!(o.args["sessionId"], "sess-1");
        assert!(o.has("if-idle"));
        assert_eq!(o.str("idempotency-key"), Some("k1"));
        assert!(o.json);
        // sessionId is required; timeout-ms is not accepted on session close
        assert_eq!(usage(&["close", "--if-idle"]), ["sdk", "session", "close"]);
        assert_eq!(usage(&["close", "sess-1", "--timeout-ms", "5000"]), ["sdk", "session", "close"]);
    }

    #[test]
    fn broker_attest_spawn_anchors_collects_multiple_evidence_flags() {
        let Scan::Operation(o) = scan_broker(&v(&[
            "attest-spawn-anchors",
            "--evidence",
            "/a/sessions",
            "--evidence=/a/blobs",
            "--write",
            "--agent-dir",
            "/tmp/agent",
            "--json",
        ])) else {
            panic!("expected operation");
        };
        assert_eq!(o.command, ["sdk", "broker", "attest-spawn-anchors"]);
        assert_eq!(o.multi("evidence"), &["/a/sessions".to_string(), "/a/blobs".to_string()]);
        assert!(o.has("write"));
        assert_eq!(o.str("agent-dir"), Some("/tmp/agent"));
        assert!(o.json);
        // --evidence is required, and --attach-only is rejected on broker commands
        assert!(matches!(scan_broker(&v(&["attest-spawn-anchors", "--write"])), Scan::Usage { command, .. } if command == ["sdk", "broker", "attest-spawn-anchors"]));
        assert!(matches!(scan_broker(&v(&["run", "--attach-only"])), Scan::Usage { command, .. } if command == ["sdk", "broker", "run"]));
    }

    #[test]
    fn rejects_bad_values_conflicts_and_extra_arguments() {
        assert_eq!(usage(&["list", "--scope", "bogus"]), ["sdk", "session", "list"]);
        assert_eq!(usage(&["status", "abc"]), ["sdk", "session", "status"]);
        assert_eq!(usage(&["send", "s", "--text", "x", "--json-input", "{}", "--json-input-stdin"]), ["sdk", "session", "send"]);
        assert_eq!(usage(&["send", "s", "--timeout-ms", "0"]), ["sdk", "session", "send"]);
        assert_eq!(usage(&["inspect", "a", "b"]), ["sdk", "session", "inspect"]);
        assert_eq!(usage(&["inspect", "a", "--nope"]), ["sdk", "session", "inspect"]);
        assert_eq!(usage(&["raw", "global", "--op", "session.list", "--limit", "101"]), ["sdk", "session", "raw", "global"]);
        assert_eq!(usage(&["frobnicate"]), ["sdk", "session"]);
    }

    #[test]
    fn help_is_not_an_operation_and_skips_required_checks() {
        assert!(matches!(scan(&v(&["raw", "query", "--help"])), Scan::Help));
        assert!(matches!(scan(&v(&["-h"])), Scan::Help));
        // `--help-section`은 `--help` 없이는 쓸 수 없다.
        assert_eq!(usage(&["list", "--help-section", "usage"]), ["sdk", "session", "list"]);
    }

    #[test]
    fn flag_values_may_start_with_a_dash_only_when_inline() {
        // `--text -x`는 값이 없는 것으로 보고 `-x`를 알 수 없는 플래그로 센다.
        assert_eq!(usage(&["send", "s", "--text", "-x"]), ["sdk", "session", "send"]);
        assert_eq!(op(&["send", "s", "--text=-x"]).str("text"), Some("-x"));
        // `--` 뒤는 모두 위치 인자다.
        assert_eq!(op(&["inspect", "--", "-weird"]).args["sessionId"], "-weird");
    }
}
