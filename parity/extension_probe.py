#!/usr/bin/env python3
"""JS/TS 확장 런타임 1단 동등성 탐침(설계 `appclone/extension-host-design.md`).

원본(gjc 0.20.0)과 gjcn을 같은 폴더 배치·같은 가짜 openai-completions 서버로 print 모드(`-p`)에서 돌리고 비교한다:
- 확장이 남긴 사건 기록(`events.jsonl`: 사건 이름·차례·ctx 칸),
- 모델 요청의 도구 목록(확장 도구의 이름·설명·스키마)과 시스템 프롬프트의 확장 표지,
- 도구 결과(확장 도구의 답, `tool_call` 막힘 문구),
- 종료 코드와 stdout.

쓰기: python3 -B parity/extension_probe.py [사례 ...]
"""
import json, os, re, shutil, subprocess, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
NEW = os.path.join(ROOT, "gjcn/target/debug/gjcn")
BASE = "/tmp/extension-probe"
PORT = 18791

# 사례마다 바뀌는 모델 대본: 도구 결과 수 n번째 응답이 낼 도구 호출(없으면 끝 답).
SCRIPT = []
REQS = []


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        REQS.append(body)
        n = sum(1 for m in body["messages"] if m["role"] == "tool")

        def chunk(delta, fin=None, usage=None):
            o = {"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]}
            if usage:
                o["usage"] = usage
            return "data: " + json.dumps(o) + "\n\n"

        u = {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
        if n < len(SCRIPT):
            name, args = SCRIPT[n]
            parts = [
                chunk({"role": "assistant", "content": None, "tool_calls": [{"index": 0, "id": f"call_{n}", "type": "function", "function": {"name": name, "arguments": ""}}]}),
                chunk({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(args)}}]}),
                chunk({}, "tool_calls", u),
            ]
        else:
            parts = [chunk({"role": "assistant", "content": "all "}), chunk({"content": "done"}), chunk({}, "stop", u)]
        data = ("".join(parts) + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


MODELS = (
    "providers:\n  mock:\n    baseUrl: http://127.0.0.1:%d/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n"
    "    models:\n    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n"
    "      contextWindow: 200000\n      maxTokens: 8000\n" % PORT
)

# 사건 기록 도우미: 확장 모듈마다 같은 코드를 앞에 붙인다. ctx의 값 칸만 남긴다(세션 id는 길이만).
LOGGER = r"""
import { appendFileSync } from "node:fs";
const LOG = process.env.HOME + "/events.jsonl";
function log(tag: string, ev: any, ctx: any, extra: any = {}) {
	let model: any = undefined;
	try { model = ctx?.model ? { id: ctx.model.id, provider: ctx.model.provider } : null; } catch {}
	let sid: any = undefined;
	try { sid = typeof ctx?.sessionManager?.getSessionId() === "string" ? "len" + ctx.sessionManager.getSessionId().length : "none"; } catch (e) { sid = "err"; }
	let idle: any = undefined;
	try { idle = ctx?.isIdle?.(); } catch { idle = "err"; }
	appendFileSync(LOG, JSON.stringify({ tag, type: ev?.type, cwd: ctx?.cwd, hasUI: ctx?.hasUI, meta: ctx?.sessionMetadata, model, sid, idle, ...extra }) + "\n");
}
"""

MAIN_EXT = LOGGER + r"""
export default function (gjc: any) {
	const z = gjc.zod;
	gjc.registerTool({
		name: "echo_tool",
		label: "Echo Tool",
		description: "Echo the given text back.",
		parameters: z.object({ text: z.string().describe("text to echo"), times: z.number().int().optional() }),
		async execute(_id: string, params: any, _signal: any, _onUpdate: any, ctx: any) {
			log("execute", { type: "execute" }, ctx, { params });
			return { content: [{ type: "text", text: "echo:" + params.text.repeat(params.times ?? 1) }], details: { times: params.times ?? 1 } };
		},
	});
	gjc.registerTool({
		name: "fail_tool",
		label: "Fail Tool",
		description: "Always throws.",
		parameters: z.object({}),
		async execute() {
			throw new Error("fail_tool exploded");
		},
	});
	for (const name of ["session_start", "agent_start", "agent_end", "session_shutdown"]) {
		gjc.on(name, async (ev: any, ctx: any) => log(name, ev, ctx, name === "agent_end" ? { count: ev.messages?.length, stop: ev.stopReason } : {}));
	}
	gjc.on("message_start", async (ev: any, ctx: any) => log("message_start", ev, ctx, { role: ev.message?.role, details: ev.message?.role === "toolResult" ? ev.message?.details : undefined, isError: ev.message?.isError }));
	gjc.on("tool_call", async (ev: any, ctx: any) => {
		log("tool_call", ev, ctx, { toolName: ev.toolName, input: ev.input, id: ev.toolCallId });
		if (ev.toolName === "bash") return { block: true, reason: "bash is blocked by probe" };
		if (ev.toolName === "find") return { block: true };
		return undefined;
	});
	gjc.on("before_agent_start", async (ev: any, ctx: any) => {
		log("before_agent_start", ev, ctx, { prompt: ev.prompt, parts: Array.isArray(ev.systemPrompt) ? ev.systemPrompt.length : typeof ev.systemPrompt });
		return { systemPrompt: [...ev.systemPrompt, "EXT-MARKER-APPENDED"] };
	});
}
"""

SECOND_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.on("before_agent_start", async (ev: any, ctx: any) => {
		log("second_before", ev, ctx, { sawMarker: JSON.stringify(ev.systemPrompt).includes("EXT-MARKER-APPENDED") });
	});
	gjc.on("session_start", async (ev: any, ctx: any) => log("second_session_start", ev, ctx));
}
"""

THROWS_EXT = r"""
throw new Error("module exploded at load");
"""

PKG_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.on("session_start", async (ev: any, ctx: any) => log("pkg_session_start", ev, ctx));
}
"""

