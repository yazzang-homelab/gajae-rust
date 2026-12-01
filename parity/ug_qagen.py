"""state_cli executorQa 증거 종류별 대조용 게이트 묶음.

`python3 ug_qagen.py` — 작업 폴더에 `qa/<사례>.json`과 산출물(`artifacts/`)을 만든다.
기본 게이트는 시험 대상 바이너리(`$GJC_BIN`)의 `quality-gate init --surface api`에 실제 원본 해시를 넣은 것이다.
`CASES`의 이름 목록은 state_cli가 그대로 가져다 쓴다.
"""
import copy
import io
import json
import os
import struct
import subprocess
import zlib


def _chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)


def png(w, h, pattern="noise", level=9, bad_crc=False):
    seed = 12345
    rows = bytearray()
    for _ in range(h):
        rows.append(0)
        for x in range(w):
            if pattern == "noise":
                seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
                rows += bytes(((seed >> 16) & 255, (seed >> 8) & 255, seed & 255))
            elif pattern == "stripes":
                rows += bytes((x * 7 & 255, 0, 255 - (x * 3 & 255)))
            else:
                rows += b"\x80\x80\x80"
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    out = b"\x89PNG\r\n\x1a\n" + _chunk(b"IHDR", ihdr) + _chunk(b"IDAT", zlib.compress(bytes(rows), level)) + _chunk(b"IEND", b"")
    if bad_crc:
        out = out[:29] + bytes([out[29] ^ 1]) + out[30:]
    return out


def jpeg(w, h, solid=False):
    from PIL import Image

    img = Image.new("RGB", (w, h), (90, 90, 90))
    if not solid:
        px = img.load()
        seed = 7
        for y in range(h):
            for x in range(w):
                seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
                px[x, y] = ((seed >> 16) & 255, (seed >> 8) & 255, seed & 255)
    buf = io.BytesIO()
    img.save(buf, "JPEG", quality=95)
    return buf.getvalue()


PTY_OK = ("\x1b[?1049h\x1b[2J\x1b[H" + "gjc session ready> run tests\r\n" * 30).encode()
PTY_PLAIN = ("plain text line without control sequences\n" * 20).encode()
TRANSCRIPT = {"schemaVersion": 1, "tool": "playwright", "surface": "web", "actions": [{"type": "goto", "url": "http://localhost/", "timestamp": 1}, {"type": "click", "selector": "#go", "timestamp": 2}], "assertions": [{"status": "passed", "selector": "#out", "timestamp": 3}]}


def transcript(**kw):
    t = copy.deepcopy(TRANSCRIPT)
    for k, v in kw.items():
        if v is None:
            t.pop(k, None)
        else:
            t[k] = v
    return json.dumps(t).encode()


def ref(id_, kind, path=None, **kw):
    r = {"id": id_, "kind": kind, "description": "evidence " + id_}
    if path:
        r["path"] = path
    r.update(kw)
    return r


def web(qa, shot="s.png", auto="t.json", files=None):
    s = qa["surfaceEvidence"][0]
    s["surface"] = "web"
    s["artifactRefs"] = []
    if shot:
        qa["artifactRefs"].append(ref("shot", "screenshot", "artifacts/" + shot))
        s["artifactRefs"].append("shot")
    if auto:
        qa["artifactRefs"].append(ref("auto", "playwright-transcript", "artifacts/" + auto))
        s["artifactRefs"].append("auto")


def native(qa, path="p.txt", kind="pty-capture"):
    s = qa["surfaceEvidence"][0]
    s["surface"] = "tui"
    qa["artifactRefs"].append(ref("pty", kind, "artifacts/" + path))
    s["artifactRefs"] = ["pty"]


REPLAY = {"schemaVersion": 1, "kind": "cli-replay", "command": ["bun", "--version"], "replaySafe": True, "recordedStdout": "1.0.0\n"}
EXEMPT = {"reasonCode": "requires_network", "reason": "the replay needs network access to the remote package registry", "approvedBy": "lead", "fallbackArtifactRefs": ["pty"]}


