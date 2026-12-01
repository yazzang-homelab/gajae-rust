#!/usr/bin/env python3
"""프리징 측정용 격리 HOME·큰 세션 파일 생성기(운영 ~/.gjc는 건드리지 않는다).

make_home(base, port): `<base>/home/agent`에 모의 모델·설정 씨앗, `<base>/work`·`<base>/sess`(세션 저장소) 폴더를 만든다.
write_session(path, cwd, entries, ...): 도구 결과가 섞인 마크다운 대화 세션 파일(version 5)을 쓴다. 항목 수는 대략 `entries`.
write_many_sessions(dir, cwd, n): 선택기 시험용으로 짧은 세션 n개를 쓴다.
"""
import base64, hashlib, json, os, random, shutil, uuid
from datetime import datetime, timedelta, timezone

SEED_MODELS = (
    "providers:\n  mock:\n    baseUrl: http://127.0.0.1:%d/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
    "    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n"
    "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
)
SEED_CONFIG = "startup:\n  checkUpdate: false\n  skipLogoAnimation: true\n"


def scope_digest(canonical_cwd):
    """`base32(sha256("gjc-managed-session-scope\0identity-v1\0posix\0" + cwd))`(소문자, 패딩 없음)."""
    raw = hashlib.sha256(b"gjc-managed-session-scope\0identity-v1\0posix\0" + canonical_cwd.encode()).digest()
    return base64.b32encode(raw).decode().lower().rstrip("=")


def make_home(base, port, extra_models=0):
    """`<base>/home`(HOME, agent 폴더 포함)·`<base>/home/work`(cwd)·관리형 세션 폴더(`agent/sessions/v2-<digest>`)를 만든다."""
    shutil.rmtree(base, ignore_errors=True)
    agent = f"{base}/home/agent"
    os.makedirs(agent)
    work = os.path.realpath(f"{base}/home/work") if os.makedirs(f"{base}/home/work") is None else ""
    digest = scope_digest(work)
    sess = f"{agent}/sessions/v2-{digest}"
    os.makedirs(sess)
    binding = {"schemaVersion": 1, "layoutVersion": 2, "identityVersion": 1, "platform": "posix", "canonicalPath": work, "identityDigest": digest}
    bf = f"{sess}/.gjc-managed-session-scope.v2.json"
    open(bf, "w").write(json.dumps(binding, separators=(",", ":"), ensure_ascii=False) + "\n")
    os.chmod(bf, 0o600)
    os.chmod(sess, 0o700)
    os.chmod(os.path.dirname(sess), 0o700)
    models = SEED_MODELS % port
    for i in range(extra_models):
        if i % 20 == 0:
            models += f"  extra{i // 20}:\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n"
        models += f"    - id: x{i}\n      name: extra-{i}\n      reasoning: false\n      input: [text]\n      cost: {{input: 0, output: 0, cacheRead: 0, cacheWrite: 0}}\n      contextWindow: 200000\n      maxTokens: 8000\n"
    open(f"{agent}/models.yml", "w").write(models)
    open(f"{agent}/config.yml", "w").write(SEED_CONFIG)
    return f"{base}/home", work, sess


