//! `recipe` 도구: 프로젝트의 작업 실행기(just·package.json·cargo·make·task)에서 작업 하나를 `bash`로 돌린다(원본 `tools/recipe/index.ts`·`runner.ts`).
//!
//! 도구는 `recipe.enabled`(기본 켜짐)이고 작업이 있는 실행기가 하나 이상일 때만 만들어진다(원본 `createIf`). 원본은 숨은 도구를 처음 쓸 때
//! 탐지하고 없으면 `Tool "recipe" failed to load`로 실패한다. 탐지에 성공하면 설명이 실행기·작업 목록을 담은 것으로 바뀐다.
//!
//! # 미구현
//! - 워크플로 변경 가드(`recipe-guard.ts`의 `assertWorkflowMutationAllowed`): 계획·워크플로 단계가 `bash`를 막을 때 같은 명령을 막는 검사.
//!   이 재구현의 `bash`도 도구 안에서는 그 검사를 하지 않는다(실행기 쪽 훅의 몫).
//! - TUI 렌더러(`recipe/render.ts`).

use std::sync::{Mutex, OnceLock};

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult};
use serde_json::{Value, json};

use crate::bash::BashTool;
use crate::prompt_text::escape_prompt_metadata;
use crate::recipe_runners::{DetectedRunner, RunnerTask, detect_all};

const DESCRIPTION: &str = include_str!("../prompts/recipe.md");
const PROMPT_TASK_LIMIT: usize = 20;

/// `recipe` 도구.
pub struct RecipeTool {
    enabled: bool,
    runners: Mutex<Option<Vec<DetectedRunner>>>,
    /// 탐지가 끝난 뒤의 설명(`&str`로 돌려주려고 한 번만 채운다).
    loaded_description: OnceLock<String>,
}

impl RecipeTool {
    /// `enabled`는 `recipe.enabled` 설정이다.
    pub fn new(enabled: bool) -> Self {
        Self { enabled, runners: Mutex::new(None), loaded_description: OnceLock::new() }
    }

    /// 원본 `createIf`를 바로 한다(`--tools recipe`처럼 숨기지 않고 처음부터 만드는 경우). 작업이 있는 실행기가 없으면 `false`이고
    /// 도구를 목록에 넣지 않는다. 시작 경로가 동기라 탐지는 따로 띄운 스레드의 단일 스레드 런타임에서 돌린다.
    pub fn preload(&self, cwd: &std::path::Path) -> bool {
        if !self.enabled {
            return false;
        }
        let cwd = cwd.to_path_buf();
        let detected = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().map(|rt| rt.block_on(detect_all(&cwd))).unwrap_or_default()
        })
        .join()
        .unwrap_or_default();
        if detected.is_empty() {
            return false;
        }
        let _ = self.loaded_description.set(render_description(&detected));
        *self.runners.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(detected);
        true
    }
}

struct ParsedOp {
    head: String,
    tail: String,
}

fn parse_op(op: &str) -> ParsedOp {
    let trimmed = op.trim_start();
    if trimmed.is_empty() {
        return ParsedOp { head: String::new(), tail: String::new() };
    }
    let head_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    ParsedOp { head: trimmed[..head_end].to_string(), tail: trimmed[head_end..].trim_start().to_string() }
}

fn format_available_tasks(runners: &[DetectedRunner]) -> String {
    runners
        .iter()
        .map(|r| {
            let names = r.tasks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ");
            format!("- {}: {}", r.id, if names.is_empty() { "(no tasks)" } else { &names })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_command(prefix: &str, task: &str, tail: &str) -> String {
    [prefix, task, tail].into_iter().filter(|p| !p.trim().is_empty()).collect::<Vec<_>>().join(" ").trim().to_string()
}

struct Resolved<'a> {
    runner: &'a DetectedRunner,
    task: &'a RunnerTask,
    tail: String,
}

fn resolve_runner_and_task<'a>(op: &str, runners: &'a [DetectedRunner]) -> Result<Resolved<'a>, ToolError> {
    let ParsedOp { head, tail } = parse_op(op);
    if head.is_empty() {
        return Err(ToolError::new(format!("recipe op is empty. Available tasks:\n{}", format_available_tasks(runners))));
    }
    if let Some(colon) = head.find(':').filter(|i| *i > 0)
        && let Some(runner) = runners.iter().find(|r| r.id == &head[..colon])
    {
        let task_name = &head[colon + 1..];
        return match runner.tasks.iter().find(|t| t.name == task_name).filter(|_| !task_name.is_empty()) {
            Some(task) => Ok(Resolved { runner, task, tail }),
            None => Err(ToolError::new(format!(
                "Task `{}` not found in runner `{}`. Available tasks:\n{}",
                if task_name.is_empty() { "(empty)" } else { task_name },
                runner.id,
                format_available_tasks(runners)
            ))),
        };
    }
    let matches: Vec<&DetectedRunner> = runners.iter().filter(|r| r.tasks.iter().any(|t| t.name == head)).collect();
    match matches.as_slice() {
        [runner] => Ok(Resolved { runner, task: runner.tasks.iter().find(|t| t.name == head).unwrap_or(&runner.tasks[0]), tail }),
        [first, ..] => {
            let ids = matches.iter().map(|r| r.id).collect::<Vec<_>>().join(", ");
            Err(ToolError::new(format!(
                "Task `{head}` exists in multiple runners ({ids}). Use `<runner-id>:<task>`, for example `{}:{head}`. Available tasks:\n{}",
                first.id,
                format_available_tasks(runners)
            )))
        }
        [] => Err(ToolError::new(format!(
            "No runner task named `{head}`. Use one of the available runner ids ({}) as a prefix when needed, e.g. `pkg:{head}`. Available tasks:\n{}",
            runners.iter().map(|r| r.id).collect::<Vec<_>>().join(", "),
            format_available_tasks(runners)
        ))),
    }
}

