//! 규칙(rule) 발견. 원본 `capability/rule.ts` + 제공자 `discovery/{builtin,agents,cursor,windsurf,cline}.ts`와
//! `sdk/session.ts`(2587~2610)의 분류.
//!
//! 제공자 우선순위(높은 쪽이 같은 이름의 낮은 쪽을 가린다): `native`(100) > `agents`(70) > `cursor`(50) > `windsurf`(50) > `cline`(40).
//! 같은 우선순위는 등록 순서(cursor가 먼저)다. Claude Code·Codex·Gemini는 규칙 제공자가 아니다(원본 `claude.ts`·`codex.ts`는 등록하지 않는다).
//!
//! 분류: TTSR 조건이 있으면 TTSR 규칙, 아니면 `alwaysApply`면 항상 적용, 아니면 설명이 있으면 rulebook. 설명도 없으면 어디에도 들지 않는다.
//!
//! 원본과 다른 점: `isolatedHome`(명시 홈) 발견 모드는 두지 않는다(일반 세션만).

use crate::capability::{LoadCtx, ancestor_dirs, dedupe_first_wins, glob_dir_files, is_non_empty_dir, read_contained_file, read_plain_file, read_project_file};
use gjc_tools::rules::{Rule, build_rule_from_markdown};
use std::path::{Path, PathBuf};

const NATIVE: &str = "native";
const AGENTS: &str = "agents";
const CURSOR: &str = "cursor";
const WINDSURF: &str = "windsurf";
const CLINE: &str = "cline";

/// 발견 결과: 가린 뒤 검증을 통과한 규칙(우선순위 순), 경고.
#[derive(Debug, Default)]
pub struct RuleDiscovery {
    pub rules: Vec<Rule>,
    pub warnings: Vec<String>,
}

/// 분류한 규칙들(원본 `discoverTtsrRules`의 반환).
#[derive(Debug, Default, Clone)]
pub struct RuleBuckets {
    /// TTSR 조건이 있는 규칙(스트림 감시용).
    pub ttsr: Vec<Rule>,
    /// 모델이 골라 읽는 규칙 목록(설명이 있는 것).
    pub rulebook: Vec<Rule>,
    /// 본문이 프롬프트에 그대로 들어가는 규칙.
    pub always_apply: Vec<Rule>,
}

impl RuleBuckets {
    /// 원본 `setActiveRules([...rulebookRules, ...alwaysApplyRules])`: `rule://`이 읽는 규칙.
    pub fn active(&self) -> Vec<Rule> {
        self.rulebook.iter().chain(self.always_apply.iter()).cloned().collect()
    }
}

/// 원본 `sdk/session.ts`의 분류. TTSR 규칙은 `manager.addRule`이 받아들인 것만이다(꺼짐·중복 이름·컴파일 가능한 조건 없음·닿을 수 없는 범위는 거절 → 일반 규칙으로 분류).
pub fn bucket_rules(rules: Vec<Rule>, manager: &mut crate::ttsr::TtsrManager) -> RuleBuckets {
    let mut buckets = RuleBuckets::default();
    for rule in rules {
        let has_ttsr_condition = rule.condition.as_ref().is_some_and(|c| !c.is_empty()) || rule.ast_condition.as_ref().is_some_and(|c| !c.is_empty());
        // 원본 `ttsrManager.addRule(rule)`은 `enabled === false`면 거절하고(그 규칙은 일반 규칙으로 떨어진다), 유효한 조건이 없어도 거절한다.
        if has_ttsr_condition && manager.add_rule(&rule) {
            buckets.ttsr.push(rule);
            continue;
        }
        if rule.always_apply {
            buckets.always_apply.push(rule);
            continue;
        }
        if rule.description.as_deref().is_some_and(|d| !d.is_empty()) {
            buckets.rulebook.push(rule);
        }
    }
    buckets
}

