"""인쇄 모드(`-p`)의 파일 명령·프롬프트 템플릿 펼치기와 `/skill:` 호출 대조(원본 print-mode `setSlashCommands(loadSlashCommands(...))`).

file_command_probe.py의 씨앗 파일을 같이 쓰고, 모의 서버가 받은 사용자 글을 견준다. tmux를 쓰지 않는다.
실행: `python3 -B parity/file_command_print_probe.py`(gjcn-work.slice 안에서).
"""
import os, re, sys, json, subprocess, time, shutil
sys.path.insert(0, "/root/tmp/gjc-native/parity")
import tui_screen_probe as P, file_command_probe as F
PORT = 19231
res = {}
for label, exe in (("orig", F.ORIG), ("rust", F.RUST)):
    base = f"/tmp/fcp-{label}"; shutil.rmtree(base, ignore_errors=True)
    home, work = f"{base}/home", f"{base}/work"
    os.makedirs(f"{home}/agent"); os.makedirs(work)
    open(f"{home}/agent/models.yml", "w").write(P.SEED_MODELS % PORT)
    open(f"{home}/agent/config.yml", "w").write(P.SEED_CONFIG)
    for rel, c in F.P.SEED_FILES.items():
        root, _, sub = rel.partition("/"); t = os.path.join(home if root == "home" else work, sub)
        os.makedirs(os.path.dirname(t), exist_ok=True); open(t, "w").write(c)
    log = f"/tmp/fcp-{label}.jsonl"
    if os.path.exists(log): os.remove(log)
    mock = subprocess.Popen([sys.executable, "/root/tmp/gjc-native/parity/tui_mock.py", str(PORT), log], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(0.5)
    env = dict(os.environ, HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", CI="1", GJC_NOTIFY="off")
    out = []
    for msg in ['/greet Bob "Big X"', "/sub:deep a b", "/tpl z", "/init", "/nosuch q", "/skill:demo hi there", "/SKILL:Demo2 up", "/skill:demo a /skill:demo2 b", "/skill:nosuch q", "please /skill:demo now"]:
        r = subprocess.run([exe, "--model", "mock/m", "--no-session", "-p", msg], cwd=work, env=env, capture_output=True, text=True, timeout=120)
        out.append(r.stdout.strip()[:60])
    mock.kill()
    said = [re.sub(r"/tmp/fcp-(orig|rust)", "<base>", json.loads(l).get("said_head", ""))[:300] for l in open(log) if json.loads(l).get("kind") != "title"]
    res[label] = (out, said)
print(json.dumps(res, ensure_ascii=False, indent=1))
print("같음" if res["orig"] == res["rust"] else "다름")
