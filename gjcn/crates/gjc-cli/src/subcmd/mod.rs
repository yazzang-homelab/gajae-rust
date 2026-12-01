//! 서브커맨드 공통 틀. 원본 `@gajae-code/utils/cli`(packages/utils/src/cli.ts)의 `Command`·`Flags`·`Args`·`renderCommandHelp`·`run()`과
//! `coding-agent/src/cli-main.ts`의 명령 가르기(`isSubcommand`·`routeModelsAlias`)를 옮겼다.
//!
//! - 인자 파싱은 `node:util.parseArgs`(Bun 구현)를 그대로 따른다: 짧은 묶음(`-jx`)·`-p값`·`--이름=값`·`--`·문자열 플래그 뒤의 대시 값 거절,
//!   오류 문구까지 실측과 같다(`parse_args`).
//! - 도움말은 `renderCommandHelp`와 같은 바이트(`render_command_help`). 사용 줄의 실행 파일 이름은 이 실행 파일의 `APP_NAME`이다.
//! - 파싱 오류는 stderr에 `메시지\n\n`, stdout에 도움말, 종료 코드 2(원본 `run()`의 `CliParseError` 분기).
//!
//! 명령마다 파일 하나(`config.rs`·`skills.rs`·…)이고, 여기에 등록된 것만 가로챈다. 등록되지 않은 원본 명령은 지금처럼 프롬프트로 간다.

use std::collections::HashMap;
use std::io::Write;

pub(crate) mod accounts;
pub mod chalk;
mod completion;
pub(crate) mod config;
mod doctor;
mod doctor_args;
mod doctor_checks;
mod doctor_core;
mod doctor_report;
mod gc;
mod gc_disk;
mod gc_empty;
mod gc_index;
mod gc_stores;
mod local_provider;
mod mcp;
mod coordinator;
mod mcp_serve;
mod mcp_serve_sdk;
pub(crate) mod mcp_store;
mod model_presets;
pub(crate) use gjc_session::tmux::{owner, owner_gen, owner_plan};
mod quick_lane;
mod read;
mod session;
pub(crate) use gjc_session::tmux::{session_create, session_ops};
mod skills;
mod stats;
mod stats_db;
mod stats_metrics;
mod stats_parse;
pub(crate) use gjc_session::tmux;
mod update;
mod web_search;
mod contribution_prep;
mod migrate;
mod setup;
mod notify;
pub use notify::daemon_internal_fast_path as notify_daemon_internal;
pub mod workflow_help;

/// 플래그 종류(`Flags.string/boolean/integer`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Str,
    Bool,
    Int,
}

/// `Flags.*()` 서술자.
#[derive(Clone, Debug)]
pub struct FlagDef {
    pub name: &'static str,
    pub kind: Kind,
    pub description: &'static str,
    pub char: Option<char>,
    pub default: Option<&'static str>,
    pub multiple: bool,
    pub options: Option<&'static [&'static str]>,
    pub required: bool,
    pub optional_value: bool,
}

impl FlagDef {
    pub const fn new(name: &'static str, kind: Kind, description: &'static str) -> FlagDef {
        FlagDef { name, kind, description, char: None, default: None, multiple: false, options: None, required: false, optional_value: false }
    }
    pub const fn boolean(name: &'static str, description: &'static str) -> FlagDef {
        FlagDef::new(name, Kind::Bool, description)
    }
    pub const fn string(name: &'static str, description: &'static str) -> FlagDef {
        FlagDef::new(name, Kind::Str, description)
    }
    pub const fn integer(name: &'static str, description: &'static str) -> FlagDef {
        FlagDef::new(name, Kind::Int, description)
    }
    pub const fn char(mut self, c: char) -> FlagDef {
        self.char = Some(c);
        self
    }
    pub const fn default(mut self, v: &'static str) -> FlagDef {
        self.default = Some(v);
        self
    }
    pub const fn multiple(mut self) -> FlagDef {
        self.multiple = true;
        self
    }
    pub const fn options(mut self, o: &'static [&'static str]) -> FlagDef {
        self.options = Some(o);
        self
    }
    /// `optionalValue: true`(`--resume[=<value>]`). 도움말 표기만 바꾼다.
    pub const fn optional_value(mut self) -> FlagDef {
        self.optional_value = true;
        self
    }
}