class W:
    def __init__(self, rnd, t0):
        self.rnd, self.t, self.parent, self.out = rnd, t0, None, []

    def ent(self, typ, **kw):
        self.t += timedelta(milliseconds=self.rnd.randint(20, 900))
        i = "%08x" % self.rnd.getrandbits(32)
        e = {"type": typ, "id": i, "parentId": self.parent, "timestamp": self.t.strftime("%Y-%m-%dT%H:%M:%S.") + "%03dZ" % (self.t.microsecond // 1000), **kw}
        self.parent = i
        self.out.append(json.dumps(e, ensure_ascii=False, separators=(",", ":")))

    def ms(self):
        return int(self.t.timestamp() * 1000)


USAGE = {"input": 100, "output": 20, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 120, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}


def asst(w, content, stop):
    w.ent("message", message={"role": "assistant", "content": content, "api": "openai-completions", "provider": "mock", "model": "m", "usage": USAGE, "stopReason": stop, "responseId": "c1", "duration": 10, "timestamp": w.ms()})


def reply_md(rnd, k):
    code = "\n".join(f"let v{j} = {j} * {k}; // 줄{j}" for j in range(rnd.randint(6, 20)))
    return (
        f"{k}번째 답변입니다. **굵은 글씨**와 `인라인 코드`가 있고 [링크](https://example.com/{k}) 도 있습니다.\n\n"
        f"- 첫째 항목 {k}\n- 둘째 항목 {k}\n  - 중첩 항목\n\n"
        f"```rust\n{code}\n```\n\n"
        f"| 이름 | 값 | 설명 |\n| --- | --- | --- |\n| 행{k} | {k} | 표의 한 행입니다 |\n| 행{k + 1} | {k + 1} | 또 한 행 |\n\n"
        "마무리 문단입니다. 이 문단은 줄바꿈을 확인하려고 조금 길게 씁니다. 한글과 English가 섞여 있고 긴 줄은 터미널 너비에서 접힙니다.\n"
    )


def tool_text(rnd, k, lines):
    return "\n".join(f"{n:>5}\tfn item_{k}_{n}() -> usize {{ {n} * {k} }} // 한글 주석 {n}" for n in range(1, lines + 1)) + "\n"


def write_session(path, cwd, entries, tool_lines=40, title=None, seed=1, t0=None):
    """사용자→(도구 호출→도구 결과)→마크다운 답변을 반복해 약 `entries`개 항목을 쓴다."""
    rnd = random.Random(seed)
    t0 = t0 or datetime(2026, 11, 20, 1, 0, 0, tzinfo=timezone.utc)
    w = W(rnd, t0)
    sid = str(uuid.UUID(int=rnd.getrandbits(128), version=7)) if False else "%08x-%04x-7%03x-8%03x-%012x" % (rnd.getrandbits(32), rnd.getrandbits(16), rnd.getrandbits(12), rnd.getrandbits(12), rnd.getrandbits(48))
    head = {"type": "session", "version": 5, "id": sid, "timestamp": t0.strftime("%Y-%m-%dT%H:%M:%S.000Z"), "cwd": cwd}
    if title:
        head.update(title=title, titleSource="auto")
    w.out.append(json.dumps(head, ensure_ascii=False, separators=(",", ":")))
    w.ent("model_change", model="mock/m")
    w.ent("thinking_level_change", thinkingLevel="inherit")
    w.ent("model_change", model="mock/m", role="default")
    k = 0
    while len(w.out) < entries:
        k += 1
        w.ent("message", message={"role": "user", "content": [{"type": "text", "text": f"{k}번째 질문: 파일 {k}을 읽고 설명해 줘. 한글과 English 섞인 요청입니다."}], "attribution": "user", "timestamp": w.ms()})
        kind = k % 4
        if kind == 0:
            call = {"type": "toolCall", "id": f"call_{k}", "name": "bash", "arguments": {"command": f"seq 1 {tool_lines}", "timeout": 30}}
            asst(w, [call], "toolUse")
            w.ent("message", message={"role": "toolResult", "toolCallId": f"call_{k}", "toolName": "bash", "content": [{"type": "text", "text": "\n".join(str(n) for n in range(1, tool_lines + 1)) + "\n"}], "details": {"timeoutSeconds": 30}, "isError": False, "timestamp": w.ms()})
        elif kind == 1:
            call = {"type": "toolCall", "id": f"call_{k}", "name": "read", "arguments": {"path": f"src/mod_{k}.rs"}}
            asst(w, [call], "toolUse")
            w.ent("message", message={"role": "toolResult", "toolCallId": f"call_{k}", "toolName": "read", "content": [{"type": "text", "text": tool_text(rnd, k, tool_lines)}], "isError": False, "timestamp": w.ms()})
        elif kind == 2:
            w.ent("message", message={"role": "bashExecution", "command": f"echo {k}", "output": "\n".join(f"출력 줄 {n}" for n in range(tool_lines)) + "\n", "exitCode": 0, "cancelled": False, "truncated": False, "timestamp": w.ms(), "excludeFromContext": False})
        asst(w, [{"type": "text", "text": reply_md(rnd, k)}], "stop")
    open(path, "w").write("\n".join(w.out) + "\n")
    os.chmod(path, 0o600)
    return sid


def write_many_sessions(d, cwd, n, seed=7):
    """선택기 시험용: 짧은 세션 n개(제목 있음)."""
    base = datetime(2026, 11, 1, 0, 0, 0, tzinfo=timezone.utc)
    for i in range(n):
        t0 = base + timedelta(minutes=7 * i)
        name = t0.strftime("%Y-%m-%dT%H-%M-%S-000Z") + f"_{i:08x}-0000-7000-8000-{i:012x}.jsonl"
        sid = write_session(f"{d}/{name}", cwd, 12, tool_lines=3, title=f"세션 제목 {i} 검색용 단어{i % 97}", seed=seed + i, t0=t0)
        # 파일 이름의 id와 헤더 id를 맞춘다.
        p = f"{d}/{name}"
        lines = open(p).read().split("\n", 1)
        h = json.loads(lines[0])
        h["id"] = f"{i:08x}-0000-7000-8000-{i:012x}"
        open(p, "w").write(json.dumps(h, ensure_ascii=False, separators=(",", ":")) + "\n" + lines[1])
        os.chmod(p, 0o600)