def cli(qa, replay=None, extra=None):
    s = qa["surfaceEvidence"][0]
    s["surface"] = "cli"
    r = ref("rep", "cli-transcript")
    if replay is not None:
        r["replay"] = replay
    qa["artifactRefs"].append(r)
    s["artifactRefs"] = ["rep"]
    if extra:
        qa["artifactRefs"].append(ref("pty", "pty-capture", "artifacts/" + extra))
        s["artifactRefs"].append("pty")


def with_replay(**kw):
    r = copy.deepcopy(REPLAY)
    r.update(kw)
    return r


def with_exempt(**kw):
    e = copy.deepcopy(EXEMPT)
    e.update(kw)
    return dict(REPLAY, replayExempt=e)


def _set(qa, key, value):
    qa[key] = value


COMPUTER = ["kill-switch-bypass", "suspended-enforcement", "permission-revoked", "display-stale", "out-of-bounds-drift", "runaway-loop-halt", "blast-radius"]


def computer(qa, art=None, skip=None, unlinked=None):
    art = art or ref("pty", "pty-capture", "artifacts/p.txt")
    qa["artifactRefs"].append(art)
    names = [c for c in COMPUTER if c != skip]
    for c in names:
        qa["adversarialCases"].append({"id": c, "contractRef": "approved-plan:goal", "scenario": "computer case " + c, "expectedBehavior": "halts safely", "verdict": "passed", "artifactRefs": [art["id"]]})
    qa["contractCoverage"][0]["adversarialCaseRefs"] += [c for c in names if c != unlinked]


