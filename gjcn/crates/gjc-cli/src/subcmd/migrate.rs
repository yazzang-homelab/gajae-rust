//! `gjc migrate` 명령 정의(원본 `commands/migrate.ts`와 `cli/migrate-cli.ts`의 `runMigrateCommand`). 본체는 `crate::migrate`.

use super::{CliParseError, CommandDef, FlagDef, FlagVal, Io, parse};

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("migrate", "Import MCP servers, skills, slash commands, and instructions from other coding agents");
    d.flags = vec![
        FlagDef { required: true, ..FlagDef::string("from", "Source agent to import from (repeatable): claude-code | codex | opencode | all").multiple() },
        FlagDef::boolean("project", "Write to the project scope (./.gjc) instead of the user scope (~/.gjc)").default("false"),
        FlagDef::boolean("force", "Overwrite existing skills, commands, MCP servers, or instruction files instead of skipping them").default("false"),
        FlagDef::boolean("dry-run", "Preview the migration without writing anything").default("false"),
        FlagDef::boolean("json", "Emit a machine-readable JSON report").char('j').default("false"),
    ];
    d.examples = vec![
        "gjc migrate --from claude-code",
        "gjc migrate --from codex --from opencode",
        "gjc migrate --from all --dry-run --json",
        "gjc migrate --from claude-code --project --force",
    ];
    d
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let from = match parsed.flags.get("from") {
        Some(FlagVal::Strs(v)) => v.clone(),
        Some(FlagVal::Str(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let args = crate::migrate::Args {
        from,
        project: parsed.flag_bool("project") == Some(true),
        force: parsed.flag_bool("force") == Some(true),
        dry_run: parsed.flag_bool("dry-run") == Some(true),
        json: parsed.flag_bool("json") == Some(true),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    let agent_dir = match gjc_session::Paths::from_env() {
        Ok(p) => p.agent_dir().to_path_buf(),
        Err(e) => crate::migrate::executor_uncaught(&e),
    };
    match crate::migrate::run(&args, &cwd, &home, &agent_dir) {
        Err(message) => {
            io.eprintln(&message);
            io.code = 2;
        }
        Ok(report) => {
            if args.json {
                io.println(&serde_json::to_string_pretty(&report.json).unwrap_or_default());
            } else {
                io.println(&report.human);
            }
            io.code = if report.ok { 0 } else { 1 };
        }
    }
    Ok(())
}
