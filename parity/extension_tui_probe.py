#!/usr/bin/env python3
"""확장 런타임 대화형(TUI) 대조: 원본 gjc 0.20.0과 gjcn을 tmux 안에서 같은 키로 돌려 확장 기록·모델 요청·대화 화면을 견준다.

사례:
  input  — `input` 처리기: handled(글 있음·없음), 글 바꾸기(사슬의 다음 처리기가 바뀐 글을 본다), 그대로, 슬래시 명령으로 바꾸기.
  command — `registerCommand`: `ui.notify`(상태·경고·오류 줄), 던지는 명령의 오류 줄, 모르는 이름은 모델로 간다.
  idle   — 쉴 때 `sendMessage(followUp, triggerTurn)`: 새 턴이 열리고(휘발 컨텍스트가 붙는다) `[customType]` 상자가 그려진다.

tmux는 격리 소켓만 쓴다(`gjcn/tools/slice/tmux-sandbox` 안에서 돌린다).
"""
import json
import os
import shutil
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import extension_probe as ep  # noqa: E402

SOCK = os.environ.get("TUI_PROBE_SOCK", "/tmp/extension-tui-probe.sock")
BASE = "/tmp/extension-tui-probe"

INPUT_EXT = ep.LOGGER + r'''
const PIC = { type: "image", data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", mimeType: "image/png" };
export default function (gjc: any) {
	gjc.on("input", async (ev: any, ctx: any) => {
		log("input", ev, ctx, { text: ev.text, source: ev.source, images: ev.images === undefined ? "undef" : ev.images });
		if (ev.text === "eat this") return { handled: true, text: "  eaten!  " };
		if (ev.text === "eat quietly") return { handled: true };
		if (ev.text === "rewrite me") return { text: "  rewritten prompt  " };
		if (ev.text === "to slash") return { text: "/hotkeys" };
		// 바꾼 글에 이미지를 붙인다: 다음 처리기와 모델 요청에 실린다. 명령으로 바꾸면 원본은 이미지 붙은 명령을 거절한다.
		if (ev.text === "with pic") return { text: "describe pic", images: [PIC] };
		if (ev.text === "pic command") return { text: "/probe x", images: [PIC] };
		return undefined;
	});
	gjc.on("input", async (ev: any, ctx: any) => log("input2", ev, ctx, { text: ev.text, images: (ev.images ?? []).length }));
	gjc.registerCommand("probe", { handler: async (args: string, ctx: any) => log("cmd", { type: "command" }, ctx, { args }) });
}
'''

IDLE_EXT = ep.LOGGER + r'''
export default function (gjc: any) {
	gjc.on("session_start", async () => {
		setTimeout(() => gjc.sendMessage({ customType: "probe-note", content: "note late", display: true, details: { tag: "late" } }, { triggerTurn: true, deliverAs: "followUp" }), 4000);
	});
	gjc.on("message_start", async (ev: any, ctx: any) => log("message_start", ev, ctx, { role: ev.message?.role, customType: ev.message?.customType }));
	gjc.on("agent_end", async (ev: any, ctx: any) => log("agent_end", ev, ctx));
}
'''

COMMAND_EXT = ep.LOGGER + r'''
export default function (gjc: any) {
	gjc.registerCommand("hello", { description: "Say hello", handler: async (args: string, ctx: any) => { log("cmd", { type: "command" }, ctx, { args }); ctx.ui.notify("hello " + args, "info"); } });
	gjc.registerCommand("warnme", { handler: async (_a: string, ctx: any) => ctx.ui.notify("careful now", "warning") });
	gjc.registerCommand("errme", { handler: async (_a: string, ctx: any) => ctx.ui.notify("it broke", "error") });
	gjc.registerCommand("boom", { handler: async () => { throw new Error("command exploded"); } });
}
'''

COMPLETE_EXT = ep.LOGGER + r'''
export default function (gjc: any) {
	const pick = (p: string) => ["alpha", "alpine", "beta"].filter(s => s.startsWith(p)).map(v => ({ value: v, label: v, description: "opt " + v }));
	gjc.registerCommand("pick", { description: "Pick one", getArgumentCompletions: pick, handler: async (args: string, ctx: any) => log("cmd", { type: "command" }, ctx, { args }) });
	gjc.registerCommand("later", { description: "Async pick", getArgumentCompletions: async (p: string) => pick(p), handler: async (args: string, ctx: any) => log("cmd", { type: "command" }, ctx, { args }) });
	gjc.registerCommand("bad", { description: "Throws", getArgumentCompletions: () => { throw new Error("no"); }, handler: async (args: string, ctx: any) => log("cmd", { type: "command" }, ctx, { args }) });
}
'''