/// `Args.string()` 서술자.
#[derive(Clone, Debug)]
pub struct ArgDef {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
    pub multiple: bool,
    pub options: Option<&'static [&'static str]>,
}

impl ArgDef {
    pub const fn new(name: &'static str, description: &'static str) -> ArgDef {
        ArgDef { name, description, required: false, multiple: false, options: None }
    }
    pub const fn required(mut self) -> ArgDef {
        self.required = true;
        self
    }
    pub const fn multiple(mut self) -> ArgDef {
        self.multiple = true;
        self
    }
    pub const fn options(mut self, o: &'static [&'static str]) -> ArgDef {
        self.options = Some(o);
        self
    }
}

/// 명령 클래스의 정적 멤버.
pub struct CommandDef {
    pub name: &'static str,
    pub description: &'static str,
    pub args: Vec<ArgDef>,
    pub flags: Vec<FlagDef>,
    pub examples: Vec<&'static str>,
    /// `static strict = false`이면 `false`.
    pub strict: bool,
    /// `static delegateHelp = true`: `--help`도 명령이 직접 받는다.
    pub delegate_help: bool,
}

impl CommandDef {
    pub fn new(name: &'static str, description: &'static str) -> CommandDef {
        CommandDef { name, description, args: Vec::new(), flags: Vec::new(), examples: Vec::new(), strict: true, delegate_help: false }
    }
}

/// 파싱된 플래그 값.
#[derive(Clone, Debug, PartialEq)]
pub enum FlagVal {
    Bool(bool),
    Str(String),
    Strs(Vec<String>),
    Int(i64),
}

/// `this.parse()`의 결과.
#[derive(Debug, Default)]
pub struct Parsed {
    pub flags: HashMap<&'static str, FlagVal>,
    pub args: HashMap<&'static str, Vec<String>>,
}

impl Parsed {
    pub fn flag_bool(&self, name: &str) -> Option<bool> {
        match self.flags.get(name) {
            Some(FlagVal::Bool(b)) => Some(*b),
            _ => None,
        }
    }
    pub fn flag_str(&self, name: &str) -> Option<&str> {
        match self.flags.get(name) {
            Some(FlagVal::Str(s)) => Some(s),
            _ => None,
        }
    }
    pub fn flag_int(&self, name: &str) -> Option<i64> {
        match self.flags.get(name) {
            Some(FlagVal::Int(i)) => Some(*i),
            _ => None,
        }
    }
    /// 단일 인자(`multiple` 아님).
    pub fn arg(&self, name: &str) -> Option<&str> {
        self.args.get(name).and_then(|v| v.first()).map(String::as_str)
    }
    /// `multiple` 인자.
    pub fn arg_all(&self, name: &str) -> Option<&Vec<String>> {
        self.args.get(name)
    }
}

/// 원본 `CliParseError`.
#[derive(Debug)]
pub struct CliParseError(pub String);

/// 원시 옵션 값(`parseArgs`의 `values`): 문자열이거나 `true`.
#[derive(Clone, Debug)]
enum Raw {
    Str(String),
    True,
}

impl Raw {
    fn truthy(&self) -> bool {
        match self {
            Raw::True => true,
            Raw::Str(s) => !s.is_empty(),
        }
    }
}

enum RawSlot {
    One(Raw),
    Many(Vec<Raw>),
}

struct Token {
    name: String,
    raw_name: String,
    value: Option<String>,
    inline: bool,
}

fn long_for_short(flags: &[FlagDef], c: char) -> String {
    flags.iter().find(|f| f.char == Some(c)).map(|f| f.name.to_string()).unwrap_or_else(|| c.to_string())
}

fn kind_of(flags: &[FlagDef], name: &str) -> Option<Kind> {
    flags.iter().find(|f| f.name == name).map(|f| if f.kind == Kind::Bool { Kind::Bool } else { Kind::Str })
}