INDEX_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.on("session_start", async (ev: any, ctx: any) => log("index_session_start", ev, ctx));
}
"""

PROJECT_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.on("session_start", async (ev: any, ctx: any) => log("PROJECT_LOADED", ev, ctx));
}
"""


ERRORS_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.on("session_start", async () => {
		throw new Error("session_start handler broke");
	});
	gjc.on("agent_end", async (ev: any, ctx: any) => log("agent_end", ev, ctx));
	gjc.on("tool_call", async (ev: any) => {
		if (ev.toolName === "read") throw new Error("tool_call handler broke");
	});
	gjc.on("before_agent_start", async () => ({ systemPrompt: "plain string prompt" }));
}
"""


SEND_EXT = LOGGER + r"""
export default function (gjc: any) {
	const z = gjc.zod;
	const note = (tag: string) => ({ customType: "probe-note", content: "note " + tag, display: true, details: { tag } });
	gjc.registerTool({
		name: "echo_tool",
		label: "Echo Tool",
		description: "Echo the given text back.",
		parameters: z.object({ text: z.string() }),
		async execute(_id: string, params: any) {
			gjc.sendMessage(note("from-tool"), { triggerTurn: true, deliverAs: "followUp" });
			return { content: [{ type: "text", text: "echo:" + params.text }] };
		},
	});
	gjc.on("message_start", async (ev: any, ctx: any) => log("message_start", ev, ctx, { role: ev.message?.role, customType: ev.message?.customType, details: ev.message?.details, display: ev.message?.display, content: ev.message?.customType ? ev.message?.content : undefined }));
	gjc.on("agent_end", async (ev: any, ctx: any) => log("agent_end", ev, ctx, { roles: ev.messages?.map((m: any) => m.role + (m.customType ? ":" + m.customType : "")) }));
}
"""


# sendMessage 전달 방식: 도구 실행 중(steer·nextTurn·nextTurn+triggerTurn)과 쉴 때(명령에서 덧붙이기·nextTurn·steer·nextTurn+triggerTurn).
SEND_MODES_EXT = LOGGER + r"""
export default function (gjc: any) {
	const z = gjc.zod;
	const note = (tag: string) => ({ customType: "probe-note", content: "note " + tag, display: true, details: { tag } });
	const opts: any = {
		steer: { deliverAs: "steer" },
		next: { deliverAs: "nextTurn" },
		nexttrig: { deliverAs: "nextTurn", triggerTurn: true },
		plain: {},
		follow: { deliverAs: "followUp" },
	};
	gjc.registerTool({
		name: "echo_tool",
		label: "Echo Tool",
		description: "Echo the given text back.",
		parameters: z.object({ text: z.string() }),
		async execute(_id: string, params: any) {
			gjc.sendMessage(note("run-" + params.text), opts[params.text]);
			return { content: [{ type: "text", text: "echo:" + params.text }] };
		},
	});
	gjc.registerCommand("say", {
		handler: async (args: string, ctx: any) => {
			gjc.sendMessage(note("idle-" + args), opts[args]);
			log("say", { type: "command" }, ctx, { args });
		},
	});
	gjc.on("message_start", async (ev: any, ctx: any) => { if (ev.message?.role !== "assistant") log("message_start", ev, ctx, { role: ev.message?.role, customType: ev.message?.customType, content: ev.message?.customType ? ev.message?.content : undefined }); });
	gjc.on("agent_end", async (ev: any, ctx: any) => log("agent_end", ev, ctx, { roles: ev.messages?.map((m: any) => m.role + (m.customType ? ":" + m.content : "")) }));
}
"""


# tool_result 중재: 첫 처리기가 결과를 바꾸고, 둘째 모듈 처리기가 이어 받는다(던지면 무시된다).
RESULT_EXT = LOGGER + r"""
export default function (gjc: any) {
	const z = gjc.zod;
	gjc.registerTool({
		name: "echo_tool",
		label: "Echo Tool",
		description: "Echo the given text back.",
		parameters: z.object({ text: z.string() }),
		async execute(_id: string, params: any) {
			return { content: [{ type: "text", text: "echo:" + params.text }], details: { orig: true } };
		},
	});
	gjc.registerTool({
		name: "fail_tool",
		label: "Fail Tool",
		description: "Always throws.",
		parameters: z.object({}),
		async execute() {
			throw new Error("fail_tool exploded");
		},
	});
	gjc.on("tool_call", async (ev: any) => (ev.toolName === "find" ? { block: true, reason: "find blocked" } : undefined));
	gjc.on("tool_result", async (ev: any, ctx: any) => {
		const own = ev.toolName === "echo_tool" || ev.toolName === "fail_tool";
		log("tool_result", ev, ctx, {
			toolName: ev.toolName,
			id: ev.toolCallId,
			input: ev.input,
			isError: ev.isError,
			hasDetails: "details" in ev && ev.details !== undefined,
			details: own ? ev.details : undefined,
			text: (ev.content ?? []).map((c: any) => c.text).join("|").slice(0, 60),
		});
		if (ev.toolName === "echo_tool" && ev.input.text === "hi") return { content: [...ev.content, { type: "text", text: "+h1" }], details: { h1: true } };
		if (ev.toolName === "fail_tool") return { isError: false, content: [{ type: "text", text: "recovered" }] };
		if (ev.toolName === "read" && ev.input.path === "data.txt") return { isError: true };
		if (ev.toolName === "read") return { content: [{ type: "text", text: "rewritten error" }] };
		return undefined;
	});
	gjc.on("message_start", async (ev: any, ctx: any) => {
		if (ev.message?.role === "toolResult") log("result_msg", ev, ctx, { toolName: ev.message.toolName, isError: ev.message.isError, details: ev.message.toolName === "echo_tool" || ev.message.toolName === "fail_tool" ? ev.message.details : undefined, text: (ev.message.content ?? []).map((c: any) => c.text).join("|").slice(0, 60) });
	});
}
"""

RESULT_SECOND_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.on("tool_result", async (ev: any, ctx: any) => {
		log("tool_result_2", ev, ctx, { toolName: ev.toolName, text: (ev.content ?? []).map((c: any) => c.text).join("|").slice(0, 60), details: ev.toolName === "echo_tool" ? ev.details : undefined });
		if (ev.toolName === "echo_tool" && ev.input.text === "t") throw new Error("second tool_result broke");
		if (ev.toolName === "echo_tool") return { content: [...ev.content, { type: "text", text: "+h2" }] };
		return undefined;
	});
}
"""


