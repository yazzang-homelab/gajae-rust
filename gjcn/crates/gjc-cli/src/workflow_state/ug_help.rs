//! `gjcn ultragoal … --help`(원본 `renderUltragoalHelp`)의 글. 원본 출력을 그대로 옮겼다.

/// 동사별 도움말: `(주제, 글)`.
pub(super) const VERB_HELP: [(&str, &str); 7] = [
    ("checkpoint", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal checkpoint --goal-id <id> --status <status> --evidence <text> [FLAGS]

FLAGS
      --goal-id=<value>            Durable .gjc/ultragoal goal id, e.g. G001
      --status=<value>             pending|active|complete|failed|blocked|review_blocked|superseded
      --evidence=<value>           Completion or checkpoint evidence text
      --quality-gate-json=<value>  JSON string or path for complete checkpoints
      --json                       Output a machine-readable receipt

COMPLETE CHECKPOINT RECEIPTS
  --quality-gate-json must be an object with architectReview, executorQa, and iteration.
  executorQa.contractCoverage[] rows require an obligation field; description is not a substitute.
  Complete checkpoints validate the target durable goals.json record before writing a receipt.

EXAMPLES
  $ gjc ultragoal checkpoint --goal-id G001 --status blocked --evidence "waiting on review"
  $ gjc ultragoal checkpoint --goal-id G001 --status complete --evidence "tests passed" --quality-gate-json ./quality-gate.json --json
"#),
    ("review", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal review [--pr <n> | --branch <ref>] [--spec <path>] [--executor-qa-json <json-or-path>] [FLAGS]

FLAGS
      --pr=<value>                  Review a GitHub PR; falls back to local diff when gh is unavailable
      --branch=<value>              Review the current branch against a base ref
      --spec=<value>                Contract/spec override; enables strong-contract clean PASS eligibility
      --executor-qa-json=<value>    executorQa JSON string or path using checkpoint qualityGate.executorQa shape
      --mode=<value>                review-only|review-start (default review-only)
      --json                        Output the machine-readable verdict report

OUTPUT
  JSON includes verdict, contractStrength, cleanPassEligible, source, findings, artifactValidationSummary, and weakContractCapApplied.
"#),
    ("classify-blocker", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal classify-blocker --classification <human_blocked|resolvable> --evidence <text> [FLAGS]

FLAGS
      --classification=<value>     Required. human_blocked must be the latest blocker_classified event; pause also requires a later bound clean pause terminal critic OKAY verdict; resolvable never authorizes pause
      --evidence=<value>           Required. Specific blocker evidence; must name the human-only dependency for human_blocked
      --goal-id=<value>            Optional durable .gjc/ultragoal goal id, e.g. G001
      --json                       Output a machine-readable receipt

EXAMPLES
  $ gjc ultragoal classify-blocker --classification resolvable --evidence "failing test can be fixed autonomously"
  $ gjc ultragoal classify-blocker --classification human_blocked --evidence "user must provide production API credentials" --goal-id G001
"#),
    ("record-critic-verdict", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal record-critic-verdict --terminus <completion|pause> --verdict <OKAY|ITERATE|REJECT> --evidence <text> [--blockers-json <json>] [--goal-id <id>] [--classification-event-id <id>]

FLAGS
      --terminus=<value>           Required. completion or pause
      --verdict=<value>            Required. OKAY, ITERATE, or REJECT
      --evidence=<value>           Required. Specific evidence supporting the verdict
      --blockers-json=<value>      Optional JSON string array of blockers
      --goal-id=<value>            Optional durable .gjc/ultragoal goal id, e.g. G001
      --classification-event-id=<id> Required for pause verdicts; binds the human_blocked classification
      --json                       Output a machine-readable receipt

EXAMPLES
  $ gjc ultragoal record-critic-verdict --terminus completion --verdict OKAY --evidence "all final-aggregate checkpoint evidence is current"
"#),
    ("record-critic-gate-override", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal record-critic-gate-override --evidence <text> [--json]

FLAGS
      --evidence=<value>           Required. Human/leader authorization evidence for the terminal-critic ceiling override
      --json                       Output a machine-readable receipt

EXAMPLES
  $ gjc ultragoal record-critic-gate-override --evidence "leader approved another terminal attempt after reviewing all five findings"
"#),
    ("succession", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal succession offer --target-repo <path> --goal-id <id> [--goal-id <id> ...] --authorize <statement> --authorized-by <identity> [--json]
  $ gjc ultragoal succession adopt --offer <path> [--gjc-goal-mode aggregate|per-story] [--json]
  $ gjc ultragoal succession status [--json]

FLAGS
      --target-repo=<value>        Destination repository for the successor run; never the source repository
      --goal-id=<value>            Unfinished source goal to hand off (repeatable; no implicit or wildcard selection)
      --authorize=<value>          Required. Explicit bounded authorization statement for this source/target/selection
      --authorized-by=<value>      Required. Identity that authorized the handoff
      --offer=<value>              Offer document recorded by `succession offer`, read from inside the source worktree
      --gjc-goal-mode=<value>      Successor validation mode (default aggregate); the source mode is provenance only
      --json                       Output a machine-readable receipt

OWNERSHIP
  `offer` records a durable outgoing ownership fence, so the source run stops scheduling and checkpointing the
  selected goals immediately — not when the target happens to adopt. Between offer and adoption no run owns them.
  The source brief, goals and ledger are never written. Goals the offer did not select stay schedulable, so
  admission compares a snapshot of the offered work rather than whole-file digests.
  There is deliberately no `revoke` verb: any read-then-delete of the fence races a concurrent adoption and could
  revive the source while the target is starting, so an unadopted offer keeps its goals fenced.

AUTHORITY
  Adoption starts a fresh run bound to the target repository, pinned to the exact worktree the offer named. Source
  statuses, completion receipts, quality gates, reviews and approvals are carried as provenance only and never
  authorize anything in the target. Adoption fails closed on changed offered work, an altered or unfenced offer, an
  unnamed or occupied target, and any duplicate or divergent adoption in the target repository; a retry reconciles
  the exact recorded operation or fails closed. Until publication completes, the target refuses to execute.

EXAMPLES
  $ gjc ultragoal succession offer --target-repo ../payments-api --goal-id G002 --goal-id G003 --authorize "leader approved moving the refund stories" --authorized-by human:release-lead --json
  $ gjc ultragoal succession adopt --offer ../plan-repo/.gjc/_session-abc/ultragoal/succession/offer-<id>.json --json
"#),
    ("quality-gate", r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal quality-gate init [--surface <name> ...] --out <path>
  $ gjc ultragoal quality-gate source-hash [--json]
  $ gjc ultragoal quality-gate validate --quality-gate-json <json-or-path> [--goal-id <id>] [--json]

FLAGS
      --surface=<value>            Surface to scaffold (repeatable; default web)
      --out=<value>                Output path for quality-gate init
      --quality-gate-json=<value>  JSON string or path for quality-gate validate
      --goal-id=<value>            Optional durable goal id for rule-identical validation
      --json                       Machine-readable output

EXAMPLES
  $ gjc ultragoal quality-gate init --surface web --surface api --out ./quality-gate.json
  $ gjc ultragoal quality-gate source-hash --json
  $ gjc ultragoal quality-gate validate --quality-gate-json ./quality-gate.json --json
"#),
];

/// 동사가 없거나 전용 도움말이 없는 동사의 도움말.
pub(super) const GENERAL_HELP: &str = r#"Run native GJC Ultragoal workflow commands

USAGE
  $ gjc ultragoal <command> [FLAGS]

COMMANDS
  status
  create-goals
  complete-goals
  checkpoint
  review
  steer
  record-review-blockers
  classify-blocker
  record-critic-verdict
  record-critic-gate-override
  quality-gate init
  quality-gate source-hash
  quality-gate lane-selection
  quality-gate validate
  succession offer
  succession adopt
  succession status

Run `gjc ultragoal checkpoint --help`, `gjc ultragoal review --help`, `gjc ultragoal classify-blocker --help`, `gjc ultragoal record-critic-verdict --help`, or `gjc ultragoal record-critic-gate-override --help`, or `gjc ultragoal quality-gate --help`, or `gjc ultragoal succession --help` for command-specific requirements.
"#;