/// `node:util.parseArgs`(Bun) 포트. `strict`면 옵션 사용 오류를 `CliParseError`로 던진다. 값은 `(옵션 값, 위치 인자)`.
fn node_parse_args(argv: &[String], flags: &[FlagDef], strict: bool) -> Result<(HashMap<String, RawSlot>, Vec<String>), CliParseError> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    // (인자, 짧은 묶음에서 풀린 것인가). 풀린 옵션의 rawName은 대시 없는 글자다(Bun 실측: `Unknown option 'j'`).
    let mut remaining: std::collections::VecDeque<(String, bool)> = argv.iter().map(|a| (a.clone(), false)).collect();
    while let Some((arg, expanded)) = remaining.pop_front() {
        let chars: Vec<char> = arg.chars().collect();
        let next = remaining.front().map(|(a, _)| a.clone());
        let raw_of = |name: &str| if expanded { name.trim_start_matches('-').to_string() } else { name.to_string() };
        if arg == "--" && !expanded {
            positionals.extend(remaining.drain(..).map(|(a, _)| a));
            break;
        }
        if chars.len() == 2 && chars[0] == '-' && chars[1] != '-' {
            let name = long_for_short(flags, chars[1]);
            let mut value = None;
            if kind_of(flags, &name) == Some(Kind::Str) && next.is_some() {
                value = remaining.pop_front().map(|(a, _)| a);
            }
            tokens.push(Token { name, raw_name: raw_of(&arg), value, inline: false });
            continue;
        }
        if chars.len() > 2 && chars[0] == '-' && chars[1] != '-' {
            let name = long_for_short(flags, chars[1]);
            if kind_of(flags, &name) == Some(Kind::Str) {
                // `-p값`
                tokens.push(Token { name, raw_name: format!("-{}", chars[1]), value: Some(chars[2..].iter().collect()), inline: true });
                continue;
            }
            // `-abc` → `-a -b -c`
            for c in chars[1..].iter().rev() {
                remaining.push_front((format!("-{c}"), true));
            }
            continue;
        }
        if arg.starts_with("--") && !arg.contains('=') {
            let name = arg[2..].to_string();
            let mut value = None;
            if kind_of(flags, &name) == Some(Kind::Str) && next.is_some() {
                value = remaining.pop_front().map(|(a, _)| a);
            }
            tokens.push(Token { name, raw_name: arg.clone(), value, inline: false });
            continue;
        }
        if arg.starts_with("--") {
            let eq = arg.find('=').unwrap_or(0);
            tokens.push(Token { name: arg[2..eq].to_string(), raw_name: arg[..eq].to_string(), value: Some(arg[eq + 1..].to_string()), inline: true });
            continue;
        }
        positionals.push(arg);
    }
    let mut values: HashMap<String, RawSlot> = HashMap::new();
    for token in &tokens {
        let def = flags.iter().find(|f| f.name == token.name);
        if strict {
            let Some(def) = def else {
                return Err(CliParseError(format!(
                    "Unknown option '{}'. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- {}",
                    token.raw_name,
                    serde_json::to_string(&token.raw_name).unwrap_or_default()
                )));
            };
            let short_and_long = match def.char {
                Some(c) => format!("-{c}, --{}", def.name),
                None => format!("--{}", def.name),
            };
            if def.kind != Kind::Bool && token.value.is_none() {
                return Err(CliParseError(format!("Option '{short_and_long} <value>' argument missing")));
            }
            if def.kind == Kind::Bool && token.value.is_some() {
                return Err(CliParseError(format!("Option '{short_and_long}' does not take an argument")));
            }
            // 문자열 옵션 값이 옵션처럼 보이면(`--source --json`) 모호하다고 거절한다.
            if !token.inline && token.value.as_ref().is_some_and(|v| v.chars().count() > 1 && v.starts_with('-')) {
                let example = if token.raw_name.starts_with("--") { format!("'{}=-XYZ'", token.raw_name) } else { format!("'--{}=-XYZ' or '{}-XYZ'", token.name, token.raw_name) };
                return Err(CliParseError(format!(
                    "Option '{0}' argument is ambiguous.\nDid you forget to specify the option argument for '{0}'?\nTo specify an option argument starting with a dash use {1}.",
                    token.raw_name, example
                )));
            }
        }
        if token.name == "__proto__" {
            continue;
        }
        let raw = match &token.value {
            Some(v) => Raw::Str(v.clone()),
            None => Raw::True,
        };
        let multiple = def.is_some_and(|d| d.multiple);
        if multiple {
            match values.entry(token.name.clone()).or_insert_with(|| RawSlot::Many(Vec::new())) {
                RawSlot::Many(items) => items.push(raw),
                slot @ RawSlot::One(_) => *slot = RawSlot::Many(vec![raw]),
            }
        } else {
            values.insert(token.name.clone(), RawSlot::One(raw));
        }
    }
    Ok((values, positionals))
}