# 확장 명령: 인자 나누기·ctx·처리기 오류·같은 이름은 나중 확장이 이긴다.
CMD_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.registerCommand("hello", {
		description: "Say hello",
		handler: async (args: string, ctx: any) => {
			log("cmd_hello", { type: "command" }, ctx, { args, hasNotify: typeof ctx.ui?.notify, idleFn: typeof ctx.isIdle });
			ctx.ui.notify("hello notified", "info");
		},
	});
	gjc.registerCommand("boom", { handler: async () => { throw new Error("command exploded"); } });
	gjc.registerCommand("dup", { handler: async (args: string, ctx: any) => log("dup_first", { type: "command" }, ctx, { args }) });
	gjc.on("agent_start", async (ev: any, ctx: any) => log("agent_start", ev, ctx));
}
"""

CMD_SECOND_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.registerCommand("dup", { handler: async (args: string, ctx: any) => log("dup_second", { type: "command" }, ctx, { args }) });
}
"""


# 명령 ctx의 세션 메서드(원본 ExtensionCommandContext): getContextUsage·waitForIdle·compact, 브로커 전용 newSession·branch·switchSession.
CMD_SESSION_EXT = LOGGER + r"""
async function attempt(fn: () => Promise<unknown>) {
	try { const v = await fn(); return { ok: true, value: v === undefined ? "undefined" : v }; }
	catch (e: any) { return { ok: false, message: String(e?.message ?? e), code: e?.code ?? null }; }
}
export default function (gjc: any) {
	gjc.registerCommand("usage", { handler: async (_a: string, ctx: any) => log("usage", { type: "command" }, ctx, { usage: ctx.getContextUsage() ?? "undefined" }) });
	gjc.registerCommand("idle", { handler: async (_a: string, ctx: any) => log("idle", { type: "command" }, ctx, { r: await attempt(() => ctx.waitForIdle()) }) });
	gjc.registerCommand("prohibit", {
		handler: async (_a: string, ctx: any) => {
			log("prohibit", { type: "command" }, ctx, {
				newSession: await attempt(() => ctx.newSession()),
				branch: await attempt(() => ctx.branch("x")),
				switchSession: await attempt(() => ctx.switchSession("/tmp/none.jsonl")),
				kinds: ["getContextUsage", "waitForIdle", "newSession", "branch", "navigateTree", "switchSession", "reload", "compact"].map(k => typeof ctx[k]),
			});
		},
	});
	gjc.registerCommand("squash", {
		handler: async (args: string, ctx: any) => {
			const r = await attempt(() => ctx.compact(args || undefined));
			log("squash", { type: "command" }, ctx, { r, after: ctx.getContextUsage() ?? "undefined" });
		},
	});
	gjc.on("session_before_compact", async (ev: any, ctx: any) => log("before_compact", { type: ev.type }, ctx, { instr: ev.customInstructions ?? null, keys: Object.keys(ev).sort() }));
	gjc.on("session_compact", async (ev: any, ctx: any) => log("compact", { type: ev.type }, ctx, { keys: Object.keys(ev).sort(), fromExtension: ev.fromExtension ?? null }));
}
"""


