#!/usr/bin/env python3
"""V8/JSC .cpuprofile 요약: 자기 시간 상위 함수, 포함 시간 상위 함수, 파일별 자기 시간.

사용법: cpuprofile_top.py <파일.cpuprofile> [--from 초] [--to 초] [--top N] [--under 함수이름]
  --from/--to: 프로파일 시작 기준 구간(초)만 센다.
  --under: 그 이름의 함수가 스택에 있는 표본만 센다(그 함수 아래에서 무엇이 시간을 쓰는지).
시간은 표본 간격(timeDeltas)의 합이다. "(idle)"·"(program)" 은 빼고 '바쁜 시간'으로 센다.
Bun(JSC)의 프로파일에는 쉰 구간의 표본이 없어, 쉰 시간이 그 뒤 첫 표본의 간격에 통째로 붙는다. 그래서 간격 하나를
--cap-ms(기본: 간격 중앙값의 3배)까지만 그 표본의 시간으로 세고 넘는 부분은 쉰 시간으로 센다.
"""
import collections, json, sys

args = sys.argv[1:]
path = args[0]
def opt(name, default=None, cast=str):
    return cast(args[args.index(name) + 1]) if name in args else default
t_from, t_to, top, under = opt("--from", 0.0, float), opt("--to", 1e18, float), opt("--top", 25, int), opt("--under")

prof = json.load(open(path))
_sorted = sorted(prof["timeDeltas"])
cap = opt("--cap-ms", 3 * _sorted[len(_sorted) // 2] / 1e3, float) / 1e3
nodes = {n["id"]: n for n in prof["nodes"]}
parent = {}
for n in prof["nodes"]:
    for c in n.get("children", []):
        parent[c] = n["id"]
def label(n):
    cf = n["callFrame"]
    url = cf.get("url", "")
    short = "/".join(url.split("/")[-3:]) if url else ""
    return f'{cf.get("functionName") or "(anonymous)"} {short}:{cf.get("lineNumber", -1) + 1}'
def file_of(n):
    url = n["callFrame"].get("url", "")
    return "/".join(url.split("/")[-4:]) if url else "(native)"
IDLE = {"(idle)", "(program)", "(garbage collector)"}

self_t, incl_t, file_t = collections.Counter(), collections.Counter(), collections.Counter()
busy = gc = idle = 0.0
t = 0.0
stack_cache = {}
def stack(i):
    if i not in stack_cache:
        out, cur = [], i
        while cur is not None:
            out.append(cur)
            cur = parent.get(cur)
        stack_cache[i] = out
    return stack_cache[i]
for sample, delta in zip(prof["samples"], prof["timeDeltas"]):
    t += delta / 1e6
    if t < t_from or t > t_to:
        continue
    d = delta / 1e6
    if d > cap:
        idle += d - cap
        d = cap
    n = nodes[sample]
    name = n["callFrame"].get("functionName", "")
    if name == "(garbage collector)":
        gc += d
    if name in ("(idle)", "(program)"):
        idle += d
        continue
    ids = stack(sample)
    if under and not any(nodes[i]["callFrame"].get("functionName") == under for i in ids):
        continue
    busy += d
    self_t[label(n)] += d
    file_t[file_of(n)] += d
    seen = set()
    for i in ids:
        key = label(nodes[i])
        if key not in seen:
            seen.add(key)
            incl_t[key] += d

print(f"표본 {len(prof['samples'])}개, 간격 상한 {cap * 1e3:.2f} ms")
print(f"구간 {t_from:.1f}~{min(t_to, t):.1f}초, 바쁜 시간 {busy:.2f}초(GC {gc:.2f}초 포함), 쉰 시간 {idle:.2f}초" + (f", '{under}' 아래만" if under else ""))
for title, counter in (("자기 시간", self_t), ("포함 시간", incl_t), ("파일별 자기 시간", file_t)):
    print(f"\n== {title} 상위 {top} ==")
    for key, value in counter.most_common(top):
        print(f"{value:7.3f}초 {100 * value / busy if busy else 0:5.1f}%  {key}")
