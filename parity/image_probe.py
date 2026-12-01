#!/usr/bin/env python3
"""세션이 만든 이미지(도구 결과의 이미지)를 호스트의 클라이언트가 어떻게 얻을 수 있는지 본다.

사용법: image_probe.py <gjc 실행 파일> <씨앗 HOME> <결과 파일>
격리된 HOME과 모의 프로바이더로 gjc TUI를 tmux에 띄우고, read 도구로 PNG를 읽는 턴을 돌린 뒤
(1) 능력별 구독자가 받은 프레임, (2) transcript.list·transcript.body·turn.result·session.last_assistant 조회,
(3) 세션 파일에 남은 모양을 적는다. 긴 문자열은 길이와 앞머리만 남긴다.
"""
import glob, json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_images

GJC, SEED, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
HOME, WORK, TMUX, PORT = "/tmp/image-probe", "/tmp/image-probe-work", "image-probe", 18797
EX = f"{ROOT}/gjcn/target/release/examples"
ENV = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")


def shorten(value):
    if isinstance(value, dict):
        return {k: shorten(v) for k, v in value.items()}
    if isinstance(value, list):
        return [shorten(v) for v in value]
    if isinstance(value, str) and len(value) > 160:
        return f"<{len(value)}자> {value[:70]}…"
    return value


subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(SEED, HOME, symlinks=True)
shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
models = f"{HOME}/agent/models.yml"
content = open(models).read()
open(models, "w").write(e2e_images.set_models(content, PORT))
png = e2e_images.picture("PNG", (320, 200), noise=True)
open(f"{WORK}/shot.png", "wb").write(png)
mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"])
time.sleep(0.5)
subprocess.run(["tmux", "new-session", "-d", "-s", TMUX, "-x", "160", "-y", "50", "-c", WORK,
                f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"], check=True)
followers, notes = {}, [f"PNG {len(png)}바이트, base64 {(len(png) + 2) // 3 * 4}자"]
try:
    for label, caps in (("능력 없음", ""), ("turn_stream", "turn_stream")):
        followers[label] = subprocess.Popen([f"{EX}/follow", WORK, "30"], env=dict(ENV, FOLLOW_CAPS=caps, FOLLOW_DUMP="100000000"), stdout=subprocess.PIPE, text=True)
    time.sleep(8)

    def control(operation, payload):
        done = subprocess.run([f"{EX}/control", WORK, operation, json.dumps(payload, ensure_ascii=False)], env=ENV, capture_output=True, text=True)
        notes.append(f"{operation} {json.dumps(payload, ensure_ascii=False)} → {(done.stdout + done.stderr).strip()[:300]}")

    def probe(*args):
        got = subprocess.run([f"{EX}/probe", WORK, *args], env=dict(ENV, PROBE_CAP="100000000", PROBE_ALL="1"), capture_output=True, text=True)
        raw = (got.stdout + got.stderr).strip()
        head, sep, body = raw.partition(" ok ")
        try:
            parsed = json.loads(body)
            notes.append(f"조회 {' '.join(args)} → {head}{sep}{json.dumps(shorten(parsed), ensure_ascii=False)}")
            return parsed
        except ValueError:
            notes.append(f"조회 {' '.join(args)} → {raw[:3000]}")
            return None

    control("turn.prompt", {"text": "그림읽기: shot.png", "clientRef": "img-1"}); time.sleep(8)
    probe("lookup", "turn.result", json.dumps({"kind": "prompt", "clientRef": "img-1"}))
    probe("lookup", "session.last_assistant", "{}")
    listed = probe("query", "transcript.list")
    raw_list = json.dumps(listed, ensure_ascii=False) if listed is not None else ""
    notes.append(f"transcript.list 안의 base64 PNG 앞머리(iVBOR) {raw_list.count('iVBOR')}번, blob:sha256 {raw_list.count('blob:sha256')}번, 전체 {len(raw_list)}자")
    ids = re.findall(r'"(?:id|entryId)":\s*"([^"]+)"', raw_list)
    for entry in dict.fromkeys(ids):
        body = probe("lookup", "transcript.body", json.dumps({"entryId": entry}))
        text = json.dumps(body, ensure_ascii=False) if body is not None else ""
        notes.append(f"  transcript.body {entry}: {len(text)}자, iVBOR {text.count('iVBOR')}번, blob:sha256 {text.count('blob:sha256')}번")
    for path in glob.glob(f"{HOME}/agent/sessions/**/*.jsonl", recursive=True):
        notes.append(f"세션 파일 {path.replace(HOME, '~')} ({os.path.getsize(path)}바이트)")
        for line in open(path):
            if "image" in line:
                notes.append("  " + json.dumps(shorten(json.loads(line)), ensure_ascii=False)[:1500])
    blobs = [p for p in glob.glob(f"{HOME}/agent/**/*", recursive=True) if "blob" in p and os.path.isfile(p)]
    notes.append(f"blob 파일 {len(blobs)}개: " + ", ".join(f"{p.replace(HOME, '~')}({os.path.getsize(p)})" for p in blobs[:6]))
    with open(OUT, "w") as out:
        out.write("== 보낸 제어와 조회\n" + "\n".join(notes) + "\n\n")
        for label, proc in followers.items():
            lines = proc.communicate()[0].splitlines()
            out.write(f"== {label}: {len(lines)}줄\n")
            for line in lines:
                marks = f" [iVBOR {line.count('iVBOR')}번, \"type\":\"image\" {line.count(chr(34) + 'type' + chr(34) + ':' + chr(34) + 'image' + chr(34))}번, blob:sha256 {line.count('blob:sha256')}번, {len(line)}자]" if len(line) > 400 else ""
                out.write((line if len(line) <= 400 else line[:400] + "…") + marks + "\n")
            out.write("\n")
finally:
    for proc in followers.values():
        if proc.poll() is None:
            proc.kill()
    mock.terminate()
    subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
    subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