# session_before_compact의 결과: 지시문이 cancel이면 취소, custom이면 확장 요약을 쓴다.
COMPACT_HOOK_EXT = LOGGER + r"""
export default function (gjc: any) {
	gjc.registerCommand("squash", {
		handler: async (args: string, ctx: any) => {
			let r: any;
			try { await ctx.compact(args); r = { ok: true }; } catch (e: any) { r = { ok: false, message: String(e?.message ?? e) }; }
			log("squash", { type: "command" }, ctx, { args, r, after: ctx.getContextUsage() ?? "undefined" });
		},
	});
	gjc.on("session_before_compact", async (ev: any) => {
		const p = ev.preparation;
		log("before", { type: ev.type }, undefined, { instr: ev.customInstructions ?? null, prepKeys: Object.keys(p).sort(), split: p.isSplitTurn, toSum: p.messagesToSummarize.length, prefix: p.turnPrefixMessages.length, recent: p.recentMessages.length, kept: typeof p.firstKeptEntryId, entries: ev.branchEntries.map((e: any) => e.type), signal: typeof ev.signal?.aborted });
		if (ev.customInstructions === "cancel") return { cancel: true };
		if (ev.customInstructions === "custom") return { compaction: { summary: "EXT SUMMARY", shortSummary: "ext short", firstKeptEntryId: p.firstKeptEntryId, tokensBefore: 4242, details: { by: "ext" } } };
		return undefined;
	});
	gjc.on("session_compact", async (ev: any) => {
		const e = ev.compactionEntry;
		log("compact", { type: ev.type }, undefined, { fromExtension: ev.fromExtension, summary: e.summary, short: e.shortSummary, tokensBefore: e.tokensBefore, details: e.details, entryFromExt: e.fromExtension, keys: Object.keys(e).sort() });
	});
}
"""