CASES = {
    "input": (INPUT_EXT, ["eat this", "eat quietly", "rewrite me", "keep me", "with pic", "pic command", "to slash"], 8),
    "idle": (IDLE_EXT, [], 14),
    "command": (COMMAND_EXT, ["/hello there", "/warnme", "/errme", "/boom", "/nope x"], 8),
    # 인자 완성(원본 getArgumentCompletions): 입력만 하고 자동완성 창을 떠 본 뒤 Tab으로 고르고 Enter로 실행한다.
    # 던지는 완성기(원본은 처리 안 된 거부로 화면에 스택을 찍고 crash 기록을 남긴다)는 따라 하지 않으므로 대조에서 뺀다.
    "complete": (COMPLETE_EXT, [("/pick al", ["Tab", "Enter"]), ("/later b", ["Tab", "Enter"])], 8),
    # 명령 ctx 세션 메서드(대화형): 사용량·브로커 전용 거절·`ctx.compact`가 `/compact`와 같은 화면으로 압축한다.
    "session": (ep.CMD_SESSION_EXT, ["first question", "/usage", "/prohibit", "second question", "/squash keep the numbers", "/usage"], 8),
    # 명령 ctx navigateTree·reload(대화형): 세션 파일이 있어야 해서 --no-session 없이 돈다.
    # 이미지 붙은 사용자 메시지를 세션에서 다시 그린다(원본 `renderSessionContext`의 `[image: <mime>]` 표지): 명령 ctx `reload`.
    "pic": (INPUT_EXT.replace('gjc.registerCommand("probe"', 'gjc.registerCommand("rl", { handler: async (_a: string, ctx: any) => { await ctx.reload(); } });\n\tgjc.registerCommand("probe"'), ["with pic", "/rl"], 8),
    "tree": (ep.TREE_EXT, ["first question", "second question", "/hop cancel asst0", "/hop plain asst0", "/again go", "third question"], 8),
}

# sendMessage 전달 방식(대화형): 실행 중 steer·nextTurn·nextTurn+triggerTurn, 쉴 때 덧붙이기·steer·nextTurn+triggerTurn·followUp+triggerTurn.
CASES["send"] = (ep.SEND_MODES_EXT.replace('follow: { deliverAs: "followUp" },', 'follow: { deliverAs: "followUp" },\n\t\tfollowtrig: { deliverAs: "followUp", triggerTurn: true },'), ["first question", "/say plain", "/say next", "second question", "/say steer", "/say nexttrig", "/say followtrig", "/say follow", "third question"], 8)

# 보이는 화면만 견주는 사례.
VISIBLE_ONLY = {"send", "pic"}

# 세션 파일에 적으며 도는 사례.
PERSIST = {"tree", "pic"}

# 사례별 추가 설정(압축이 실제로 돌게 작은 창과 남길 양).
SETUP = {
    "session": lambda d: (
        ep.write(d + "/agent/config.yml", "compaction:\n  keepRecentTokens: 10\n"),
        ep.write(d + "/agent/models.yml", ep.MODELS.replace("contextWindow: 200000", "contextWindow: 30000")),
    ),
}


def tmux(*a, **kw):
    return subprocess.run(["tmux", "-S", SOCK, *a], **kw)


