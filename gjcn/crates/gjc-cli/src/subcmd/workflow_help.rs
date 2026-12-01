//! `gjc deep-interview --help`·`gjc ralplan --help`·`gjc state --help`(원본 `commands/{deep-interview,ralplan,state}.ts`의 정적 멤버).
//! 세 명령의 실행은 `workflow_state`가 하고, 여기서는 `renderCommandHelp`가 읽는 정의만 둔다.

use super::{render_command_help, CommandDef, FlagDef};

const DEEP_INTERVIEW_DESCRIPTION: &str = r#"Run native GJC deep-interview workflow.

All deep-interview state operations go through this command — no gjc state needed:
  read                Print the persisted envelope, revision, content sha, and any pending draft
  write               One-shot incremental JSON merge into state; required --input '<json>'|@file
                      must use the {"state":{...}} shape (--reset replaces; the locked intent
                      contract survives a reset)
  kickoff             Seed an interviewing session; --trace and --json are supported alongside
                      --quick|--standard|--deep
  write-spec          Persist a final spec through --write; --force only overwrites corrupt state
  stage               Stage one JSON transition draft; required --for <transition> and --input
                      '<json>'|@file use the {"state":{...}} shape
  check               Dry-run the staged draft against current state (same merge apply performs)
  apply               Commit the staged draft with runtime-owned revision+sha CAS
  discard             Remove the pending draft
  clear               Clear deep-interview state for the session (lifecycle passthrough)
  approve-execution   Record the user's separate, explicit approval for a ready canonical Crystal
  handoff             Hand off to the next workflow skill (lifecycle passthrough)
  --crystallize       Promote a bounded authenticated conversation snapshot into a versioned
                      Crystal; required --input '<crystallize JSON>'|@file and --slug <slug>

Crystallize input must be a JSON object with these required fields (optional prior, removed_ids,
resolved_open_gaps, resolved_conflicts, and their anchors may extend the object):
  {"snapshot":{"revision":N,"start":N,"end":N,"digest":"<sha256>","messages":[...]},
   "current_revision":N,"items":[{"id":"...","kind":"goal|constraint|decision|acceptance_criterion|non_goal",
   "classification":"confirmed|inferred|disputed","statement":"...","anchor":{"message_index":N,"quote":"..."}}],
   "open_gaps":[],"conflicts":[]}
Confirmed items require a verbatim user anchor; inferred/disputed items must not be treated as
confirmed. The raw --input payload is bounded to 1 MiB; items are capped at 128 and each text
field at 10,000 characters, and snapshot messages must be contiguous, ordered, and cover
start..end (maximum 200 messages). The
digest/current_revision must match the live authenticated transcript. A ready Crystal persists as
deep-interview-<slug>-v<spec_version>.md;
needs-questions, stale, or superseded Crystal input does not publish a spec. Crystallize always
leaves execution_approval as not-approved; approve-execution is a separate explicit transition.

Ambiguity is runtime-owned: apply/write derive current_ambiguity from the latest valid scored
round and clamp it to the deterministic floor. Sessions resolve from --session-id, payload
session_id, or GJC_SESSION_ID. A relative GJC_SESSION_FILE is resolved against the requested
workspace cwd, never the process launch directory."#;