# 명령 ctx의 navigateTree·reload와 session_before_tree·session_tree·session_before_switch·session_switch. 엔트리 id는 실행마다 달라
# 세션 파일에서 찾아 쓰고, 기록에는 "몇 번째 엔트리인가"로만 남긴다.
TREE_EXT = LOGGER + r"""
import { readdirSync, readFileSync, statSync } from "node:fs";
function entries(): any[] {
	const root = process.env.GJC_CODING_AGENT_DIR + "/sessions";
	const files: string[] = [];
	for (const dir of readdirSync(root)) for (const f of readdirSync(root + "/" + dir)) if (f.endsWith(".jsonl")) files.push(root + "/" + dir + "/" + f);
	files.sort((a, b) => statSync(b).mtimeMs - statSync(a).mtimeMs);
	return readFileSync(files[0], "utf8").split("\n").filter(Boolean).map(l => JSON.parse(l)).filter(e => e.type !== "session");
}
const where = (id: any) => { if (id === null || id === undefined) return id; const list = entries(); const i = list.findIndex(e => e.id === id); return i < 0 ? "missing" : i + ":" + list[i].type + (list[i].message ? ":" + list[i].message.role : ""); };
let mode = "";
export default function (gjc: any) {
	gjc.registerCommand("hop", {
		handler: async (args: string, ctx: any) => {
			const [how, pick] = args.split(" ");
			mode = how;
			const list = entries();
			const users = list.filter(e => e.type === "message" && e.message.role === "user");
			const assistants = list.filter(e => e.type === "message" && e.message.role === "assistant");
			const target = pick === "user0" ? users[0] : pick === "asst0" ? assistants[0] : list[list.length - 1];
			let r: any;
			try { r = await ctx.navigateTree(target.id, { summarize: how.startsWith("sum") }); } catch (e: any) { r = { error: String(e?.message ?? e) }; }
			log("hop", { type: "command" }, ctx, { args, target: where(target.id), r, after: ctx.getContextUsage() ?? "undefined" });
		},
	});
	gjc.registerCommand("again", {
		handler: async (args: string, ctx: any) => {
			mode = args;
			let r: any;
			try { r = await ctx.reload(); r = r === undefined ? "undefined" : r; } catch (e: any) { r = { error: String(e?.message ?? e) }; }
			log("again", { type: "command" }, ctx, { args, r, after: ctx.getContextUsage() ?? "undefined" });
		},
	});
	gjc.on("session_before_tree", async (ev: any) => {
		const p = ev.preparation;
		log("before_tree", { type: ev.type }, undefined, { keys: Object.keys(p).sort(), target: where(p.targetId), old: where(p.oldLeafId), common: where(p.commonAncestorId), entries: p.entriesToSummarize.map((e: any) => e.type + (e.message ? ":" + e.message.role : "")), wants: p.userWantsSummary, signal: typeof ev.signal?.aborted });
		if (mode === "cancel") return { cancel: true };
		if (mode === "sumext") return { summary: { summary: "EXT TREE", details: { by: "ext" } } };
		return undefined;
	});
	gjc.on("session_tree", async (ev: any) => {
		const e = ev.summaryEntry;
		log("tree", { type: ev.type }, undefined, { keys: Object.keys(ev).sort(), newLeaf: where(ev.newLeafId), old: where(ev.oldLeafId), fromExtension: ev.fromExtension ?? "undefined", summary: e ? { type: e.type, summary: e.summary, details: e.details ?? "undefined", fromExtension: e.fromExtension ?? "undefined", keys: Object.keys(e).sort() } : "undefined" });
	});
	gjc.on("session_before_switch", async (ev: any) => {
		log("before_switch", { type: ev.type }, undefined, { keys: Object.keys(ev).sort(), reason: ev.reason, same: typeof ev.targetSessionFile === "string" && ev.targetSessionFile.endsWith(".jsonl") });
		if (mode === "cancel") return { cancel: true };
		return undefined;
	});
	gjc.on("session_switch", async (ev: any) => {
		log("switch", { type: ev.type }, undefined, { keys: Object.keys(ev).sort(), reason: ev.reason, prev: typeof ev.previousSessionFile });
	});
}
"""


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


def setup_common(d):
    agent = d + "/agent"
    os.makedirs(agent, exist_ok=True)
    os.makedirs(d + "/work", exist_ok=True)
    write(agent + "/models.yml", MODELS)


CASES = {}


def case(fn):
    CASES[fn.__name__] = fn
    return fn


@case
def tool(d):
    """(a) zod 도구 등록·호출·답, 던지는 도구, 라이프사이클 사건, before_agent_start 시스템 프롬프트 덧붙임."""
    write(d + "/agent/extensions/main.ts", MAIN_EXT)
    return [("echo_tool", {"text": "hi", "times": 2}), ("fail_tool", {})]


@case
def block(d):
    """(b) tool_call이 bash를 사유와 함께 막고, find는 사유 없이 막는다. read는 지나간다."""
    write(d + "/agent/extensions/main.ts", MAIN_EXT)
    write(d + "/work/data.txt", "hello\n")
    return [("bash", {"command": "echo should-not-run > ran.txt"}), ("find", {"paths": ["*.txt"]}), ("read", {"path": "data.txt"})]