/// `Command.parse(Cmd)`.
pub fn parse(def: &CommandDef, argv: &[String]) -> Result<Parsed, CliParseError> {
    let (raw_values, positionals) = node_parse_args(argv, &def.flags, def.strict)?;
    let mut parsed = Parsed::default();
    for f in &def.flags {
        let raw = raw_values.get(f.name);
        let one = match raw {
            Some(RawSlot::One(r)) => Some(r),
            _ => None,
        };
        match f.kind {
            Kind::Int => {
                match one {
                    Some(Raw::Str(s)) => {
                        let ok = !s.is_empty() && s.strip_prefix('-').unwrap_or(s).chars().all(|c| c.is_ascii_digit()) && s.strip_prefix('-').unwrap_or(s).chars().next().is_some();
                        let n = if ok { s.parse::<i64>().ok().filter(|n| n.unsigned_abs() <= 9_007_199_254_740_991) } else { None };
                        match n {
                            Some(n) => {
                                parsed.flags.insert(f.name, FlagVal::Int(n));
                            }
                            None => return Err(CliParseError(format!("Expected integer for --{}, got \"{}\"", f.name, s))),
                        }
                    }
                    _ => {
                        if let Some(d) = f.default.and_then(|d| d.parse::<i64>().ok()) {
                            parsed.flags.insert(f.name, FlagVal::Int(d));
                        }
                    }
                }
            }
            Kind::Bool => {
                let value = match (raw, one) {
                    (Some(RawSlot::Many(items)), _) => Some(items.last().is_some_and(Raw::truthy)),
                    (_, Some(r)) => Some(r.truthy()),
                    _ => f.default.map(|d| d == "true"),
                };
                if let Some(v) = value {
                    parsed.flags.insert(f.name, FlagVal::Bool(v));
                }
            }
            Kind::Str => {
                let val = match (raw, one) {
                    (Some(RawSlot::Many(items)), _) => {
                        Some(FlagVal::Strs(items.iter().filter_map(|r| if let Raw::Str(s) = r { Some(s.clone()) } else { None }).collect()))
                    }
                    (_, Some(Raw::Str(s))) => Some(FlagVal::Str(s.clone())),
                    _ => f.default.map(|d| FlagVal::Str(d.to_string())),
                };
                if let (Some(FlagVal::Str(v)), Some(options)) = (&val, f.options)
                    && !options.contains(&v.as_str())
                {
                    return Err(CliParseError(format!("Expected --{} to be one of: {}; got \"{}\"", f.name, options.join(", "), v)));
                }
                if let Some(v) = val {
                    parsed.flags.insert(f.name, v);
                }
            }
        }
        if f.required && !parsed.flags.contains_key(f.name) {
            return Err(CliParseError(format!("Missing required flag: --{}", f.name)));
        }
    }
    let mut pos_idx = 0usize;
    for a in &def.args {
        let val: Vec<String> = if a.multiple {
            let rest = positionals[pos_idx.min(positionals.len())..].to_vec();
            pos_idx = positionals.len();
            rest
        } else {
            let v = positionals.get(pos_idx).cloned().into_iter().collect();
            pos_idx += 1;
            v
        };
        if a.required && val.is_empty() {
            return Err(CliParseError(format!("Missing required argument: {}", a.name)));
        }
        if let (Some(first), Some(options), false) = (val.first(), a.options, a.multiple)
            && !options.contains(&first.as_str())
        {
            return Err(CliParseError(format!("Expected {} to be one of: {}; got \"{}\"", a.name, options.join(", "), first)));
        }
        if !val.is_empty() {
            parsed.args.insert(a.name, val);
        }
    }
    if def.strict && pos_idx < positionals.len() {
        let unexpected = &positionals[pos_idx..];
        let rendered = unexpected.iter().map(|v| serde_json::to_string(v).unwrap_or_default()).collect::<Vec<_>>().join(", ");
        return Err(CliParseError(format!("Unexpected argument{}: {}", if unexpected.len() == 1 { "" } else { "s" }, rendered)));
    }
    Ok(parsed)
}