fn deep_interview_def() -> CommandDef {
    let mut d = CommandDef::new("deep-interview", DEEP_INTERVIEW_DESCRIPTION);
    d.strict = false;
    d.flags = vec![
        FlagDef::boolean("quick", "Seed a quick deep-interview run"),
        FlagDef::boolean("standard", "Seed a standard deep-interview run"),
        FlagDef::boolean("deep", "Seed a deep deep-interview run"),
        FlagDef::boolean("crystallize", "Crystallize a bounded conversation snapshot into a versioned spec"),
        FlagDef::boolean("trace", "Run a bounded trace evidence pre-step before interview questions"),
        FlagDef::string("threshold", "Override ambiguity threshold for kickoff"),
        FlagDef::string("threshold-source", "Describe the threshold override source"),
        FlagDef::string("session-id", "Route state/spec handoff through a session-scoped .gjc/_session-{sessionid} directory"),
        FlagDef::string(
            "input",
            r#"Required JSON object (or @file): generic api uses --input; write/stage use {"state":{...}}; crystallize uses snapshot/current_revision/items; payload <=1 MiB"#,
        ),
        FlagDef::string("for", "Transition for stage: initialize-context | record-round | update-facts | merge-state"),
        FlagDef::boolean("reset", "With write: replace state instead of incremental merge"),
        FlagDef::boolean(
            "write",
            "Persist a final deep-interview spec through the sanctioned GJC CLI/API (requires --spec; positional write requires --input)",
        ),
        FlagDef::string("stage", r#"Spec stage for --write (currently "final")"#),
        FlagDef::string("slug", "Required with --crystallize; safe slug for .gjc/_session-{sessionid}/specs/deep-interview-<slug>.md"),
        FlagDef::string("spec", "Final spec markdown or a path to the final spec markdown"),
        FlagDef::string("handoff", r#"After --write, hand off to a workflow target (currently "ralplan")"#),
        FlagDef::boolean("deliberate", "Shortcut for --write handoff to ralplan in deliberate consensus mode"),
        FlagDef::boolean("force", "Overwrite corrupt existing deep-interview state during --write"),
        FlagDef::boolean("json", "Output JSON"),
    ];
    d.examples = vec![
        r#"$ gjc deep-interview --trace --standard "<idea>""#,
        r#"$ gjc deep-interview --trace --standard "<idea>" --json"#,
        "$ gjc deep-interview read --json",
        r#"$ gjc deep-interview write --input '{"state":{"threshold":0.05,"threshold_source":"default"}}' --json"#,
        r#"$ gjc deep-interview stage --for record-round --input '{"state":{"rounds":[{"round":1,"round_key":"r1"}]}}' --json"#,
        "$ gjc deep-interview check --json",
        "$ gjc deep-interview apply --json",
        "$ gjc deep-interview approve-execution --json",
        "$ gjc deep-interview --write --stage final --slug my-feature --spec ./final-spec.md",
        "$ gjc deep-interview --write --stage final --slug my-feature --spec ./final-spec.md --force",
        "$ gjc deep-interview --write --stage final --slug my-feature --spec ./final-spec.md --deliberate",
        r#"$ gjc deep-interview --crystallize --input '{"snapshot":{"revision":1,"start":0,"end":0,"digest":"<64-hex-sha256>","messages":[{"index":0,"role":"user","content":"Build audit reports"}]},"current_revision":1,"items":[{"id":"goal:reports","kind":"goal","classification":"confirmed","statement":"Build audit reports","anchor":{"message_index":0,"quote":"Build audit reports"}}],"open_gaps":[],"conflicts":[]}' --slug audit-reports --json"#,
        "$ gjc deep-interview --crystallize --input @conversation.json --slug my-feature --json",
    ];
    d
}

fn ralplan_def() -> CommandDef {
    let mut d = CommandDef::new("ralplan", "Run native GJC RALPLAN consensus planning workflow");
    d.strict = false;
    d.examples = vec![
        r#"$ gjc ralplan "<task description>""#,
        r#"$ gjc ralplan --interactive --deliberate "<task description>""#,
        r#"$ gjc ralplan --write --stage planner --stage_n 1 --artifact "<markdown or path>""#,
        "$ gjc ralplan --write --stage critic --stage_n 1 --artifact-env GJC_RALPLAN_ARTIFACT",
        r#"$ gjc ralplan --worktree-root /abs/path/to/target-worktree "<task description>""#,
        "$ gjc ralplan --write --worktree-root /abs/path/to/target-worktree --session-id <owner> --run-id <run> --stage critic --stage_n 1 --artifact-env GJC_RALPLAN_ARTIFACT",
    ];
    d
}

fn state_def() -> CommandDef {
    let mut d = CommandDef::new("state", "Read or update current-session GJC workflow state receipts under .gjc/_session-{sessionid}/state");
    d.strict = false;
    d.examples = vec![
        r#"$ gjc state read --input '{"mode":"deep-interview"}' --json"#,
        r#"$ gjc state write --input '{"state":{"interview_id":"abc"}}' --mode deep-interview --json"#,
        "$ gjc state clear --mode deep-interview",
        "$ gjc state deep-interview read --json",
        r#"$ gjc state ralplan write --input '{"phase":"planner","active":true}' --json"#,
        "$ gjc state autoresearch contract",
        "$ gjc state deep-interview handoff --to ralplan --json",
        "$ gjc state doctor --skill ralplan --json",
    ];
    d
}

fn codex_native_hook_def() -> CommandDef {
    let mut d = CommandDef::new("codex-native-hook", "Run GJC native UserPromptSubmit/Stop skill-state hook");
    d.strict = false;
    d
}

/// `--` 앞에 `--help`/`-h`가 있으면 그 명령의 도움말(원본 명령 클래스의 `renderCommandHelp`).
pub fn help_for(bin: &str, command: &str, args: &[String]) -> Option<String> {
    if !args.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--help" || a == "-h") {
        return None;
    }
    let def = match command {
        "deep-interview" => deep_interview_def(),
        "ralplan" => ralplan_def(),
        "state" => state_def(),
        "codex-native-hook" => codex_native_hook_def(),
        _ => return None,
    };
    Some(render_command_help(bin, def.name, &def))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 도움말은_구분자_앞의_help만_본다() {
        assert!(help_for("gjc", "ralplan", &argv(&["task"])).is_none());
        assert!(help_for("gjc", "ralplan", &argv(&["x", "--", "--help"])).is_none());
        let help = help_for("gjc", "ralplan", &argv(&["-h"])).unwrap();
        assert!(help.starts_with("Run native GJC RALPLAN consensus planning workflow\n\nUSAGE\n  $ gjc ralplan\n"));
        let help = help_for("gjc", "deep-interview", &argv(&["read", "--help"])).unwrap();
        assert!(help.contains("  $ gjc deep-interview [FLAGS]\n") && help.contains("--threshold-source=<value>"));
    }
}