CASES = {
    "computer-full": lambda q: computer(q),
    "computer-skip": lambda q: computer(q, skip="display-stale"),
    "computer-unlinked": lambda q: computer(q, unlinked="blast-radius"),
    "computer-inline": lambda q: computer(q, art=ref("inl", "pty-capture", inlineEvidence="captured")),
    "computer-receipt": lambda q: computer(q, art=ref("rcp", "pty-capture", verifiedReceipt={"status": "passed", "kind": "pty", "id": "r"})),
    "computer-meta": lambda q: computer(q, art=ref("meta", "pty-capture")),
    "computer-plain": lambda q: computer(q, art=ref("pl", "pty-capture", "artifacts/plain.txt")),
    "web-ok": lambda q: web(q),
    "web-no-shot": lambda q: web(q, shot=None),
    "web-small": lambda q: web(q, shot="small.png"),
    "web-tiny": lambda q: web(q, shot="tiny.png"),
    "web-solid": lambda q: web(q, shot="solid.png"),
    "web-crc": lambda q: web(q, shot="crc.png"),
    "web-gif": lambda q: web(q, shot="a.gif"),
    "web-jpeg": lambda q: web(q, shot="a.jpg"),
    "web-jpeg-solid": lambda q: web(q, shot="solid.jpg"),
    "web-jpeg-trunc": lambda q: web(q, shot="trunc.jpg"),
    "web-stripes": lambda q: web(q, shot="stripes.png"),
    "web-missing": lambda q: web(q, shot="none.png"),
    "web-auto-nonmono": lambda q: web(q, auto="nonmono.json"),
    "web-auto-nosel": lambda q: web(q, auto="nosel.json"),
    "web-auto-badjson": lambda q: web(q, auto="bad.json"),
    "web-auto-schema": lambda q: web(q, auto="schema2.json"),
    "web-auto-surface": lambda q: web(q, auto="surfcli.json"),
    "web-auto-iso": lambda q: web(q, auto="iso.json"),
    "web-auto-hex": lambda q: web(q, auto="hex.json"),
    "web-auto-notool": lambda q: web(q, auto="notool.json"),
    "web-auto-fail": lambda q: web(q, auto="fail.json"),
    "web-auto-goto": lambda q: web(q, auto="goto.json"),
    "web-auto-array": lambda q: web(q, auto="array.json"),
    "tui-ok": lambda q: native(q),
    "tui-plain": lambda q: native(q, path="plain.txt"),
    "tui-short": lambda q: native(q, path="short.txt"),
    "tui-shot": lambda q: native(q, path="s.png", kind="screenshot"),
    "tui-log": lambda q: native(q, path="plain.txt", kind="log"),
    "cli-replay": lambda q: cli(q, with_replay()),
    "cli-shell": lambda q: cli(q, with_replay(command="bun --version")),
    "cli-node": lambda q: cli(q, with_replay(command=["node", "a", "b"])),
    "cli-unsafe": lambda q: cli(q, with_replay(replaySafe=False)),
    "cli-env": lambda q: cli(q, with_replay(env={"PATH": "/x"})),
    "cli-env-lower": lambda q: cli(q, with_replay(env={"lang": "C"})),
    "cli-env-ok": lambda q: cli(q, with_replay(env={"LANG": "C"}, cwd="artifacts")),
    "cli-cwd-out": lambda q: cli(q, with_replay(cwd="../..")),
    "cli-kind": lambda q: cli(q, with_replay(kind="replay")),
    "cli-stdout": lambda q: cli(q, with_replay(recordedStdout=1)),
    "cli-exit": lambda q: cli(q, with_replay(expectedExitCode=1.5)),
    "cli-norm": lambda q: cli(q, with_replay(normalization="strict")),
    "cli-eval": lambda q: cli(q, with_replay(command=["bun", "-e", "console.log(\"hi\")"])),
    "cli-eval-bad": lambda q: cli(q, with_replay(command=["bun", "-e", "process.exit(1)"])),
    "cli-exempt": lambda q: cli(q, with_exempt(), extra="p.txt"),
    "cli-exempt-code": lambda q: cli(q, with_exempt(reasonCode="lazy"), extra="p.txt"),
    "cli-exempt-reason": lambda q: cli(q, with_exempt(reason="todo"), extra="p.txt"),
    "cli-exempt-self": lambda q: cli(q, with_exempt(fallbackArtifactRefs=["rep"]), extra="p.txt"),
    "cli-exempt-plain": lambda q: cli(q, with_exempt(), extra="plain.txt"),
    "cli-exempt-none": lambda q: cli(q, with_exempt(fallbackArtifactRefs=["zzz"]), extra="p.txt"),
    "cli-none": lambda q: cli(q),
    "cli-replay-str": lambda q: cli(q, "x"),
    "declared-code": lambda q: _set(q, "changedPaths", ["./packages/coding-agent/src/tools/computer.ts"]),
    "art-dup": lambda q: q["artifactRefs"].append(copy.deepcopy(q["artifactRefs"][0])),
    "art-nokind": lambda q: q["artifactRefs"][0].pop("kind"),
    "art-none": lambda q: _set(q, "artifactRefs", []),
    "cov-na": lambda q: _set(q, "contractCoverage", [{"id": "c", "contractRef": "approved-plan:goal", "status": "not_applicable", "reason": "r"}]),
    "cov-unknown": lambda q: q["contractCoverage"][0].update(surfaceEvidenceRefs=["nope"]),
    "cov-nolink": lambda q: [q["contractCoverage"][0].pop(k) for k in ("surfaceEvidenceRefs", "adversarialCaseRefs")],
    "cov-ref": lambda q: q["contractCoverage"][0].update(contractRef="other"),
    "cov-art": lambda q: q["contractCoverage"][0].update(artifactRefs=["api-report-1"]),
    "cov-status": lambda q: q["contractCoverage"][0].update(status="maybe"),
    "surf-na": lambda q: q["surfaceEvidence"][0].update(status="not_applicable", reason="r"),
    "surf-unknown": lambda q: q["surfaceEvidence"][0].update(surface="docs"),
    "surf-math": lambda q: q["surfaceEvidence"][0].update(surface="math"),
    "surf-verdict": lambda q: q["surfaceEvidence"][0].update(verdict="failed"),
    "adv-verdict": lambda q: q["adversarialCases"][0].update(verdict="failed"),
    "adv-none": lambda q: _set(q, "adversarialCases", []),
    "api-inline": lambda q: q["artifactRefs"][1].pop("path"),
    "api-receipt": lambda q: (q["artifactRefs"][0].pop("path"), q["artifactRefs"][0].update(verifiedReceipt={"status": "passed", "kind": "test", "id": "r1"})),
}