/// 원본 `resolveCommand`: `(명령, 작업 폴더)`.
pub fn resolve_command(op: &str, runners: &[DetectedRunner]) -> Result<(String, Option<String>), ToolError> {
    let Resolved { runner, task, tail } = resolve_runner_and_task(op, runners)?;
    let command = build_command(task.command_prefix.as_deref().unwrap_or(&runner.command_prefix), task.command_name.as_deref().unwrap_or(&task.name), &tail);
    Ok((command, task.cwd.clone()))
}

/// 원본 `buildPromptModel`+`recipe.md` 렌더+`prompt.render` 후처리. 실행기가 없으면 번들 설명과 같다.
pub fn render_description(runners: &[DetectedRunner]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut template = DESCRIPTION.split('\n').map(str::to_string).collect::<Vec<_>>();
    // 번들 설명은 렌더 결과(`</instruction>`까지)다. 그 뒤에 실행기 목록과 중복 실행기 안내를 템플릿 규칙대로 붙인다.
    let tail_at = template.iter().position(|l| l == "- Runs in the session's cwd. Output and exit code are returned in the same shape as `bash`.").unwrap_or(template.len() - 2);
    if runners.len() > 1 {
        let (example_runner, example_task) = ambiguity_example(runners);
        let ids = runners.iter().map(|r| format!("`{}`", escape_prompt_metadata(r.id, false))).collect::<Vec<_>>().join(", ");
        template.insert(
            tail_at,
            format!(
                "- When the same task name exists in more than one runner, prefix with the runner id, e.g. `{{op: \"{}:{}\"}}`. The available runner ids are: {ids}.",
                escape_prompt_metadata(&example_runner, false),
                escape_prompt_metadata(&example_task, false)
            ),
        );
    }
    lines.extend(template);
    lines.push(String::new());
    for runner in runners {
        lines.push(format!(
            "<runner id=\"{}\" label=\"{}\" command=\"{}\">",
            escape_prompt_metadata(runner.id, false),
            escape_prompt_metadata(runner.label, false),
            escape_prompt_metadata(&runner.command_prefix, false)
        ));
        for task in runner.tasks.iter().take(PROMPT_TASK_LIMIT) {
            let param_sig = if task.parameters.is_empty() { None } else { Some(task.parameters.join(" ")) };
            let command = build_command(task.command_prefix.as_deref().unwrap_or(&runner.command_prefix), task.command_name.as_deref().unwrap_or(&task.name), "");
            let mut line = format!("- `{}", escape_prompt_metadata(&task.name, false));
            if let Some(sig) = param_sig.filter(|s| !s.is_empty()) {
                line.push(' ');
                line.push_str(&escape_prompt_metadata(&sig, false));
            }
            line.push('`');
            if let Some(doc) = task.doc.as_deref().filter(|d| !d.is_empty()) {
                line.push_str(&format!(" — {}", escape_prompt_metadata(doc, false)));
            }
            if !command.is_empty() {
                line.push_str(&format!(" (`{}`", escape_prompt_metadata(&command, false)));
                if let Some(cwd) = task.cwd.as_deref().filter(|c| !c.is_empty()) {
                    line.push_str(&format!(" in `{}`", escape_prompt_metadata(cwd, false)));
                }
                line.push(')');
            }
            lines.push(line);
        }
        lines.push("</runner>".to_string());
    }
    post_render(&lines)
}

