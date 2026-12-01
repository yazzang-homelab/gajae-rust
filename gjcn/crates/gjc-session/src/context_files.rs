//! 컨텍스트 파일(AGENTS.md 등) 발견. 원본 `capability/context-file.ts` + 제공자 `discovery/{builtin,agents,gemini,github,opencode,agents-md}.ts`
//! + `system-prompt.ts`의 `loadProjectContextFilesResult`.
//!
//! 제공자(우선순위): native 100 → agents 70 → gemini 60 → opencode 55(사용자 범위뿐) → github 30 → agents-md 10.
//! 항목 키는 `user` 또는 `project:<max(0,깊이)>`이고 먼저 온(우선순위 높은) 항목이 같은 키의 나머지를 가린다.
//! 최종 목록에는 사용자 파일 중 native 것만 들어가며(외부 제공자의 사용자 파일은 가리기만 한다), 프로젝트 파일은 깊이 내림차순이다.
//! CLAUDE.md는 0.20.0에서 어떤 제공자도 읽지 않는다.

use crate::capability::{LoadCtx, ancestor_dirs, calculate_depth, dedupe_first_wins, is_non_empty_dir, read_contained_file, read_project_file};
use crate::prompt::ContextFile;
use std::path::PathBuf;

const MAX_ANCESTOR_DIRECTORIES: usize = 32;
pub(crate) const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_AGGREGATE_BYTES: usize = 256 * 1024;
const DIRECTORY_LIMIT_WARNING: &str = "AGENTS.md discovery stopped after scanning 32 ancestor directories.";
pub(crate) const FILE_LIMIT_WARNING: &str = "Skipped one or more AGENTS.md files that exceed the 64 KiB limit.";
const AGGREGATE_LIMIT_WARNING: &str = "Skipped one or more AGENTS.md files that exceed the 256 KiB aggregate limit.";

/// 제공자가 돌려주는 항목(원본 `ContextFile`).
struct Item {
    path: PathBuf,
    content: String,
    user: bool,
    depth: Option<i64>,
    provider: &'static str,
}

impl Item {
    fn key(&self) -> String {
        if self.user { "user".into() } else { format!("project:{}", self.depth.unwrap_or(0).max(0)) }
    }
}

fn non_empty(content: Option<String>) -> Option<String> {
    content.filter(|c| !c.is_empty())
}

/// native(100): 사용자 `<agentDir>/AGENTS.md`와 가장 가까운 비어 있지 않은 `.gjc`의 AGENTS.md.
fn load_native(ctx: &LoadCtx, items: &mut Vec<Item>) {
    let user_path = ctx.agent_dir.join("AGENTS.md");
    if let Some(content) = non_empty(read_contained_file(&ctx.agent_dir, &user_path)) {
        items.push(Item { path: user_path, content, user: true, depth: None, provider: "native" });
    }
    let stop = ctx.builtin_stop_directory();
    for (dir, depth) in ancestor_dirs(&ctx.cwd, stop.as_deref()) {
        let config = dir.join(".gjc");
        if !is_non_empty_dir(&config) {
            continue;
        }
        // 가장 가까운 설정 디렉터리에 AGENTS.md가 없으면 더 먼 조상으로 가지 않는다.
        let file = config.join("AGENTS.md");
        if let Some(content) = non_empty(read_project_file(ctx, &file)) {
            items.push(Item { path: file, content, user: false, depth: Some(depth as i64), provider: "native" });
        }
        break;
    }
}

/// agents(70): 조상마다 `.agent/AGENTS.md`·`.agents/AGENTS.md`(홈 자신은 건너뜀)와 사용자 홈의 같은 파일.
fn load_agents(ctx: &LoadCtx, items: &mut Vec<Item>) {
    let stop = ctx.walk_stop_directory();
    for (dir, _) in ancestor_dirs(&ctx.cwd, Some(&stop)) {
        if dir == ctx.home {
            continue;
        }
        for base in [".agent", ".agents"] {
            let file = dir.join(base).join("AGENTS.md");
            if let Some(content) = non_empty(read_project_file(ctx, &file)) {
                let depth = calculate_depth(&ctx.cwd, &dir);
                items.push(Item { path: file, content, user: false, depth: Some(depth), provider: "agents" });
            }
        }
    }
    // 사용자 범위 항목은 최종 목록에 들어가지 않지만 `user` 키를 차지한다(native가 있으면 어차피 native가 먼저다).
    for base in [".agent", ".agents"] {
        let file = ctx.home.join(base).join("AGENTS.md");
        if let Some(content) = non_empty(crate::capability::read_plain_file(&file)) {
            items.push(Item { path: file, content, user: true, depth: None, provider: "agents" });
        }
    }
}