/// 시작 때 한 번: 규칙을 발견해 분류한다(원본 `discoverTtsrRules`). `no_rules`(`--no-rules`)면 규칙이 하나도 없다
/// (원본 `options.rules = []` → 발견 생략). 돌려주는 관리자는 TTSR 규칙을 이미 담고 있다.
pub fn load_buckets(paths: &crate::paths::Paths, settings: &crate::settings::Settings, cwd: &Path, no_rules: bool) -> (RuleBuckets, crate::ttsr::TtsrManager, Vec<String>) {
    let mut manager = crate::ttsr::TtsrManager::new(crate::ttsr::TtsrSettings::from_settings(settings));
    if no_rules {
        return (RuleBuckets::default(), manager, Vec::new());
    }
    let found = discover_rules(&LoadCtx::new(paths, cwd, Some(settings)));
    let buckets = bucket_rules(found.rules, &mut manager);
    (buckets, manager, found.warnings)
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn rule_from(path: &Path, content: &str, provider: &str, level: &str, rule_name: Option<&str>, strip: &[&str]) -> Rule {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    build_rule_from_markdown(&file_name(&abs), content, &abs.to_string_lossy(), provider, level, rule_name, strip)
}

/// 원본 `loadFilesFromDir`: 폴더의 `*.{확장자}`를 읽어 규칙으로 바꾼다. 읽기 실패는 경고.
/// 규칙 폴더 하나를 읽는 방법.
struct DirSpec<'a> {
    provider: &'a str,
    level: &'a str,
    extensions: &'a [&'a str],
    strip: &'a [&'a str],
    native_scope: bool,
}

fn load_rules_from_dir(ctx: &LoadCtx, dir: &Path, spec: &DirSpec, warnings: &mut Vec<String>) -> Vec<Rule> {
    let DirSpec { provider, level, extensions, strip, native_scope } = *spec;
    let mut out = Vec::new();
    for file in glob_dir_files(dir, extensions) {
        let content = if level == "project" && !native_scope { read_project_file(ctx, &file) } else { read_plain_file(&file) };
        match content {
            Some(content) => out.push(rule_from(&file, &content, provider, level, None, strip)),
            None => warnings.push(format!("Failed to read file: {}", file.display())),
        }
    }
    out
}

// ───────────────────────── native ─────────────────────────

fn native_rules(ctx: &LoadCtx, warnings: &mut Vec<String>) -> Vec<Rule> {
    let mut items = Vec::new();
    let project_dir = ctx.cwd.join(".gjc");
    let mut dirs: Vec<(PathBuf, &str)> = Vec::new();
    if is_non_empty_dir(&project_dir) {
        dirs.push((project_dir, "project"));
    }
    if is_non_empty_dir(&ctx.agent_dir) {
        dirs.push((ctx.agent_dir.clone(), "user"));
    }
    for (dir, level) in &dirs {
        // 사용자 범위는 `native` 스코프(격리 없음), 프로젝트 범위는 저장소 경계 안.
        items.extend(load_rules_from_dir(ctx, &dir.join("rules"), &DirSpec { provider: NATIVE, level, extensions: &["md", "mdc"], strip: &[".md", ".mdc"], native_scope: *level == "user" }, warnings));
    }
    // 최상위 `RULES.md`는 항상 적용되는 규칙이다. 사용자 것이 먼저 들어간다(같은 이름 `RULES`는 먼저 든 쪽이 이긴다).
    let user_file = ctx.agent_dir.join("RULES.md");
    if let Some(content) = read_contained_file(&ctx.agent_dir, &user_file).filter(|c| !c.is_empty()) {
        items.push(sticky(&user_file, &content, "user"));
    }
    let stop = ctx.builtin_stop_directory();
    let nearest = ancestor_dirs(&ctx.cwd, stop.as_deref()).into_iter().map(|(dir, _)| dir.join(".gjc")).find(|d| is_non_empty_dir(d));
    if let Some(dir) = nearest {
        let file = dir.join("RULES.md");
        if let Some(content) = read_project_file(ctx, &file).filter(|c| !c.is_empty()) {
            items.push(sticky(&file, &content, "project"));
        }
    }
    items
}