def run(binary, name):
    ext, inputs, settle = CASES[name]
    d = f"{BASE}/{name}"
    shutil.rmtree(d, ignore_errors=True)
    ep.setup_common(d)
    ep.write(d + "/agent/extensions/probe.ts", ext)
    if name in SETUP:
        SETUP[name](d)
    if binary == ep.ORIG:
        os.makedirs(d + "/.gjc", exist_ok=True)
        os.symlink("/root/.gjc/natives", d + "/.gjc/natives")
    ep.SCRIPT[:] = [("echo_tool", {"text": t}) for t in ("steer", "next", "nexttrig")] if name == "send" else []
    ep.REQS.clear()
    cmd = f"env -i PATH=/root/.bun/bin:/usr/bin:/bin HOME={d} GJC_CODING_AGENT_DIR={d}/agent GJC_NOTIFY=off CI=1 TERM=xterm-256color bash -c 'cd {d}/work && {binary} --model mock/m {"" if name in PERSIST else "--no-session"}; sleep 60'"
    tmux("new-session", "-d", "-x", "120", "-y", "50", cmd)
    time.sleep(settle)
    peeks = []
    for item in inputs:
        text, keys = item if isinstance(item, tuple) else (item, None)
        tmux("send-keys", "-t", "0", "-l", text)
        if keys is None:
            time.sleep(0.3)
            tmux("send-keys", "-t", "0", "Enter")
            time.sleep(4)
            continue
        # 입력창 위 테두리부터 화면 끝까지(자동완성 창 포함)를 떠 둔다.
        time.sleep(1.5)
        shot = [l.rstrip() for l in tmux("capture-pane", "-p", capture_output=True, text=True).stdout.splitlines()]
        top = max((k for k, l in enumerate(shot) if l.lstrip().startswith("╭")), default=len(shot))
        peeks.append([l for l in shot[top:] if l.strip()])
        for key in keys:
            tmux("send-keys", "-t", "0", key)
            time.sleep(0.8)
        time.sleep(3)
    pane = tmux("capture-pane", "-p", "-S", "-300", capture_output=True, text=True).stdout
    if os.environ.get("ETP_PANE_DUMP"):
        open(f"{os.environ['ETP_PANE_DUMP']}-{os.path.basename(binary)}.txt", "w").write(pane)
    tmux("kill-server")
    events = [json.loads(l) for l in open(d + "/events.jsonl")] if os.path.exists(d + "/events.jsonl") else []
    lines = [l.rstrip() for l in pane.splitlines()]
    if name in VISIBLE_ONLY:
        # 쉴 때 표시 메시지가 대화를 통째로 다시 짓는다: 원본은 스크롤백에 다시 그린 대화를 넘기고 gjcn은 앞서 넘긴 줄을 둔다
        # (mvp.md D의 알려진 스크롤백 차이). 보이는 화면(50줄)만 견준다.
        lines = lines[-50:]
    # 시작 화면(환영 상자·업데이트 알림)이 끝난 뒤 대화부터, 입력창 테두리 앞까지 견준다.
    marks = [k for k, l in enumerate(lines) if l.strip() == "user" or l.strip().startswith("[")]
    start = marks[0] if marks else len(lines)
    chat = []
    for l in lines[start:]:
        # 상태줄(⬢ …, 속도가 시각마다 다르다)·입력창 테두리에서 멈춘다.
        if l.lstrip().startswith(("─", "╭", ">", "⬢")):
            break
        if l.strip():
            chat.append(l.strip())
    if name == "session":
        # 원본은 압축 뒤 대화를 세션으로 통째로 다시 짓고(rebuildChatFromMessages) gjcn은 요약 상자를 뒤에 붙인다(chat.rs 머리 주석의
        # 알려진 차이). 압축 요약 상자부터 견준다.
        last = max((k for k, l in enumerate(chat) if l == "[compaction]"), default=0)
        chat = chat[last:]
    if name in VISIBLE_ONLY:
        # 분이 바뀌면 휘발 컨텍스트(시각 줄)가 다시 실린다: 원본과 gjcn은 다른 시각에 돌아 그 자리가 갈린다. 나무 없는 시각 갱신만 뺀다.
        events = [e for e in events if not (e.get("customType") == "volatile-project-context" and "<workspace-tree>" not in str(e.get("content")))]
        for e in events:
            if "roles" in e:
                e["roles"] = ["custom:<volatile>" if "<workspace-tree>" in r else r for r in e["roles"] if not r.startswith("custom:<system-reminder>\nToday is")]
        for r in ep.REQS:
            r["messages"] = [m for m in r["messages"] if not (m["role"] == "user" and isinstance(m["content"], list) and any(str(c.get("text", "")).startswith("<system-reminder>\nToday is") for c in m["content"] if isinstance(c, dict)))]
    return {
        "events": [{k: v for k, v in e.items() if k not in ("cwd", "sid")} for e in events],
        "requests": ep.summary_groups_sorted([[(m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]))[:120] for m in r["messages"] if m["role"] == "user"][-1:] for r in ep.REQS]) if name == "session" else [[(m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]))[:120] for m in r["messages"] if m["role"] == "user"] for r in ep.REQS],
        "chat": chat,
        "peeks": peeks,
    }


def main():
    srv = ep.ThreadingHTTPServer(("127.0.0.1", ep.PORT), ep.H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    names = sys.argv[1:] or list(CASES)
    ok = total = 0
    for name in names:
        a = run(ep.ORIG, name)
        b = run(ep.NEW, name)
        for key in a:
            total += 1
            if ep.norm(a[key]) == ep.norm(b[key]):
                ok += 1
            else:
                print(f"DIFF {name}.{key}\n--- orig\n{ep.norm(a[key])}\n--- gjcn\n{ep.norm(b[key])}")
        os.makedirs(f"{BASE}/out", exist_ok=True)
        json.dump({"orig": a, "gjcn": b}, open(f"{BASE}/out/{name}.json", "w"), ensure_ascii=False, indent=1)
    print(f"{ok}/{total}")
    return 0 if ok == total else 1


if __name__ == "__main__":
    sys.exit(main())
