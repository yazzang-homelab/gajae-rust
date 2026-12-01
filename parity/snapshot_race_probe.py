#!/usr/bin/env python3
"""원본 gjc의 조회 스냅샷 경합(패치 0007)을 실제 실행 파일로 보고, 브리지의 다시 보내기가 그것을 넘기는지 확인한다.

사용법: snapshot_race_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일> [쉬는 시간(초), 기본 930]

경합의 조건(원본 `sdk/host/query/revision-store.ts`, `handlers.ts:764-776`):
  1. 어떤 조회의 옛 결과 스냅샷이 만료돼 있다(마지막으로 쓴 지 15분).
  2. 그 조회가 다시 와서 같은 내용의 조각 파일을 쓰고, 아직 참조를 잡지 않았다.
  3. 그 사이에 여러 쪽으로 나뉘는 다른 조회가 다음 쪽 커서를 받으면서 만료된 스냅샷을 치운다.
한 세션에서 조건 1은 15분에 한 번만 만들 수 있으므로, 세션을 여럿 띄워 저마다 다른 시차로 한 번씩 본다.
세션마다: 큰 diff가 있는 git 저장소에서 `diff.list_files`(여러 쪽)를 먼저 보내고, 작은 조회 여섯을 시차를 두고 보낸다.
탐침(`examples/probe`)은 브리지의 `Host::query`를 쓰므로, 호스트가 스냅샷 파일을 잃으면 "다시 보냅니다"를 적고 다시 보낸다.
"""
import os, shutil, subprocess, sys, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
REST = int(sys.argv[4]) if len(sys.argv) > 4 else 930
HOME, PORT, SESSIONS = "/tmp/snap-race", 18799, 6
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")
PAGED = "diff.list_files"
SMALL = ["Q11", "todo.list", "queue.messages.list", "runtime.jobs.list", "usage.get", "session.metadata"]
work = lambda i: f"/tmp/snap-race-work-{i}"
tmux = lambda i: f"snap-race-{i}"


def git(cwd, *args):
    subprocess.run(["git", "-c", "user.name=probe", "-c", "user.email=probe@example.invalid", *args], cwd=cwd, check=True, stdout=subprocess.DEVNULL)


def one(cwd, query):
    got = subprocess.run([f"{EX}/probe", cwd, "query", query], env=ENV, capture_output=True, text=True)
    return got.stdout + got.stderr


def burst(i, first_ms, step_ms):
    """`diff.list_files`를 보내고, 작은 조회들을 `first_ms`부터 `step_ms` 간격으로 보낸다."""
    outputs = {}

    def run(query, delay):
        time.sleep(delay / 1000)
        outputs[query] = one(work(i), query)

    threads = [threading.Thread(target=run, args=(PAGED, 0))] + [threading.Thread(target=run, args=(q, first_ms + k * step_ms)) for k, q in enumerate(SMALL)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    lost = sorted(q for q, o in outputs.items() if "다시 보냅니다" in o)
    failed = {q: o.strip()[:160] for q, o in outputs.items() if " ok " not in o}
    paged_ms = outputs[PAGED].split()[1] if outputs[PAGED].split()[1:] else "?"
    return lost, failed, paged_ms


def all_sessions(label, notes):
    lost_total, failed_total = 0, 0
    for i in range(SESSIONS):
        # `diff.list_files`는 보내고 약 80ms 안에 끝난다(실측). 그 안을 세션마다 5ms씩 어긋나게 덮는다.
        first = 5 * i
        lost, failed, paged_ms = burst(i, first, 12)
        lost_total += len(lost); failed_total += len(failed)
        notes.append(f"  세션 {i}: 작은 조회를 {first}ms부터 12ms 간격으로, {PAGED} {paged_ms}. 스냅샷 파일을 잃어 다시 보낸 조회 {lost}, 끝내 실패 {failed}")
        time.sleep(0.5)
    notes.append(f"{label}: 세션 {SESSIONS}개 x 조회 {1 + len(SMALL)}개, 다시 보낸 조회 {lost_total}개, 끝내 실패 {failed_total}개")


for i in range(SESSIONS):
    subprocess.run(["tmux", "kill-session", "-t", f"={tmux(i)}"], stderr=subprocess.DEVNULL)
shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
models = f"{HOME}/agent/models.yml"
content = open(models).read()
open(models, "w").write(e2e_images.set_models(content, PORT))
mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"])
time.sleep(0.5)
for i in range(SESSIONS):
    # 바뀐 줄이 많은 저장소: 파일 40개, diff 약 0.7MB(조회 한도 1MiB 아래).
    shutil.rmtree(work(i), ignore_errors=True); os.makedirs(work(i))
    git(work(i), "init", "-q")
    for n in range(40):
        open(f"{work(i)}/f{n}.txt", "w").write("".join(f"{n}번 파일의 {k}번째 줄\n" for k in range(300)))
    git(work(i), "add", "-A"); git(work(i), "commit", "-q", "-m", "처음")
    for n in range(40):
        open(f"{work(i)}/f{n}.txt", "w").write("".join(f"{n}번 파일의 고친 {k}번째 줄\n" for k in range(300)))
    subprocess.run(["tmux", "new-session", "-d", "-s", tmux(i), "-x", "160", "-y", "50", "-c", work(i),
                    f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"], check=True)
notes = [f"gjc: {subprocess.run([GJC, '--version'], capture_output=True, text=True).stdout.strip()}, 쉬는 시간 {REST}초, 작업 폴더 {work(0)} 등(zfs)"]
try:
    time.sleep(12)
    warm = [one(work(i), q) for i in range(SESSIONS) for q in [PAGED, *SMALL]]
    notes.append(f"처음 한 번씩: 성공 {sum(' ok ' in o for o in warm)}/{len(warm)}, {PAGED} 예: {warm[0].strip()[:120]}")
    all_sessions("쉬지 않고(만료된 스냅샷 없음, 비교용)", notes)
    open(OUT, "w").write("\n".join(notes) + "\n")
    until = time.time() + REST
    while time.time() < until:
        time.sleep(5)
    all_sessions("만료 뒤", notes)
    all_sessions("바로 이어서(비교용)", notes)
finally:
    for i in range(SESSIONS):
        subprocess.run(["tmux", "kill-session", "-t", f"={tmux(i)}"], stderr=subprocess.DEVNULL)
    mock.terminate()
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"])
    open(OUT, "w").write("\n".join(notes) + "\n완료\n")
