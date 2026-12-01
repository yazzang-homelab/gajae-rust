//! `gjcn ultragoal quality-gate init|source-hash|lane-selection`(원본 `dispatchUltragoalCommand`의 `quality-gate` 갈래와
//! `buildQualityGateInitTemplate`). `validate`는 아직 없다(`None`).

use std::fs;

use serde_json::{Value, json};

use super::{Paths, Stop, display, gstatus, read_ledger, read_plan, str_of};
use crate::workflow_state::Store;
use crate::workflow_state::ug_change_set::{self, ApplicabilityInput};

/// 원본 `flagValues`: 값이 `-`로 시작하면 건너뛴다.
fn flag_values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag
            && let Some(v) = args.get(i + 1).filter(|v| !v.starts_with('-'))
        {
            out.push(v.as_str());
            i += 2;
            continue;
        }
        i += 1;
    }
    out
}

/// 원본 `buildQualityGateInitTemplate`.
fn init_template(surfaces: &[&str]) -> Value {
    let normalized: Vec<&str> = if surfaces.is_empty() { vec!["web"] } else { surfaces.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect() };
    let mut unique: Vec<&str> = Vec::new();
    for s in normalized {
        if !unique.contains(&s) {
            unique.push(s);
        }
    }
    let mut artifact_refs = vec![json!({
        "id": "adversarial-report", "kind": "failure-mode-test", "path": "artifacts/adversarial-report.txt",
        "description": "Adversarial boundary and failure-mode test output",
        "inlineEvidence": "Adversarial boundary cases exercised invalid input, missing state, and repeated submission without violating the contract.",
    })];
    let mut surface_evidence = Vec::new();
    let mut contract_coverage = Vec::new();
    for (index, surface) in unique.iter().enumerate() {
        let n = index + 1;
        let surface_id = format!("surface-{n}");
        let family = surface.to_lowercase();
        let web = family.contains("web") || family.contains("gui");
        let mut linked: Vec<String> = Vec::new();
        if web {
            let (browser, shot) = (format!("browser-run-{n}"), format!("gui-screenshot-{n}"));
            artifact_refs.push(json!({
                "id": browser, "kind": "browser-automation", "path": format!("artifacts/{browser}.json"),
                "description": "Browser automation transcript for the approved user-facing flow",
                "inlineEvidence": "Browser automation executed the approved flow, asserted the expected visible result, and captured the final DOM state.",
            }));
            artifact_refs.push(json!({
                "id": shot, "kind": "screenshot", "path": format!("artifacts/{shot}.png"),
                "description": "Screenshot evidence for the GUI/web surface verdict",
                "inlineEvidence": "Screenshot review confirmed the approved screen state, including the success message and absence of regression indicators.",
            }));
            linked.extend([browser, shot]);
        } else if family.contains("cli") {
            let replay = format!("cli-replay-{n}");
            artifact_refs.push(json!({
                "id": replay, "kind": "cli-replay", "path": format!("artifacts/{replay}.json"),
                "description": "CLI argv replay transcript for the approved command surface",
                "inlineEvidence": "CLI replay executed the allowlisted command and verified recorded stdout against the approved contract.",
            }));
            linked.push(replay);
        } else if family.contains("api") || family.contains("package") {
            let report = format!("api-report-{n}");
            artifact_refs.push(json!({
                "id": report, "kind": "test-report", "path": format!("artifacts/{report}.xml"),
                "description": "API/package black-box test report",
                "inlineEvidence": "API/package suite covered happy path, auth failure, and contract-breaking payloads with non-empty report output.",
            }));
            linked.push(report);
        } else {
            let evidence = format!("surface-evidence-{n}");
            artifact_refs.push(json!({
                "id": evidence, "kind": "transcript", "path": format!("artifacts/{evidence}.txt"),
                "description": format!("Evidence transcript for surface {surface}"),
                "inlineEvidence": format!("Surface {surface} was exercised against the approved contract with recorded transcript evidence."),
            }));
            linked.push(evidence);
        }
        surface_evidence.push(json!({
            "id": surface_id, "surface": if web { "gui/web" } else { surface }, "contractRef": "approved-plan:goal",
            "invocation": format!("Exercise surface {surface} against the approved contract"), "verdict": "passed", "artifactRefs": linked,
        }));
        contract_coverage.push(json!({
            "id": format!("contract-{n}"), "contractRef": "approved-plan:goal",
            "obligation": format!("The completed story satisfies the approved contract on surface {surface}"), "status": "covered",
            "surfaceEvidenceRefs": [surface_id], "adversarialCaseRefs": ["case-invalid-input"],
        }));
    }
    let placeholder = "sha256:replace-with-frozen-source-hash";
    json!({
        "architectReview": {
            "architectureStatus": "CLEAR", "productStatus": "CLEAR", "codeStatus": "CLEAR", "recommendation": "APPROVE",
            "evidence": "architect reviewed architecture, product behavior, and code changes", "commands": ["architect-review"], "blockers": [],
        },
        "executorQa": {
            "status": "passed", "e2eStatus": "passed", "redTeamStatus": "passed", "evidence": "executor built and ran e2e plus red-team QA suite",
            "e2eCommands": ["bun test:e2e"], "redTeamCommands": ["bun test:red-team"], "artifactRefs": artifact_refs, "contractCoverage": contract_coverage,
            "surfaceEvidence": surface_evidence,
            "adversarialCases": [{
                "id": "case-invalid-input", "contractRef": "approved-plan:goal", "scenario": "Submit invalid or boundary input through the user-facing surface",
                "expectedBehavior": "The implementation rejects or handles the case according to the approved contract", "verdict": "passed", "artifactRefs": ["adversarial-report"],
            }],
            "blockers": [],
        },
        "criticReview": {"verdict": "OKAY", "evidence": "critic approved final aggregate", "blockers": []},
        "iteration": {
            "status": "passed", "evidence": "no verification findings remain after steering iterations", "fullRerun": true,
            "reviewCohort": {
                "reviewGeneration": 1, "sourceHash": placeholder, "joined": true,
                "lanes": {
                    "cleaner": {"status": "passed", "sourceHash": placeholder, "evidence": "cleaner clean", "blockers": []},
                    "architect": {"status": "CLEAR", "sourceHash": placeholder, "evidence": "architect clear", "blockers": []},
                    "qa": {"status": "passed", "sourceHash": placeholder, "evidence": "qa passed", "blockers": []},
                },
            },
            "rerunCommands": ["bun test:e2e", "bun test:red-team"], "blockers": [],
        },
    })
}

