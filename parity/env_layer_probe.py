"""시작 환경 층 대조 탐침: 원본이 시작할 때 프로세스 환경에 얹는 층을 bash 도구로 본다.

원본 `packages/utils/src/env.ts:203-457`은 다음 순서로 값이 비어 있는 키만 채운다.
프로젝트(cwd) `.env` 층(`.env`·`.env.<NODE_ENV>`·`.env.local`·`.env.<NODE_ENV>.local`, 확장 포함),
에이전트 `.env`, 설정 루트 `.env`, `~/.env`, 홈 셸 rc(`.zshenv`·`.zprofile`·`.zshrc`·`.bash_profile`·`.bashrc`)의 단순 대입이다.

사용: env_layer_probe.py <out.json> <binary>       장면마다 print 한 번씩 돌려 bash 도구 출력을 모은다
      env_layer_probe.py --compare <a.json> <b.json>
정본(`parity/out/*`)은 건드리지 않는다. 임시 폴더는 `/tmp/envlayer-<pid>`.
"""

import json
import os
import shutil
import socket
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
NAMES = [
    "P_ENV", "P_DEV", "P_LOCAL", "P_DEVLOCAL", "P_TEST", "P_PROD", "NODE_ENV", "P_EXP", "P_EXPDEF", "P_ESC", "P_COMMENT", "P_QUOTE",
    "A_ENV", "R_ENV", "H_ENV", "RC_BASH", "RC_ZSH", "RC_PROFILE", "RC_DYN", "RC_SEMI", "RC_COMMENT",
    "ORDER1", "ORDER2", "ORDER3", "ORDER4", "INHERIT_EMPTY", "INHERIT_SET",
    "GJC_SDK_DISABLE", "NODE_TLS_REJECT_UNAUTHORIZED", "GJC_TMUX_LAUNCHED",
]


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def scene_files(home, work, agent, scene):
    """장면별 파일. 공통 층 위에 장면이 바꾸는 것만 다르다."""
    write(f"{work}/.env", "P_ENV=p-env\nORDER1=project\nP_EXP=${P_ENV}-x\nP_EXPDEF=${NOPE:-dflt}\nP_ESC=a\\$b\nP_COMMENT=v # note\nP_QUOTE=\"q v\" tail\nINHERIT_EMPTY=from-project\nINHERIT_SET=from-project\nGJC_SDK_DISABLE=1\nGJC_TMUX_LAUNCHED=1\n")
    write(f"{work}/.env.development", "P_DEV=p-dev\nORDER2=project-dev\n")
    write(f"{work}/.env.local", "P_LOCAL=p-local\n")
    write(f"{work}/.env.development.local", "P_DEVLOCAL=p-devlocal\n")
    write(f"{work}/.env.test", "P_TEST=p-test\n")
    write(f"{work}/.env.production", "P_PROD=p-prod\n")
    write(f"{agent}/.env", "A_ENV=a-env\nORDER1=agent\nORDER2=agent\nORDER3=agent\n")
    write(f"{home}/.gjc/.env", "R_ENV=r-env\nORDER3=root\nORDER4=root\n")
    write(f"{home}/.env", "H_ENV=h-env\nORDER4=home\n")
    write(f"{home}/.bashrc", "# rc\nexport RC_BASH=rc-bash\nRC_DYN=$HOME/x\nexport RC_SEMI='semi';\nRC_COMMENT=c1 # tail\nORDER4=rc\n")
    write(f"{home}/.zshrc", "export RC_ZSH=\"rc zsh\"\n")
    write(f"{home}/.bash_profile", "export RC_PROFILE=rc-profile\n")
    if scene == "node-test":
        return {"NODE_ENV": "test"}
    if scene == "node-prod":
        return {"NODE_ENV": "production"}
    if scene == "home-is-cwd":
        return {"__CWD_HOME__": "1"}
    return {}


def run(binary, scene):
    base = f"/tmp/envlayer-{os.getpid()}-{scene}"
    shutil.rmtree(base, ignore_errors=True)
    home, work = f"{base}/h", f"{base}/w"
    agent = f"{home}/.gjc/agent"
    os.makedirs(work)
    shutil.copytree("/tmp/tbfollow/agent", agent)
    port = free_port()
    models = open(f"{agent}/models.yml").read().replace("127.0.0.1:35665", f"127.0.0.1:{port}")
    write(f"{agent}/models.yml", models)
    extra = scene_files(home, work, agent, scene)
    cwd = work
    if extra.pop("__CWD_HOME__", None):
        cwd = home
        for name in (".env.development", ".env.local", ".env.development.local", ".env.test", ".env.production"):
            shutil.copy(f"{work}/{name}", f"{home}/{name}")
        write(f"{home}/.env", open(f"{work}/.env").read() + "H_ENV=h-env\nORDER4=home\n")
    log = f"{base}/mock.log"
    mock = subprocess.Popen([sys.executable, "-B", f"{HERE}/tui_mock.py", str(port), log])
    time.sleep(1.0)
    env = {k: v for k, v in os.environ.items() if k not in NAMES}
    env.update({"HOME": home, "GJC_CODING_AGENT_DIR": agent, "INHERIT_EMPTY": "", "INHERIT_SET": "inherited"})
    env.pop("GJC_CODING_AGENT_DIR")
    env.update(extra)
    if os.path.isdir("/root/.gjc/natives") and "gjc-0.20.0" in binary:
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    cmd = "for n in " + " ".join(NAMES) + "; do printf '%s=[%s]\\n' $n \"${!n-UNSET}\"; done"
    try:
        p = subprocess.run([binary, "-p", "--no-session", f"도구: {cmd}", "--model", "mock/m"], cwd=cwd, env=env, capture_output=True, text=True, timeout=120)
    finally:
        mock.terminate()
        mock.wait()
    results = []
    for line in open(log):
        rec = json.loads(line)
        if rec.get("kind") == "title":
            continue
        results.extend(rec.get("tool_results") or [])
    out = results[-1] if results else f"(도구 결과 없음) rc={p.returncode} stderr={p.stderr[-300:]}"
    shutil.rmtree(base, ignore_errors=True)
    return {line.split("=", 1)[0]: line.split("=", 1)[1] for line in out.splitlines() if "=" in line} or {"_raw": out}


def main():
    if sys.argv[1] == "--compare":
        a, b = json.load(open(sys.argv[2])), json.load(open(sys.argv[3]))
        same = total = 0
        for scene in a:
            for name in sorted(set(a[scene]) | set(b.get(scene, {}))):
                total += 1
                va, vb = a[scene].get(name), b.get(scene, {}).get(name)
                if va == vb:
                    same += 1
                else:
                    print(f"다름 {scene} {name}: 원본 {va} / 재구현 {vb}")
        print(f"요약: 같은 값 {same} / 전체 {total}")
        return
    out, binary = sys.argv[1], os.path.abspath(sys.argv[2])
    data = {scene: run(binary, scene) for scene in ("default", "node-test", "node-prod", "home-is-cwd")}
    json.dump(data, open(out, "w"), ensure_ascii=False, indent=1)
    for scene, values in data.items():
        print(scene, json.dumps(values, ensure_ascii=False))


if __name__ == "__main__":
    main()