@case
def chain(d):
    """(c) 두 확장의 before_agent_start 사슬(둘째가 첫째의 덧붙임을 본다)과 발견 차례."""
    write(d + "/agent/extensions/a_main.ts", MAIN_EXT)
    write(d + "/agent/extensions/b_second.js", SECOND_EXT.replace(": any", "").replace(": string", ""))
    return []


@case
def disabled(d):
    """(e) disabledExtensions의 extension-module:<이름>이 모듈을 건너뛴다."""
    write(d + "/agent/extensions/a_main.ts", MAIN_EXT)
    write(d + "/agent/extensions/b_second.ts", SECOND_EXT)
    write(d + "/agent/config.yml", "disabledExtensions:\n  - extension-module:a_main\n")
    return [("echo_tool", {"text": "x"})]


@case
def throws(d):
    """(f) 싣다가 던지는 모듈: 다른 모듈은 그대로 실린다."""
    write(d + "/agent/extensions/a_bad.ts", THROWS_EXT)
    write(d + "/agent/extensions/b_second.ts", SECOND_EXT)
    return []


@case
def project(d):
    """(g) 프로젝트 범위 `.gjc/extensions`는 싣지 않는다."""
    write(d + "/work/.gjc/extensions/proj.ts", PROJECT_EXT)
    write(d + "/agent/extensions/b_second.ts", SECOND_EXT)
    return []


@case
def layout(d):
    """(h) package.json 매니페스트와 하위 폴더 index.ts 발견, 설정 `extensions` 경로."""
    write(d + "/agent/extensions/pkg/package.json", json.dumps({"name": "pkg", "gjc": {"extensions": ["./entry.ts"]}}))
    write(d + "/agent/extensions/pkg/entry.ts", PKG_EXT)
    write(d + "/agent/extensions/pkg/index.ts", PROJECT_EXT)
    write(d + "/agent/extensions/idx/index.ts", INDEX_EXT)
    write(d + "/elsewhere/extra.ts", SECOND_EXT)
    write(d + "/agent/config.yml", "extensions:\n  - %s/elsewhere/extra.ts\n" % d)
    return []


@case
def errors(d):
    """처리기 오류: session_start가 던지면 stderr 보고, tool_call이 던지면 호출이 막힌다. before_agent_start가 문자열 프롬프트를 돌려준다."""
    write(d + "/agent/extensions/err.ts", ERRORS_EXT)
    write(d + "/work/data.txt", "hello\n")
    return [("read", {"path": "data.txt"})]


@case
def send(d):
    """sendMessage(followUp+triggerTurn)를 도구 실행 중에 부른다: 턴 끝 follow-up으로 전달되고 message_start에 custom 메시지가 보인다."""
    write(d + "/agent/extensions/send.ts", SEND_EXT)
    return [("echo_tool", {"text": "hi"})]


@case
def result(d):
    """tool_result: 내용·details 바꾸기와 처리기 사슬, 던진 오류 지우기, 성공을 오류로, 오류 글 바꾸기. 막힌 호출·인자 실패에는 오지 않는다."""
    write(d + "/agent/extensions/a_result.ts", RESULT_EXT)
    write(d + "/agent/extensions/b_result.ts", RESULT_SECOND_EXT)
    write(d + "/work/data.txt", "hello\n")
    return [
        ("echo_tool", {"text": "hi"}),
        ("fail_tool", {}),
        ("read", {"path": "data.txt"}),
        ("read", {"path": "missing.txt"}),
        ("find", {"paths": ["*.txt"]}),
        ("echo_tool", {}),
        ("echo_tool", {"text": "t"}),
    ]


@case
def command(d):
    """확장 명령(print): 처리되면 모델로 가지 않고, 던지면 stderr에 알리고, 모르는 이름은 프롬프트로 간다. 같은 이름은 나중 확장이 이긴다."""
    write(d + "/agent/extensions/a_cmd.ts", CMD_EXT)
    write(d + "/agent/extensions/b_cmd.ts", CMD_SECOND_EXT)
    write(d + "/argv.json", json.dumps(["/hello  a b ", "/boom", "/dup x", "/nope here", "/hello"]))
    return []


@case
def command_only(d):
    """명령 하나만 보낸 print: 실행이 없을 때 종료 코드·출력."""
    write(d + "/agent/extensions/a_cmd.ts", CMD_EXT)
    write(d + "/argv.json", json.dumps(["/hello only"]))
    return []