/// gemini(60): `<cwd>/.gemini/GEMINI.md`(깊이 -1).
fn load_gemini(ctx: &LoadCtx, items: &mut Vec<Item>) {
    let file = ctx.cwd.join(".gemini").join("GEMINI.md");
    if let Some(content) = non_empty(read_project_file(ctx, &file)) {
        items.push(Item { path: file, content, user: false, depth: Some(calculate_depth(&ctx.cwd, &ctx.cwd.join(".gemini"))), provider: "gemini" });
    }
}

/// github(30): `<cwd>/.github/copilot-instructions.md`(깊이 -1).
fn load_github(ctx: &LoadCtx, items: &mut Vec<Item>) {
    let file = ctx.cwd.join(".github").join("copilot-instructions.md");
    if let Some(content) = non_empty(read_project_file(ctx, &file)) {
        items.push(Item { path: file, content, user: false, depth: Some(calculate_depth(&ctx.cwd, &ctx.cwd.join(".github"))), provider: "github" });
    }
}

/// agents-md(10): 조상 `AGENTS.md` 순회(디렉터리 32개·파일 64KiB·합계 256KiB 한도, 점으로 시작하는 디렉터리 제외).
fn load_agents_md(ctx: &LoadCtx, items: &mut Vec<Item>, warnings: &mut Vec<String>) {
    let stop = ctx.walk_stop_directory();
    let (mut scanned, mut aggregate) = (0usize, 0usize);
    let (mut omitted_file, mut omitted_aggregate) = (false, false);
    let mut current = ctx.cwd.clone();
    loop {
        scanned += 1;
        let base = current.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !base.starts_with('.') {
            let candidate = current.join("AGENTS.md");
            let allowed = MAX_FILE_BYTES.min(MAX_AGGREGATE_BYTES.saturating_sub(aggregate));
            if let Ok(meta) = std::fs::metadata(&candidate)
                && meta.is_file()
            {
                if meta.len() as usize > allowed {
                    if allowed < MAX_FILE_BYTES { omitted_aggregate = true } else { omitted_file = true }
                } else if let Ok(bytes) = std::fs::read(&candidate) {
                    aggregate += bytes.len();
                    let content = String::from_utf8_lossy(&bytes).into_owned();
                    // 원본 `loadAgentsMd`는 `content !== null`만 보므로 빈 파일도 항목이 된다(다른 제공자는 `if (content)`라 빈 파일을 건너뛴다. 실측 `ctx-empty`).
                    items.push(Item { path: candidate, content, user: false, depth: Some(calculate_depth(&ctx.cwd, &current)), provider: "agents-md" });
                }
            }
        }
        if current == stop {
            break;
        }
        if scanned == MAX_ANCESTOR_DIRECTORIES {
            warnings.push(DIRECTORY_LIMIT_WARNING.to_string());
            break;
        }
        match current.parent() {
            Some(p) => current = p.to_path_buf(),
            None => break,
        }
    }
    if omitted_file {
        warnings.push(FILE_LIMIT_WARNING.to_string());
    }
    if omitted_aggregate {
        warnings.push(AGGREGATE_LIMIT_WARNING.to_string());
    }
}

/// 원본 `dedupeExactContextFiles`: 내용이 같으면 마지막(가까운) 항목만 남긴다.
pub(crate) fn dedupe_exact(files: Vec<ContextFile>) -> Vec<ContextFile> {
    let mut last = std::collections::HashMap::new();
    for (i, f) in files.iter().enumerate() {
        last.insert(f.content.clone(), i);
    }
    files.into_iter().enumerate().filter(|(i, f)| last.get(&f.content) == Some(i)).map(|(_, f)| f).collect()
}

type ProviderLoad = fn(&LoadCtx, &mut Vec<Item>);