/// 원본 `latestJoinedCohortSourceHash`: 완료 체크포인트의 `iteration.reviewCohort` 중 세대가 가장 큰(같으면 나중) 것.
pub(super) fn latest_cohort_source_hash(ledger: &[Value]) -> Option<String> {
    let mut latest: Option<(f64, String)> = None;
    for e in ledger {
        if str_of(e, "event") != Some("goal_checkpointed") || str_of(e, "status") != Some("complete") {
            continue;
        }
        let Some(cohort) = e.pointer("/qualityGateJson/iteration/reviewCohort").filter(|c| c.is_object()) else { continue };
        let (Some(generation), Some(hash)) = (cohort.get("reviewGeneration").and_then(Value::as_f64), str_of(cohort, "sourceHash").map(str::trim).filter(|s| !s.is_empty())) else { continue };
        if latest.as_ref().is_none_or(|(g, _)| generation >= *g) {
            latest = Some((generation, hash.to_string()));
        }
    }
    latest.map(|(_, h)| h)
}

fn pretty(v: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default())
}

/// `quality-gate` 갈래.
pub(super) fn run(store: &Store, paths: &Paths, args: &[String], json_out: bool) -> Result<String, Stop> {
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let sub = positional.get(1).map(|s| s.as_str());
    match sub {
        Some("source-hash") => {
            let cs = ug_change_set::compute(&store.cwd)?;
            let Some(hash) = cs.source_hash() else {
                return Err(Stop::Fail("Unable to compute an authoritative source hash: change-set capture is incomplete, untrusted, or contains unknown-status paths.".into()));
            };
            if !json_out {
                return Ok(format!("{hash}\n"));
            }
            let mut m = serde_json::Map::new();
            m.insert("sourceHash".into(), json!(hash));
            for (k, v) in [("baseRef", &cs.base_ref), ("mergeBase", &cs.merge_base), ("headRef", &cs.head_ref)] {
                if let Some(v) = v {
                    m.insert(k.into(), json!(v));
                }
            }
            m.insert("pathCount".into(), json!(cs.paths.len()));
            Ok(pretty(&Value::Object(m)))
        }
        Some("lane-selection") => {
            let cs = ug_change_set::compute(&store.cwd)?;
            let plan = read_plan(paths).ok().flatten();
            let ledger = read_ledger(paths).ok();
            let hash = cs.source_hash();
            let input = ApplicabilityInput {
                change_set: Some(&cs),
                required_goals: plan.as_ref().map(|p| p.goals.iter().filter(|g| gstatus(g) != "superseded").count()),
                has_open_review_blockers: plan.as_ref().is_some_and(|p| p.goals.iter().any(|g| gstatus(g) == "review_blocked")),
                latest_cohort_source_hash: ledger.as_deref().and_then(latest_cohort_source_hash),
                current_source_hash: hash.clone(),
                authoritative_source_hash: hash.clone(),
            };
            let a = ug_change_set::applicability(&input);
            if !json_out {
                let omitted = a.omitted_lanes();
                return Ok(format!("riskClass={} omittedLanes={}\n", a.risk_class(), if omitted.is_empty() { "(none)".to_string() } else { omitted.join(",") }));
            }
            let mut m = serde_json::Map::new();
            m.insert("validationLaneSelection".into(), a.lane_selection());
            m.insert("basisUnchanged".into(), json!(a.basis_unchanged));
            if let Some(h) = hash {
                m.insert("sourceHash".into(), json!(h));
            }
            Ok(pretty(&Value::Object(m)))
        }
        Some("init") => {
            let Some(out) = super::flag_value(args, "--out").filter(|o| !o.trim().is_empty()) else {
                return Err(Stop::Fail("quality-gate init requires --out <path>".into()));
            };
            let surfaces = flag_values(args, "--surface");
            let resolved = crate::workflow_state::ralplan::normalize(&store.cwd.join(out));
            if let Some(parent) = resolved.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(&resolved, pretty(&init_template(&surfaces))).map_err(|e| e.to_string())?;
            let shown = display(&resolved);
            if json_out {
                let listed: Vec<&str> = if surfaces.is_empty() { vec!["web"] } else { surfaces };
                return Ok(pretty(&json!({"ok": true, "out": shown, "surfaces": listed})));
            }
            Ok(format!("Wrote quality-gate template to {shown}\n"))
        }
        Some("validate") => super::complete::validate_cli(store, paths, args, json_out),
        other => Err(Stop::Fail(format!("Unknown gjc ultragoal quality-gate subcommand: {}; supported: init, source-hash, lane-selection, validate", other.unwrap_or("(missing)")))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 표면_값은_대시로_시작하면_건너뛴다() {
        let args: Vec<String> = ["--surface", "cli", "--surface", "--json", "--surface", "api"].iter().map(|s| s.to_string()).collect();
        assert_eq!(flag_values(&args, "--surface"), vec!["cli", "api"]);
    }

    #[test]
    fn 틀은_표면마다_증거를_만든다() {
        let t = init_template(&[" CLI ", "web", "CLI", "other"]);
        let ids: Vec<&str> = t.pointer("/executorQa/artifactRefs").and_then(Value::as_array).unwrap().iter().filter_map(|r| r.get("id").and_then(Value::as_str)).collect();
        assert_eq!(ids, vec!["adversarial-report", "cli-replay-1", "browser-run-2", "gui-screenshot-2", "surface-evidence-3"]);
        assert_eq!(t.pointer("/executorQa/surfaceEvidence/1/surface"), Some(&json!("gui/web")));
    }
}