@case
def command_session(d):
    """명령 ctx 세션 메서드(print): 사용량·쉼 기다리기·브로커 전용 거절·compact(지시문)와 압축 뒤 사용량."""
    write(d + "/agent/extensions/a_cmd.ts", CMD_SESSION_EXT)
    write(d + "/agent/config.yml", "compaction:\n  keepRecentTokens: 10\n")
    write(d + "/agent/models.yml", MODELS.replace("contextWindow: 200000", "contextWindow: 30000"))
    write(d + "/argv.json", json.dumps(["first question", "/usage", "/idle", "/prohibit", "second question", "/squash keep the numbers", "/usage", "third question"]))
    return []


@case
def tree_reload(d):
    """명령 ctx navigateTree(취소·확장 요약·기본 요약·사용자 메시지 고르기)와 reload(취소·다시 열기)와 그 사건들(print)."""
    write(d + "/agent/extensions/a_tree.ts", TREE_EXT)
    write(d + "/persist", "")
    write(d + "/argv.json", json.dumps([
        "first question", "second question",
        "/hop cancel asst0", "/hop plain asst0", "third question", "/hop sumext asst0", "/hop sum user0",
        "/again cancel", "/again go", "fourth question",
    ]))
    return []


@case
def send_modes(d):
    """sendMessage deliverAs steer·nextTurn(±triggerTurn)·없음·followUp을 실행 중과 쉴 때 부른다(print)."""
    write(d + "/agent/extensions/a_send.ts", SEND_MODES_EXT)
    # 쉴 때의 steer·triggerTurn은 print에서 원본이 다음 명령과 겨루다 AgentBusyError로 죽는다(원본 결함, 대화형 사례에서 본다).
    # 실행 뒤 숨은 다음 턴(nexttrig)과 다음 명령도 원본에서 드물게 같은 경합으로 죽는다(종료 1·stderr만 다르다).
    write(d + "/argv.json", json.dumps(["first question", "/say plain", "/say next", "second question", "/say follow", "third question"]))
    return [("echo_tool", {"text": "steer"}), ("echo_tool", {"text": "next"}), ("echo_tool", {"text": "nexttrig"})]


@case
def compact_hook(d):
    """session_before_compact 취소·확장 요약과 session_compact 엔트리(print, 명령의 ctx.compact로 부른다)."""
    write(d + "/agent/extensions/a_hook.ts", COMPACT_HOOK_EXT)
    write(d + "/agent/config.yml", "compaction:\n  keepRecentTokens: 10\n")
    write(d + "/agent/models.yml", MODELS.replace("contextWindow: 200000", "contextWindow: 30000"))
    write(d + "/argv.json", json.dumps(["first question", "second question", "/squash cancel", "/squash custom", "third question"]))
    return []


@case
def real(d):
    """사용자 운영 확장 셋(remote-task·dot-scope-guard·omp-gpt62)의 사본을 싣는다: 도구 등록 모양·시스템 프롬프트·오류 출력이 같다. remote_task는 부르지 않는다."""
    src = "/root/.gjc/agent/extensions"
    if os.path.isdir(src):
        shutil.copytree(src, d + "/agent/extensions", ignore=shutil.ignore_patterns("node_modules", "*.db", "*.sqlite*"))
    return []


# 비교하지 않는 차이: print에서 session_start 처리기가 sendMessage(triggerTurn)를 부르면 원본 0.20.0은
# "Extension sendMessage failed: Timed out waiting for prior agent run…" 뒤 AgentBusyError로 죽는다(종료 1, 요청 0).
# gjcn은 그 메시지를 첫 실행의 follow-up으로 전달하고 정상 종료한다. 원본의 경합 결함이라 따르지 않는다.


