import os, sys, time, re
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P
# models.yml 설정 오류(스키마·검증)를 대화형 시작 알림으로 보이는지 원본과 대조한다. models.yml이 버려져도 시작되도록
# 번들 anthropic 모델로 띄운다(요청은 보내지 않는다). 실행: tmux-sandbox 안에서 TUI_PROBE_SOCK=cfgerr, CASES=이름,이름 으로 일부만.
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
def wrapper(label, exe):
    path = f"/tmp/cfgerr-{label}.sh"
    open(path, "w").write(f"#!/bin/sh\nANTHROPIC_API_KEY=x exec {exe} --model anthropic/claude-sonnet-4-5\n")
    os.chmod(path, 0o755)
    return path
CASES = {
 "schema": "providers:\n  mock:\n    baseUrl: http://x/v1\n    apiKey: k\n    api: openai-completions\n    cacheRetention: forever\n    streamIdleTimeoutMs: -1.5\n    transport: x\n    authHeader: 'yes'\n    models:\n    - {id: m, streamIdleTimeoutMs: 3000000000, cacheRetention: 5}\n",
 "root-order": "nope: 1\nproviders:\n  p:\n    baseUrl: 5\n",
 "model-anth": "providers:\n  mock:\n    baseUrl: http://x\n    apiKey: k\n    api: anthropic-messages\n    models:\n    - {id: m, streamIdleTimeoutMs: 100}\n",
 "prov-anth": "providers:\n  mock:\n    baseUrl: http://x\n    apiKey: k\n    api: anthropic-messages\n    streamIdleTimeoutMs: 100\n    models:\n    - {id: m}\n",
 "ovr-bundled": "providers:\n  anthropic:\n    modelOverrides:\n      claude-sonnet-4-5: {streamIdleTimeoutMs: 100}\n",
 "prov-unknown": "providers:\n  zzz:\n    baseUrl: http://x\n    streamIdleTimeoutMs: 100\n",
 "prov-builtin": "providers:\n  anthropic:\n    streamIdleTimeoutMs: 100\n",
 "ovr-unknown": "providers:\n  zzz:\n    baseUrl: http://x\n    modelOverrides:\n      foo: {streamIdleTimeoutMs: 100}\n",
 "profiles": "profiles:\n  a:\n    model_mapping: {default: 'x,y', bogus: p/m, executor: []}\n    extra: 1\n  b:\n    required_providers: ['']\n    display_name: ''\n    model_mapping: {planner: ' ', critic: [p/m, 5]}\n  c: 3\n",
 "profiles-type": "profiles: [1]\n",
 "bindings": "modelBindings:\n  modelRoles: {default: '', executor: []}\n  agentModelOverrides: 3\n  junk: 1\nequivalence:\n  overrides: {a: ''}\n  exclude: ['']\n",
}
only = os.environ.get("CASES")
same = total = 0
for name, yml in CASES.items():
    if only and name not in only.split(","): continue
    P.SEED_MODELS = yml + "# %d\n"
    got = {}
    for label, exe in (("orig", wrapper("orig", f"{ROOT}/.orig/gjc-0.20.0")), ("rust", wrapper("rust", f"{ROOT}/gjcn/target/debug/gjcn"))):
        P.tm("kill-server"); time.sleep(0.3)
        s = P.Session(label, exe, 160, 50)
        time.sleep(12)
        c = P.ANSI.sub("", s.cap())
        # 알림 줄(오류 문구와 그 이어지는 위반 줄). 같은 알림이 두 번 그려질 수 있어 중복은 한 번만 센다.
        lines = []
        for l in c.split("\n"):
            l = l.strip()
            if re.search(r"Failed to load config|^- (/|root)|^\"", l) and l not in lines:
                lines.append(l)
        got[label] = lines
        P.tm("kill-server")
    total += 1
    ok = got["orig"] == got["rust"] and got["orig"]
    same += bool(ok)
    print("같음" if ok else "다름", name)
    if not ok:
        for label in ("orig", "rust"):
            print("  ", label, *got[label], sep="\n     ")
print(f"{same}/{total}")
