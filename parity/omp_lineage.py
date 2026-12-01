#!/usr/bin/env python3
"""gjc 0.20.0 소스 파일마다 oh-my-pi 계보를 판정한다.

비교 지점은 POINTS(fork=v15.3.2 갈라진 지점, a85=Rust 재동기화 고정점, head=최신).
판정(파일 단위, 상표 이름을 맞춘 뒤 비어 있지 않은 줄의 다중집합 A=gjc, B=omp):
  share = |A∩B|/|A| (gjc 파일 중 omp에서 온 비율), kept = |A∩B|/|B| (omp 파일이 남은 비율).
  same: share·kept ≥ 0.98, omp-based: share ≥ 0.5, omp-extended: kept ≥ 0.5(omp 파일을 거의 다 품고 gjc가 크게 키움,
  예: session-manager.ts omp 3.3k줄 → gjc 24k줄), mixed: share ≥ 0.15, 그 밖이나 짝 없음 = gjc-only.
짝 찾기: 같은 상대 경로 → 크레이트 이름 바꿈(pi-X → X 등) → 파일 이름이 유일하게 맞는 경우.

사용: omp_lineage.py <gjc 루트> <출력 csv> <출력 요약 md> fork=<트리> a85=<트리> head=<트리>
"""
import collections
import csv
import os
import re
import sys

EXTS = {".ts", ".tsx", ".rs", ".md", ".json", ".toml", ".yml", ".yaml", ".js", ".sublime-syntax", ".txt", ".sh", ".py"}
SKIP_DIRS = {"node_modules", "target", "dist", ".git", "fixtures-large"}

BRAND = [
    (re.compile(r"@oh-my-pi/pi-"), "@gajae-code/"),
    (re.compile(r"@oh-my-pi/"), "@gajae-code/"),
    (re.compile(r"oh-my-pi"), "gajae-code"),
    (re.compile(r"\bOMP_"), "GJC_"),
    (re.compile(r"\bomp\b"), "gjc"),
    (re.compile(r"\bOMP\b"), "GJC"),
    (re.compile(r"\.omp\b"), ".gjc"),
    (re.compile(r"\bpi_(natives|shell|edit|ast|vfs|walker|iso|diff)\b"), r"pi_\1"),
]


def norm_lines(path):
    try:
        with open(path, encoding="utf-8", errors="ignore") as f:
            text = f.read()
    except OSError:
        return None
    for rx, rep in BRAND:
        text = rx.sub(rep, text)
    out = collections.Counter()
    for line in text.splitlines():
        s = line.strip()
        if s:
            out[s] += 1
    return out


def overlap(a, b):
    """(share, kept, 겹친 줄 수)."""
    if a is None or b is None:
        return 0.0, 0.0, 0
    na, nb = sum(a.values()), sum(b.values())
    if na == 0 or nb == 0:
        return (1.0, 1.0, 0) if na == nb else (0.0, 0.0, 0)
    inter = sum((a & b).values())
    return inter / na, inter / nb, inter


def walk(root):
    files = []
    for top in ("packages", "crates"):
        base = os.path.join(root, top)
        if not os.path.isdir(base):
            continue
        for dp, dn, fn in os.walk(base):
            dn[:] = [d for d in dn if d not in SKIP_DIRS]
            for f in fn:
                if os.path.splitext(f)[1] in EXTS:
                    files.append(os.path.relpath(os.path.join(dp, f), root))
    return files


CRATE_HEAD = {
    "pi-ast": "ast", "pi-diff": "diff", "pi-edit": "edit", "pi-iso": "iso", "pi-natives": "natives",
    "pi-shell": "shell", "pi-vfs": "vfs", "pi-walker": "walker", "brush-builtins-vendored": "builtins",
    "brush-core-vendored": "vendor/brush-core",
}
CRATE_A85 = {"brush-builtins-vendored": "pi-builtins", "brush-core-vendored": "vendor/brush-core"}


def candidates(rel, crate_map):
    yield rel
    parts = rel.split("/")
    if parts[0] == "crates" and len(parts) > 2 and parts[1] in crate_map:
        yield "/".join(["crates", crate_map[parts[1]]] + parts[2:])


def classify(share, kept):
    if share >= 0.98 and kept >= 0.98:
        return "same"
    if share >= 0.5:
        return "omp-based"
    if kept >= 0.5:
        return "omp-extended"
    if share >= 0.15:
        return "mixed"
    return "gjc-only"


def best(rel, root, index, by_name, crate_map, src):
    for c in candidates(rel, crate_map):
        if c in index:
            return c, overlap(src, norm_lines(os.path.join(root, c)))
    name = os.path.basename(rel)
    hits = by_name.get(name, [])
    if len(hits) == 1 and name not in {"index.ts", "mod.rs", "lib.rs", "main.rs", "types.ts", "package.json", "Cargo.toml", "README.md", "CHANGELOG.md", "utils.ts"}:
        c = hits[0]
        return c, overlap(src, norm_lines(os.path.join(root, c)))
    return "", (0.0, 0.0, 0)


POINTS = [
    ("fork", {}, "oh-my-pi v15.3.2(7acc631, 2026-05-25) — gjc가 갈라진 지점(gjc ai·tui CHANGELOG의 마지막 상속 버전)"),
    ("a85", CRATE_A85, "oh-my-pi a85bd522(18.3.1, 2026-09-25) — gjc가 Rust 크레이트를 다시 맞춘 고정점"),
    ("head", CRATE_HEAD, "oh-my-pi 최신 — 재사용 후보가 지금도 살아 있는지"),
]