def run(binary, name):
    d = f"{BASE}/{name}"
    shutil.rmtree(d, ignore_errors=True)
    setup_common(d)
    script = CASES[name](d)
    if binary == ORIG:
        os.makedirs(d + "/.gjc", exist_ok=True)
        os.symlink("/root/.gjc/natives", d + "/.gjc/natives")
    SCRIPT[:] = script
    REQS.clear()
    env = {"PATH": "/root/.bun/bin:/usr/bin:/bin", "HOME": d, "GJC_CODING_AGENT_DIR": d + "/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    prompts = json.load(open(d + "/argv.json")) if os.path.exists(d + "/argv.json") else ["do the thing"]
    # 세션 파일이 있어야 하는 사례(reload·엔트리 id)는 d/persist 표지를 두면 --no-session을 빼고 agent/sessions에 적는다.
    session_flags = [] if os.path.exists(d + "/persist") else ["--no-session"]
    p = subprocess.run([binary, "-p", "--model", "mock/m", *session_flags, *prompts], cwd=d + "/work", env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=180)
    events = []
    if os.path.exists(d + "/events.jsonl"):
        for line in open(d + "/events.jsonl"):
            events.append(json.loads(line))
    ext_tools = []
    marker = []
    results = []
    if REQS:
        for t in REQS[0].get("tools", []):
            f = t.get("function", {})
            if f.get("name") in ("echo_tool", "fail_tool"):
                ext_tools.append(f)
        all_names = [t.get("function", {}).get("name") for t in REQS[0].get("tools", [])]
        ext_tools.append({"positions": [i for i, n in enumerate(all_names) if n in ("echo_tool", "fail_tool")], "count": len(all_names)})
        for r in REQS:
            sys_text = "\n".join(m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]) for m in r["messages"] if m["role"] in ("system", "developer"))
            marker.append({"marker": sys_text.count("EXT-MARKER-APPENDED"), "echo_listed": "echo_tool" in sys_text, "plain": sys_text.startswith("plain string prompt"), "len": len(sys_text) if sys_text.startswith("plain") else None})
        for m in REQS[-1]["messages"]:
            if m["role"] == "tool":
                results.append(m["content"])
        convo = [[m["role"], (m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]))[:80]] for m in REQS[-1]["messages"] if m["role"] not in ("system", "developer")]
    else:
        convo = []
    real = {}
    if name == "real" and REQS:
        real["tools"] = [t.get("function", {}) for t in REQS[0].get("tools", []) if t.get("function", {}).get("name") == "remote_task"]
        real["names"] = [t.get("function", {}).get("name") for t in REQS[0].get("tools", [])]
        real["system"] = "\n".join(m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]) for m in REQS[0]["messages"] if m["role"] in ("system", "developer"))
    ran = os.path.exists(d + "/work/ran.txt")
    stderr = "\n".join(l for l in p.stderr.decode().splitlines() if l.strip())
    return {
        "exit": p.returncode,
        "stdout": p.stdout.decode(),
        "stderr": stderr,
        "events": events,
        "ext_tools": ext_tools,
        "marker": marker,
        "results": results,
        "bash_ran": ran,
        "requests": len(REQS),
        "convo": convo,
        **({"flow": [[m["role"] + ":" + (m["content"] if isinstance(m["content"], str) else " ".join(c.get("text", "") for c in (m["content"] or []) if isinstance(c, dict)) or ",".join(t["function"]["name"] for t in m.get("tool_calls") or []))[:40] for m in r["messages"] if m["role"] != "system" and "<system-reminder>" not in str(m["content"])[:40]] for r in REQS]} if name == "send_modes" else {}),
        **({"real": real} if name == "real" else {}),
        "user_prompts": summary_groups_sorted([[m["content"] if isinstance(m["content"], str) else json.dumps(m["content"]) for m in r["messages"] if m["role"] == "user"][-1:] for r in REQS]),
    }


def summary_groups_sorted(prompts):
    """원본은 분할 턴 압축의 이력 요약과 턴 앞부분 요약을 동시에 보내(Promise.all) 도착 차례가 경합이다. 이어진 요약 요청끼리는 차례 없이 비교한다."""
    out, group = [], []
    for p in prompts + [None]:
        if p is not None and p and "<conversation>" in p[0]:
            group.append(p)
            continue
        out.extend(sorted(group))
        group = []
        if p is not None:
            out.append(p)
    return out


def norm(v):
    s = json.dumps(v, ensure_ascii=False, indent=1, sort_keys=True)
    # 두 실행이 분 경계를 넘나들면 system-reminder의 현재 시각만 달라진다.
    s = re.sub(r"the local time is \d{2}:\d{2}", "the local time is HH:MM", s)
    return s.replace("gjcn", "gjc")


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    names = sys.argv[1:] or list(CASES)
    ok = 0
    total = 0
    for name in names:
        a = run(ORIG, name)
        b = run(NEW, name)
        for key in a:
            total += 1
            if norm(a[key]) == norm(b[key]):
                ok += 1
            else:
                print(f"DIFF {name}.{key}\n--- orig\n{norm(a[key])}\n--- gjcn\n{norm(b[key])}")
        os.makedirs(f"{BASE}/out", exist_ok=True)
        json.dump({"orig": a, "gjcn": b}, open(f"{BASE}/out/{name}.json", "w"), ensure_ascii=False, indent=1)
    print(f"{ok}/{total}")
    return 0 if ok == total else 1


if __name__ == "__main__":
    sys.exit(main())