/// `renderCommandBody`: ARGUMENTS·FLAGS·EXAMPLES 구획(루트 도움말도 쓴다).
pub fn render_command_body(lines: &mut Vec<String>, def: &CommandDef) {
    if !def.args.is_empty() {
        lines.push("ARGUMENTS".to_string());
        let max_len = def.args.iter().map(|a| a.name.chars().count()).max().unwrap_or(0);
        for a in &def.args {
            let mut parts = vec![format!("{:<width$}", a.name.to_uppercase(), width = max_len + 2)];
            if !a.description.is_empty() {
                parts.push(a.description.to_string());
            }
            if let Some(o) = a.options {
                parts.push(format!("({})", o.join("|")));
            }
            lines.push(format!("  {}", parts.join(" ")));
        }
        lines.push(String::new());
    }
    if !def.flags.is_empty() {
        lines.push("FLAGS".to_string());
        let formatted: Vec<(String, &str)> = def
            .flags
            .iter()
            .map(|f| {
                let char_part = match f.char {
                    Some(c) => format!("-{c}, "),
                    None => "    ".to_string(),
                };
                let type_part = match f.kind {
                    Kind::Bool => "",
                    Kind::Int => "=<int>",
                    Kind::Str if f.optional_value => "[=<value>]",
                    Kind::Str => "=<value>",
                };
                (format!("  {char_part}--{}{type_part}", f.name), f.description)
            })
            .collect();
        let max_left = formatted.iter().map(|(l, _)| l.chars().count()).max().unwrap_or(0);
        for (left, right) in formatted {
            lines.push(format!("{left:<width$}{right}", width = max_left + 2));
        }
        lines.push(String::new());
    }
    if !def.examples.is_empty() {
        lines.push("EXAMPLES".to_string());
        for ex in &def.examples {
            for line in ex.split('\n') {
                lines.push(format!("  {line}"));
            }
        }
        lines.push(String::new());
    }
}

/// `renderCommandHelp(bin, id, Cmd)`의 stdout 문자열.
pub fn render_command_help(bin: &str, id: &str, def: &CommandDef) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !def.description.is_empty() {
        lines.push(format!("{}\n", def.description));
    }
    lines.push("USAGE".to_string());
    let arg_str = if def.args.is_empty() { String::new() } else { format!(" {}", def.args.iter().map(|a| format!("[{}]", a.name.to_uppercase())).collect::<Vec<_>>().join(" ")) };
    lines.push(format!("  $ {bin} {id}{arg_str}{}\n", if def.flags.is_empty() { "" } else { " [FLAGS]" }));
    render_command_body(&mut lines, def);
    lines.join("\n")
}

/// 명령 한 번의 입출력과 종료 코드. 끝에 한꺼번에 내보낸다(원본의 `process.stdout.write`·`process.exitCode`).
#[derive(Default)]
pub struct Io {
    pub out: String,
    pub err: String,
    pub code: u8,
}

impl Io {
    pub fn print(&mut self, text: &str) {
        self.out.push_str(text);
    }
    pub fn println(&mut self, text: &str) {
        self.out.push_str(text);
        self.out.push('\n');
    }
    pub fn eprintln(&mut self, text: &str) {
        self.err.push_str(text);
        self.err.push('\n');
    }
    pub fn eprint(&mut self, text: &str) {
        self.err.push_str(text);
    }
}

/// 명령 하나의 등록 정보.
struct Entry {
    name: &'static str,
    def: fn() -> CommandDef,
    /// `parse` 성공 뒤 실행. 인자 없는 `Err`는 쓰지 않는다: 실패는 `io.code`로 표현한다.
    run: fn(&CommandDef, &[String], &mut Io) -> Result<(), CliParseError>,
}