fn sticky(path: &Path, content: &str, level: &str) -> Rule {
    Rule { always_apply: true, ..rule_from(path, content, NATIVE, level, Some("RULES"), &[]) }
}

// ───────────────────────── agents (.agent/.agents) ─────────────────────────

/// 원본 `getProjectPathCandidates(ctx, "rules")`: 조상마다 `.agent/rules`, `.agents/rules`(홈 자체는 건너뛴다).
pub fn agents_project_candidates(ctx: &LoadCtx, segment: &str) -> Vec<(PathBuf, PathBuf)> {
    let stop = ctx.walk_stop_directory();
    let mut out = Vec::new();
    for dir in ctx.cwd.ancestors() {
        if dir != ctx.home {
            for base in [".agent", ".agents"] {
                out.push((dir.to_path_buf(), dir.join(base).join(segment)));
            }
        }
        if dir == stop {
            break;
        }
    }
    out
}

fn agents_rules(ctx: &LoadCtx, warnings: &mut Vec<String>) -> Vec<Rule> {
    let mut items = Vec::new();
    for (_, dir) in agents_project_candidates(ctx, "rules") {
        items.extend(load_rules_from_dir(ctx, &dir, &DirSpec { provider: AGENTS, level: "project", extensions: &["md", "mdc"], strip: &[".md", ".mdc"], native_scope: false }, warnings));
    }
    for base in [".agent", ".agents"] {
        items.extend(load_rules_from_dir(ctx, &ctx.home.join(base).join("rules"), &DirSpec { provider: AGENTS, level: "user", extensions: &["md", "mdc"], strip: &[".md", ".mdc"], native_scope: false }, warnings));
    }
    items
}

// ───────────────────────── cursor / windsurf / cline ─────────────────────────

fn cursor_rules(ctx: &LoadCtx, warnings: &mut Vec<String>) -> Vec<Rule> {
    let mut items = load_rules_from_dir(ctx, &ctx.home.join(".cursor").join("rules"), &DirSpec { provider: CURSOR, level: "user", extensions: &["mdc", "md"], strip: &[".mdc", ".md"], native_scope: false }, warnings);
    items.extend(load_rules_from_dir(ctx, &ctx.cwd.join(".cursor").join("rules"), &DirSpec { provider: CURSOR, level: "project", extensions: &["mdc", "md"], strip: &[".mdc", ".md"], native_scope: false }, warnings));
    items
}

fn windsurf_rules(ctx: &LoadCtx, warnings: &mut Vec<String>) -> Vec<Rule> {
    let mut items = Vec::new();
    let user = ctx.home.join(".codeium").join("windsurf").join("memories").join("global_rules.md");
    if let Some(content) = read_plain_file(&user).filter(|c| !c.is_empty()) {
        items.push(rule_from(&user, &content, WINDSURF, "user", Some("global_rules"), &[]));
    }
    items.extend(load_rules_from_dir(ctx, &ctx.cwd.join(".windsurf").join("rules"), &DirSpec { provider: WINDSURF, level: "project", extensions: &["md"], strip: &[".md"], native_scope: false }, warnings));
    items
}

fn cline_rules(ctx: &LoadCtx, warnings: &mut Vec<String>) -> Vec<Rule> {
    let stop = ctx.walk_stop_directory();
    let Some((found, is_dir)) = ctx.cwd.ancestors().find_map(|dir| {
        let candidate = dir.join(".clinerules");
        // Node의 `Dirent.isDirectory()`는 링크를 따르지 않는다.
        let kind = candidate.symlink_metadata().ok()?.file_type();
        Some((candidate, kind.is_dir()))
    }).filter(|(found, _)| {
        // 멈춤 디렉터리를 넘은 곳에서 찾은 것은 버린다(순회는 멈춤 디렉터리까지다).
        found.parent().is_some_and(|dir| dir.starts_with(&stop))
    }) else {
        return Vec::new();
    };
    if is_dir {
        return load_rules_from_dir(ctx, &found, &DirSpec { provider: CLINE, level: "project", extensions: &["md"], strip: &[".md"], native_scope: false }, warnings);
    }
    match read_project_file(ctx, &found) {
        Some(content) => vec![rule_from(&found, &content, CLINE, "project", Some("clinerules"), &[])],
        None => {
            warnings.push(format!("Failed to read .clinerules at {}", found.display()));
            Vec::new()
        }
    }
}