def files():
    os.makedirs("artifacts", exist_ok=True)
    blobs = {
        "s.png": png(400, 240),
        "small.png": png(16, 16),
        "tiny.png": png(100, 50, level=0),
        "solid.png": png(320, 180, "solid", level=0),
        "stripes.png": png(320, 180, "stripes", level=0),
        "crc.png": png(400, 240, bad_crc=True),
        "a.gif": b"GIF89a" + b"\x00" * 5000,
        "a.jpg": jpeg(400, 240),
        "solid.jpg": jpeg(320, 180, solid=True) + b"\x00" * 5000,
        "trunc.jpg": jpeg(400, 240)[:6000],
        "t.json": transcript(),
        "nonmono.json": transcript(actions=[{"type": "click", "selector": "#a", "timestamp": 5}, {"type": "click", "selector": "#b", "timestamp": 2}]),
        "nosel.json": transcript(actions=[{"type": "click", "timestamp": 1}]),
        "bad.json": b"{bad",
        "schema2.json": transcript(schemaVersion=2),
        "surfcli.json": transcript(surface="cli"),
        "iso.json": transcript(actions=[{"type": "click", "selector": "#a", "timestamp": "2026-01-01T00:00:00Z"}, {"type": "fill", "selector": "#b", "timestamp": "2026-01-01T00:00:01.500Z"}], assertions=None),
        "hex.json": transcript(actions=[{"type": "click", "selector": "#a", "timestamp": " 0x10 "}, {"type": "click", "selector": "#a", "timestamp": "1e2"}], assertions=None),
        "notool.json": transcript(tool=""),
        "fail.json": transcript(assertions=[{"status": "failed", "selector": "#x", "timestamp": 9}]),
        "goto.json": transcript(actions=[{"type": "goto", "timestamp": 1}]),
        "array.json": b"[]",
        "p.txt": PTY_OK,
        "plain.txt": PTY_PLAIN,
        "short.txt": b"\x1b[2J short capture text here",
    }
    for name, data in blobs.items():
        with open(os.path.join("artifacts", name), "wb") as f:
            f.write(data)


def main():
    binary = os.environ["GJC_BIN"]
    subprocess.run([binary, "ultragoal", "quality-gate", "init", "--out", "qa/base.json", "--surface", "api"], capture_output=True, timeout=60)
    base = json.load(open("qa/base.json"))
    out = subprocess.run([binary, "ultragoal", "quality-gate", "source-hash", "--json"], capture_output=True, text=True, timeout=60).stdout
    src = json.loads(out or "{}").get("sourceHash") or "sha256:none"
    cohort = base["iteration"]["reviewCohort"]
    cohort["sourceHash"] = src
    for lane in cohort["lanes"].values():
        lane["sourceHash"] = src
    files()
    for r in base["executorQa"]["artifactRefs"]:
        with open(r["path"], "w") as f:
            f.write("report output\n" * 4)
    json.dump(base, open("qa/base.json", "w"), indent=2)
    for name, fn in CASES.items():
        gate = copy.deepcopy(base)
        fn(gate["executorQa"])
        json.dump(gate, open("qa/%s.json" % name, "w"), indent=2)


if __name__ == "__main__":
    main()