def main():
    gjc, out_csv, out_md = sys.argv[1:4]
    roots = dict(a.split("=", 1) for a in sys.argv[4:])
    gfiles = walk(gjc)
    idx, names = {}, {}
    for key, _, _ in POINTS:
        fl = walk(roots[key])
        idx[key] = set(fl)
        bn = collections.defaultdict(list)
        for f in fl:
            bn[os.path.basename(f)].append(f)
        names[key] = bn
    header = ["gjc_path", "lines", "origin", "omp_lines", "class"]
    for key, _, _ in POINTS:
        header += [f"{key}_path", f"{key}_share", f"{key}_kept", f"{key}_class"]
    rows = []
    for rel in sorted(gfiles):
        src = norm_lines(os.path.join(gjc, rel))
        nlines = sum(src.values()) if src else 0
        per = {}
        cols = []
        for key, cmap, _ in POINTS:
            path, (sh, kp, inter) = best(rel, roots[key], idx[key], names[key], cmap, src)
            per[key] = (path, sh, kp, inter)
            cols += [path, f"{sh:.3f}", f"{kp:.3f}", classify(sh, kp) if path else "gjc-only"]
        # 귀속: 갈라진 지점과 Rust 재동기화 지점 중 더 많이 겹친 쪽.
        origin = max(("fork", "a85"), key=lambda k: per[k][3])
        _, sh, kp, inter = per[origin]
        cls = classify(sh, kp) if per[origin][0] else "gjc-only"
        rows.append([rel, nlines, origin if cls != "gjc-only" else "", inter if cls != "gjc-only" else 0, cls] + cols)
    with open(out_csv, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(header)
        w.writerows(rows)

    def group(rel):
        p = rel.split("/")
        if p[0] == "packages" and len(p) > 3 and p[2] == "src":
            return "/".join(p[:4]) if len(p) > 4 else "/".join(p[:3])
        return "/".join(p[:3]) if p[0] == "packages" and len(p) > 3 else "/".join(p[:2])

    agg = collections.defaultdict(collections.Counter)
    for r in rows:
        if not r[0].endswith((".ts", ".tsx", ".rs")):
            continue
        g = group(r[0])
        agg[g][r[4]] += r[1]
        agg[g]["_omp"] += r[3]
        agg[g]["_total"] += r[1]
        if r[2]:
            agg[g]["_" + r[2]] += r[3]
    tot = collections.Counter()
    for g in agg:
        tot.update(agg[g])
    src_tot = collections.Counter()
    for g in agg:
        if "/src" in g or g.startswith("crates/"):
            src_tot.update(agg[g])
    lines = [
        "# gjc 0.20.0 ↔ oh-my-pi 계보 지도 (코드 줄 기준, `.ts/.tsx/.rs`)",
        "",
        "생성: `python3 -B parity/omp_lineage.py upstream appclone/recon/omp-lineage.csv appclone/recon/omp-lineage.md fork=<v15.3.2 트리> a85=<a85bd522 트리> head=<최신 트리>`.",
        "",
        "비교 지점:",
    ] + [f"- `{k}`: {d}" for k, _, d in POINTS] + [
        "",
        "파일 판정: 상표 이름(oh-my-pi·omp·OMP_)을 gjc 이름으로 맞춘 뒤 비어 있지 않은 줄 다중집합으로 share=|gjc∩omp|/|gjc|, kept=|gjc∩omp|/|omp|. same(둘 다 ≥0.98)·omp-based(share ≥0.5)·omp-extended(kept ≥0.5: omp 파일을 거의 다 품고 gjc가 크게 키움)·mixed(share ≥0.15)·gjc-only. 귀속 지점은 fork·a85 중 겹친 줄이 많은 쪽. 'omp 줄'은 그 겹친 줄 수의 합이다.",
        "한계: 줄 단위 근사다. 공통 관용구(`}`·import 줄)가 겹침을 약간 부풀리고, 파일을 쪼개거나 합친 경우는 짝을 못 찾아 gjc-only로 잡힌다.",
        "",
        f"전체 {tot['_total']}줄 중 omp 줄 {tot['_omp']}({100*tot['_omp']/tot['_total']:.0f}%; fork 귀속 {tot['_fork']}·a85 귀속 {tot['_a85']}). 소스만(src·crates) {src_tot['_total']}줄 중 {src_tot['_omp']}({100*src_tot['_omp']/max(1,src_tot['_total']):.0f}%).",
        f"파일 판정별 줄: same {tot['same']} · omp-based {tot['omp-based']} · omp-extended {tot['omp-extended']} · mixed {tot['mixed']} · gjc-only {tot['gjc-only']}",
        "",
        "|묶음|줄|omp 줄 비율|same|omp-based|omp-extended|mixed|gjc-only|",
        "|---|---|---|---|---|---|---|---|",
    ]
    for g in sorted(agg, key=lambda k: -agg[k]["_total"]):
        c = agg[g]
        if c["_total"] < 200:
            continue
        lines.append(f"|{g}|{c['_total']}|{100*c['_omp']/c['_total']:.0f}%|{c['same']}|{c['omp-based']}|{c['omp-extended']}|{c['mixed']}|{c['gjc-only']}|")
    with open(out_md, "w") as f:
        f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