/// 컨텍스트 파일과 경고. 경고는 원본처럼 제공자 표시 이름을 붙인다.
pub fn discover(ctx: &LoadCtx) -> (Vec<ContextFile>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut items = Vec::new();
    // 우선순위 내림차순 등록 순서.
    let providers: [(&str, &str, ProviderLoad); 4] =
        [("native", "GJC", load_native), ("agents", "Agents (standard)", load_agents), ("gemini", "Gemini CLI", load_gemini), ("github", "GitHub Copilot", load_github)];
    let mut gathered: Vec<(&str, Vec<Item>)> = Vec::new();
    for (id, _, load) in providers {
        if !ctx.provider_enabled(id) {
            continue;
        }
        let mut found = Vec::new();
        load(ctx, &mut found);
        gathered.push((id, found));
    }
    if ctx.provider_enabled("agents-md") {
        let mut found = Vec::new();
        let mut local = Vec::new();
        load_agents_md(ctx, &mut found, &mut local);
        warnings.extend(local.into_iter().map(|w| format!("[AGENTS.md] {w}")));
        gathered.push(("agents-md", found));
    }
    for (_, found) in gathered {
        for item in found {
            let name = item.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let ext_id = format!("context-file:{}:{name}", if item.user { "user" } else { "project" });
            if !ctx.disabled_extensions.contains(&ext_id) {
                items.push(item);
            }
        }
    }
    let items = dedupe_first_wins(items, Item::key);
    let mut files: Vec<ContextFile> = items.iter().filter(|i| i.user && i.provider == "native").map(|i| ContextFile { path: i.path.clone(), content: i.content.clone() }).collect();
    let mut project: Vec<&Item> = items.iter().filter(|i| !i.user).collect();
    project.sort_by_key(|i| std::cmp::Reverse(i.depth.unwrap_or(-1)));
    files.extend(project.into_iter().map(|i| ContextFile { path: i.path.clone(), content: i.content.clone() }));
    (dedupe_exact(files), warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use std::path::Path;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn setup() -> (tempfile::TempDir, Paths, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let paths = Paths::with_agent_dir(home.join(".gjc").join("agent"));
        (tmp, paths, home)
    }

    #[test]
    fn 저장소_루트에서_멈추고_claude_md는_읽지_않는다() {
        let (_t, paths, home) = setup();
        let repo = home.join("repo");
        let cwd = repo.join("pkg");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(&home.join("AGENTS.md"), "저장소 위: 읽으면 안 된다");
        write(&repo.join("AGENTS.md"), "저장소 루트");
        write(&cwd.join("CLAUDE.md"), "클로드");
        write(&cwd.join("AGENTS.md"), "패키지");
        let (files, _) = discover(&LoadCtx::new(&paths, &cwd, None));
        let c: Vec<&str> = files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(c, ["저장소 루트", "패키지"]);
    }

    #[test]
    fn 같은_깊이는_우선순위_순으로_가리고_gemini_github는_깊이_0_키를_쓴다() {
        let (_t, paths, home) = setup();
        let cwd = home.join("p");
        write(&cwd.join(".agents").join("AGENTS.md"), "agents");
        write(&cwd.join("AGENTS.md"), "agents-md");
        write(&cwd.join(".gemini").join("GEMINI.md"), "gemini");
        write(&cwd.join(".github").join("copilot-instructions.md"), "github");
        let (files, _) = discover(&LoadCtx::new(&paths, &cwd, None));
        // 깊이 0 키는 agents(70)가 차지해 나머지를 가린다.
        assert_eq!(files.iter().map(|f| f.content.as_str()).collect::<Vec<_>>(), ["agents"]);
        let mut ctx = LoadCtx::new(&paths, &cwd, None);
        ctx.disabled_providers.insert("agents".into());
        let (files, _) = discover(&ctx);
        assert_eq!(files.iter().map(|f| f.content.as_str()).collect::<Vec<_>>(), ["gemini"]);
        ctx.disabled_extensions.insert("context-file:project:GEMINI.md".into());
        let (files, _) = discover(&ctx);
        assert_eq!(files.iter().map(|f| f.content.as_str()).collect::<Vec<_>>(), ["github"]);
    }

    #[test]
    fn 외부_제공자의_사용자_파일은_들어가지_않고_빈_agents_md는_항목이다() {
        let (_t, paths, home) = setup();
        let cwd = home.join("p");
        write(&home.join(".agents").join("AGENTS.md"), "사용자 agents");
        write(&cwd.join("AGENTS.md"), "");
        let (files, _) = discover(&LoadCtx::new(&paths, &cwd, None));
        assert_eq!(files.iter().map(|f| f.content.as_str()).collect::<Vec<_>>(), [""]);
        write(&cwd.join(".agents").join("AGENTS.md"), "");
        let (files, _) = discover(&LoadCtx::new(&paths, &cwd, None));
        assert_eq!(files.len(), 1, "빈 .agents 파일은 건너뛰고 agents-md의 빈 파일이 남는다");
        write(&paths.user_agents_md(), "네이티브 사용자");
        let (files, _) = discover(&LoadCtx::new(&paths, &cwd, None));
        assert_eq!(files.iter().map(|f| f.content.as_str()).collect::<Vec<_>>(), ["네이티브 사용자", ""]);
    }
}