fn entries() -> Vec<Entry> {
    vec![
        Entry { name: "accounts", def: accounts::def, run: accounts::run },
        Entry { name: "config", def: config::def, run: config::run },
        Entry { name: "skills", def: skills::def, run: skills::run },
        Entry { name: "session", def: session::def, run: session::run },
        Entry { name: "gc", def: gc::def, run: gc::run },
        Entry { name: "completion", def: completion::def, run: completion::run },
        Entry { name: "read", def: read::def, run: read::run },
        Entry { name: "stats", def: stats::def, run: stats::run },
        Entry { name: "quick-lane", def: quick_lane::def, run: quick_lane::run },
        Entry { name: "model-presets", def: model_presets::def, run: model_presets::run },
        Entry { name: "local-provider", def: local_provider::def, run: local_provider::run },
        // 원본 `static aliases = ["q"]`: 도움말의 사용 줄은 본 이름(`web-search`)이다.
        // 원본 `aliases: ["contribution-prep"]`(`cli-main.ts` 66).
        Entry { name: "contribute-pr", def: contribution_prep::def, run: contribution_prep::run },
        Entry { name: "contribution-prep", def: contribution_prep::def, run: contribution_prep::run },
        Entry { name: "migrate", def: migrate::def, run: migrate::run },
        Entry { name: "web-search", def: web_search::def, run: web_search::run },
        Entry { name: "q", def: web_search::def, run: web_search::run },
        Entry { name: "mcp", def: mcp::def, run: mcp::run },
        Entry { name: "mcp-serve", def: mcp_serve::def, run: mcp_serve::run },
        Entry { name: "coordinator", def: coordinator::def, run: coordinator::run },
        Entry { name: "doctor", def: doctor::def, run: doctor::run },
        Entry { name: "update", def: update::def, run: update::run },
        Entry { name: "setup", def: setup::def, run: setup::run },
        Entry { name: "notify", def: notify::def, run: notify::run },
    ]
}

/// 원본 `routeModelsAlias`·`normalizeResumeAlias`: 서브커맨드 가르기 전에 인자를 바꾼다. `models presets`는 이 구현에 없다(바꾸지 않는다).
pub fn route_models(argv: &[String]) -> Vec<String> {
    if argv.first().map(String::as_str) != Some("models") {
        return argv.to_vec();
    }
    let rest = &argv[1..];
    if rest.first().map(String::as_str) == Some("presets") {
        return argv.to_vec();
    }
    let mut routed = vec!["--list-models".to_string()];
    if rest.is_empty() {
        return routed;
    }
    // 검색어뿐이면 하나의 퍼지 패턴으로 잇는다.
    if rest.iter().all(|t| !t.starts_with('-') && !t.starts_with('@')) {
        routed.push(rest.join(" "));
        return routed;
    }
    routed.extend(rest.iter().cloned());
    routed
}

fn emit(io: Io) -> u8 {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(io.out.as_bytes());
    let _ = stdout.flush();
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(io.err.as_bytes());
    let _ = stderr.flush();
    io.code
}

/// `argv[0]`이 등록된 서브커맨드이면 실행하고 종료 코드를 돌려준다. 아니면 `None`(루트 플래그 파서로 간다).
/// 원본 `isSubcommand`: 대시·`@`로 시작하지 않고 명령 이름과 같을 때만 명령이다(`gjc "config를 고쳐"`는 프롬프트).
pub fn dispatch(argv: &[String], bin: &str) -> Option<u8> {
    // 원본 `routeLegacyRootArgv`(`cli-main.ts` 374-377): `coordinator-mcp …`는 `mcp-serve coordinator …`다.
    if argv.first().map(String::as_str) == Some("coordinator-mcp") {
        let routed: Vec<String> = ["mcp-serve", "coordinator"].iter().map(|s| s.to_string()).chain(argv[1..].iter().cloned()).collect();
        return dispatch(&routed, bin);
    }
    let first = argv.first()?;
    if first.starts_with('-') || first.starts_with('@') {
        return None;
    }
    let entry = entries().into_iter().find(|e| e.name == first.as_str())?;
    let def = (entry.def)();
    let command_argv = &argv[1..];
    let mut io = Io::default();
    // 명령별 도움말(`--` 앞의 --help/-h).
    let helped = command_argv.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--help" || a == "-h");
    if helped && !def.delegate_help {
        io.print(&render_command_help(bin, def.name, &def));
        return Some(emit(io));
    }
    match (entry.run)(&def, command_argv, &mut io) {
        Ok(()) => {}
        Err(CliParseError(message)) => {
            io.err.push_str(&format!("{message}\n\n"));
            io.print(&render_command_help(bin, def.name, &def));
            io.code = 2;
        }
    }
    Some(emit(io))
}

#[cfg(test)]
mod tests;
