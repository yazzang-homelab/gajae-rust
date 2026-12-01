"""state_cli 울트라골 완료 시나리오용 품질 게이트 만들기.

`python3 ug_mkgate.py OUT [변형...]` — 시험 대상 바이너리(`$GJC_BIN`)의 `quality-gate init`과
`source-hash`로 실제 원본 해시가 든 게이트를 만들고, 산출물 파일을 `artifacts/`에 쓴다.
`artifacts/`와 게이트 파일은 `.gitignore`로 원본 해시에서 빠져 있어야 한다.
"""
import json
import os
import subprocess
import sys

BIN = os.environ["GJC_BIN"]
if sys.argv[1] == "--tamper":  # --tamper 목표번호 경로 값: goals.json 한 칸 바꾸기
    path = ".gjc/_session-t-sess-1/ultragoal/goals.json"
    doc = json.load(open(path))
    node = doc["goals"][int(sys.argv[2])]
    *parents, last = sys.argv[3].split(".")
    for k in parents:
        node = node[k]
    node[last] = sys.argv[4]
    json.dump(doc, open(path, "w"), indent=2)
    raise SystemExit(0)
out = sys.argv[1]
muts = sys.argv[2:]


def gjc(*a):
    return subprocess.run([BIN, "ultragoal", *a], capture_output=True, text=True, timeout=60)


subprocess.run([BIN, "ultragoal", "quality-gate", "init", "--out", out, "--surface", "api"], capture_output=True, timeout=60)
gate = json.load(open(out))
src = json.loads(gjc("quality-gate", "source-hash", "--json").stdout or "{}").get("sourceHash") or "sha256:none"
cohort = gate["iteration"]["reviewCohort"]
cohort["sourceHash"] = src
for lane in cohort["lanes"].values():
    lane["sourceHash"] = src
os.makedirs("artifacts", exist_ok=True)
for ref in gate["executorQa"]["artifactRefs"]:
    with open(ref["path"], "w") as f:
        f.write("report output\n" * 4)
for m in muts:
    if m == "no-critic":
        gate.pop("criticReview")
    elif m == "critic-iterate":
        gate["criticReview"]["verdict"] = "ITERATE"
    elif m == "arch-reject":
        gate["architectReview"]["recommendation"] = "REJECT"
        gate["architectReview"]["blockers"] = ["b"]
    elif m == "no-iteration":
        gate.pop("iteration")
    elif m == "legacy":
        gate["codeReview"] = {"status": "passed"}
    elif m == "gen2":
        cohort["reviewGeneration"] = 2
    elif m == "stale-hash":
        cohort["sourceHash"] = "sha256:old"
    elif m == "lane-low":
        sel = json.loads(gjc("quality-gate", "lane-selection", "--json").stdout or "{}").get("validationLaneSelection", {})
        gate["validationLaneSelection"] = {"riskClass": sel.get("riskClass"), "reasons": sel.get("reasons"), "omittedLanes": sel.get("omittedLanes")}
    elif m == "lane-bogus":
        gate["validationLaneSelection"] = {"riskClass": "medium", "reasons": [], "omittedLanes": []}
    elif m == "lane-qa":
        gate["validationLaneSelection"] = {"riskClass": "low", "reasons": [], "omittedLanes": ["qa"]}
    elif m == "deferred":
        gate = {"deferredToBatch": {"targetedVerification": {"status": "passed", "commands": ["t"], "evidence": "e"}}}
    elif m == "deferred-lanes":
        gate["deferredToBatch"]["ranLanes"] = ["targetedVerification", "architectReview"]
    elif m == "deferred-hash":
        gate["deferredToBatch"]["changeSet"] = {"changeSetHash": "sha256:x"}
    elif m == "close":
        gate["validationBatchClose"] = {"coverageEvidence": "union covered"}
    elif m == "close-bad":
        gate["validationBatchClose"] = {"coverageEvidence": "c", "memberIds": ["G002"]}
    elif m == "no-artifact":
        os.remove(gate["executorQa"]["artifactRefs"][1]["path"])
    elif m == "array":
        gate = []
    else:
        raise SystemExit("unknown mutation " + m)
with open(out, "w") as f:
    json.dump(gate, f, indent=2)