/// `prompt.render`의 후처리(`format`)에서 이 글에 걸리는 규칙: 줄 끝 공백 제거, 빈 줄 하나만 남기기, 닫는 태그 앞 빈 줄 제거, 끝 공백 제거.
fn post_render(lines: &[String]) -> String {
    let mut result: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end().to_string();
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            let next_blank = lines.get(i + 1).is_none_or(|l| l.trim().is_empty());
            if next_blank {
                while result.last().is_some_and(|l: &String| l.trim().is_empty()) {
                    result.pop();
                }
                while lines.get(i + 1).is_some_and(|l| l.trim().is_empty()) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            if result.last().is_none_or(|l| l.trim().is_empty()) {
                i += 1;
                continue;
            }
        }
        if trimmed.starts_with("</") && trimmed.ends_with('>') {
            while result.last().is_some_and(|l| l.trim().is_empty()) {
                result.pop();
            }
        }
        result.push(line);
        i += 1;
    }
    while result.last().is_some_and(|l| l.trim().is_empty()) {
        result.pop();
    }
    result.join("\n")
}

fn ambiguity_example(runners: &[DetectedRunner]) -> (String, String) {
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for runner in runners {
        for task in &runner.tasks {
            if let Some((prev, _)) = seen.iter().find(|(_, n)| *n == task.name) {
                return ((*prev).to_string(), task.name.clone());
            }
            seen.push((runner.id, &task.name));
        }
    }
    let first = &runners[0];
    (first.id.to_string(), first.tasks.first().map(|t| t.name.clone()).unwrap_or_default())
}

impl AgentTool for RecipeTool {
    fn name(&self) -> &str {
        "recipe"
    }

    fn description(&self) -> &str {
        self.loaded_description.get().map_or(DESCRIPTION, String::as_str)
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": { "type": "string" },
                "op": { "type": "string", "description": "task name and args, e.g. \"test\" or \"build --release\"" }
            },
            "required": ["op"],
            "additionalProperties": false
        })
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    fn execute<'a>(&'a self, tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let cached = self.runners.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let runners = match cached {
                Some(r) => r,
                None => {
                    let detected = if self.enabled { detect_all(&ctx.cwd).await } else { Vec::new() };
                    if detected.is_empty() {
                        return Err(ToolError::new("Tool \"recipe\" failed to load"));
                    }
                    let _ = self.loaded_description.set(render_description(&detected));
                    *self.runners.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(detected.clone());
                    detected
                }
            };
            let op = crate::req_str(&args, "op")?;
            let (command, cwd) = resolve_command(op, &runners)?;
            // 원본 `assertRecipeCommandAllowed`(recipe/index.ts:81): 실행 전 bash 규칙으로 명령을 막는다.
            crate::workflow_guard::assert_recipe_command_allowed(&ctx.cwd, ctx.scope.as_deref(), &command, cwd.as_deref()).map_err(ToolError::new)?;
            let mut bash_args = json!({ "command": command });
            if let Some(cwd) = cwd {
                bash_args["cwd"] = json!(cwd);
            }
            BashTool::default().execute(tool_call_id, bash_args, ctx).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(name: &str) -> RunnerTask {
        RunnerTask { name: name.into(), doc: None, parameters: Vec::new(), command_prefix: None, command_name: None, cwd: None }
    }

    fn runners() -> Vec<DetectedRunner> {
        vec![
            DetectedRunner { id: "pkg", label: "Pkg", command_prefix: "bun run".into(), tasks: vec![task("test"), task("lint")] },
            DetectedRunner { id: "make", label: "Make", command_prefix: "make".into(), tasks: vec![RunnerTask { doc: Some("빌드".into()), ..task("build") }, task("test")] },
        ]
    }

    #[test]
    fn 작업_이름을_해석하고_모호하면_실행기_접두를_요구한다() {
        let r = runners();
        assert_eq!(resolve_command("build --release", &r).unwrap().0, "make build --release");
        assert_eq!(resolve_command("pkg:lint", &r).unwrap().0, "bun run lint");
        let ambiguous = resolve_command("test", &r).unwrap_err().0;
        assert!(ambiguous.starts_with("Task `test` exists in multiple runners (pkg, make). Use `<runner-id>:<task>`, for example `pkg:test`."), "{ambiguous}");
        assert!(resolve_command("", &r).unwrap_err().0.starts_with("recipe op is empty. Available tasks:\n- pkg: test, lint\n- make: build, test"));
        assert!(resolve_command("make:zzz", &r).unwrap_err().0.starts_with("Task `zzz` not found in runner `make`."));
        assert!(resolve_command("nope", &r).unwrap_err().0.starts_with("No runner task named `nope`. Use one of the available runner ids (pkg, make) as a prefix when needed, e.g. `pkg:nope`."));
    }

    #[test]
    fn 설명은_실행기_목록과_중복_안내를_담는다() {
        let text = render_description(&runners());
        assert!(text.contains("- When the same task name exists in more than one runner, prefix with the runner id, e.g. `{op: \"pkg:test\"}`. The available runner ids are: `pkg`, `make`."), "{text}");
        assert!(text.ends_with("<runner id=\"make\" label=\"Make\" command=\"make\">\n- `build` — 빌드 (`make build`)\n- `test` (`make test`)\n</runner>"), "{text}");
    }
}