// ───────────────────────── 종합 ─────────────────────────

/// 원본 `loadCapability("rules")`: 제공자를 우선순위 순으로 모아 이름으로 중복을 없애고(먼저 든 쪽이 이김) 검증한다.
pub fn discover_rules(ctx: &LoadCtx) -> RuleDiscovery {
    let mut warnings = Vec::new();
    let mut all: Vec<Rule> = Vec::new();
    type Loader = fn(&LoadCtx, &mut Vec<String>) -> Vec<Rule>;
    let providers: [(&str, Loader); 5] = [(NATIVE, native_rules), (AGENTS, agents_rules), (CURSOR, cursor_rules), (WINDSURF, windsurf_rules), (CLINE, cline_rules)];
    for (id, load) in providers {
        if !ctx.provider_enabled(id) {
            continue;
        }
        all.extend(load(ctx, &mut warnings));
    }
    all.retain(|rule| !ctx.disabled_extensions.contains(&format!("rule:{}", rule.name)));
    let mut rules = dedupe_first_wins(all, |r| r.name.clone());
    rules.retain(|rule| {
        let invalid = if rule.name.is_empty() {
            Some("Missing rule name")
        } else if rule.path.is_empty() {
            Some("Missing rule path")
        } else if rule.content.is_empty() {
            Some("Rule must have content")
        } else {
            None
        };
        if let Some(error) = invalid {
            warnings.push(format!("Invalid item at {}: {error}", rule.path));
        }
        invalid.is_none()
    });
    RuleDiscovery { rules, warnings }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use std::fs;

    struct Fixture {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
        paths: Paths,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cwd = home.join("proj");
        let paths = Paths::with_agent_dir(home.join(".gjc").join("agent"));
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(paths.agent_dir()).unwrap();
        Fixture { home, cwd, paths, _tmp: tmp }
    }

    fn write(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn names(d: &RuleDiscovery) -> Vec<(String, String)> {
        d.rules.iter().map(|r| (r.name.clone(), r.provider.clone())).collect()
    }

    #[test]
    fn 프로젝트와_사용자_같은_이름은_프로젝트가_이긴다() {
        let f = fixture();
        write(&f.cwd.join(".gjc/rules/a.md"), "---\ndescription: p\n---\n프로젝트");
        write(&f.paths.agent_dir().join("rules/a.md"), "---\ndescription: u\n---\n사용자");
        write(&f.paths.agent_dir().join("rules/b.mdc"), "---\ndescription: b\n---\n비");
        let d = discover_rules(&LoadCtx::new(&f.paths, &f.cwd, None));
        assert_eq!(names(&d), [("a".into(), "native".into()), ("b".into(), "native".into())]);
        assert_eq!(d.rules[0].content, "프로젝트");
    }

    #[test]
    fn 제공자_우선순위는_native_agents_cursor_windsurf_cline() {
        let f = fixture();
        for dir in [".cursor/rules", ".windsurf/rules", ".agents/rules"] {
            write(&f.cwd.join(dir).join("same.md"), &format!("---\ndescription: {dir}\n---\n{dir}"));
        }
        write(&f.cwd.join(".clinerules"), "클라인 규칙");
        let d = discover_rules(&LoadCtx::new(&f.paths, &f.cwd, None));
        assert_eq!(names(&d), [("same".into(), "agents".into()), ("clinerules".into(), "cline".into())]);
        write(&f.cwd.join(".gjc/rules/same.md"), "---\ndescription: n\n---\nn");
        let d = discover_rules(&LoadCtx::new(&f.paths, &f.cwd, None));
        assert_eq!(d.rules[0].provider, "native");
    }

    #[test]
    fn rules_md는_항상_적용이고_사용자_것이_프로젝트_것을_가린다() {
        let f = fixture();
        write(&f.cwd.join(".gjc/RULES.md"), "프로젝트 RULES");
        write(&f.paths.agent_dir().join("RULES.md"), "사용자 RULES");
        let d = discover_rules(&LoadCtx::new(&f.paths, &f.cwd, None));
        assert_eq!(d.rules.len(), 1);
        assert!(d.rules[0].always_apply && d.rules[0].name == "RULES" && d.rules[0].content == "사용자 RULES");
    }

    #[test]
    fn 본문이_비면_검증에서_빠지고_낮은_제공자도_되살아나지_않는다() {
        let f = fixture();
        write(&f.cwd.join(".gjc/rules/e.md"), "---\ndescription: x\n---\n");
        write(&f.cwd.join(".cursor/rules/e.md"), "---\ndescription: y\n---\n살아있나");
        let d = discover_rules(&LoadCtx::new(&f.paths, &f.cwd, None));
        assert!(d.rules.is_empty());
        assert!(d.warnings.iter().any(|w| w.ends_with("Rule must have content")));
    }

    #[test]
    fn 분류는_ttsr_always_rulebook_순이고_설명_없는_규칙은_버린다() {
        let mk = |fm: &str| build_rule_from_markdown("r.md", &format!("---\n{fm}\n---\n본문"), "/r.md", "native", "project", None, &[".md"]);
        let rules = vec![mk("condition: foo\nalwaysApply: true"), mk("alwaysApply: true"), mk("description: d"), mk("globs: x")];
        let mut on = crate::ttsr::TtsrManager::new(Default::default());
        let b = bucket_rules(rules.clone(), &mut on);
        assert!(on.has_rules());
        assert_eq!((b.ttsr.len(), b.always_apply.len(), b.rulebook.len()), (1, 1, 1));
        assert_eq!(b.active().len(), 2);
        let mut off_mgr = crate::ttsr::TtsrManager::new(crate::ttsr::TtsrSettings { enabled: false, ..Default::default() });
        let off = bucket_rules(rules, &mut off_mgr);
        assert_eq!((off.ttsr.len(), off.always_apply.len(), off.rulebook.len()), (0, 2, 1));
    }

    #[test]
    fn 설정으로_끈_제공자와_확장은_빠진다() {
        let f = fixture();
        write(&f.cwd.join(".cursor/rules/c.md"), "---\ndescription: c\n---\nc");
        write(&f.cwd.join(".gjc/rules/n.md"), "---\ndescription: n\n---\nn");
        let mut ctx = LoadCtx::new(&f.paths, &f.cwd, None);
        ctx.disabled_providers.insert("cursor".into());
        ctx.disabled_extensions.insert("rule:n".into());
        assert!(discover_rules(&ctx).rules.is_empty());
    }

    #[test]
    fn 숨김_규칙_파일과_저장소_밖_링크는_읽지_않는다() {
        let f = fixture();
        fs::create_dir_all(f.cwd.join(".git")).unwrap();
        write(&f.cwd.join(".gjc/rules/.hidden.md"), "---\ndescription: h\n---\nh");
        write(&f.home.join("outside.md"), "---\ndescription: o\n---\no");
        fs::create_dir_all(f.cwd.join(".gjc/rules")).unwrap();
        std::os::unix::fs::symlink(f.home.join("outside.md"), f.cwd.join(".gjc/rules/link.md")).unwrap();
        let d = discover_rules(&LoadCtx::new(&f.paths, &f.cwd, None));
        assert!(d.rules.is_empty());
        assert!(d.warnings.iter().any(|w| w.starts_with("Failed to read file:")));
    }
}
