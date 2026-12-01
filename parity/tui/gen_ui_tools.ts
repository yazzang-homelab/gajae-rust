// 도구 renderCall/renderResult의 기대 출력(Rust 시험 gjc-ui/tests/tool_render_parity.rs).
// 실행: cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_tools
import { out, REF } from "./gen_fixtures.ts";
import { setup, VARIANTS } from "./gen_ui_convo.ts";

const T = `${REF}/ca/coding-agent/src`;
const TOOL_WIDTHS = [1, 8, 20, 41, 80];

export interface Case {
	args?: unknown;
	/** 결과가 있으면 renderResult도 그린다. */
	result?: { content: { type: string; text?: string }[]; details?: unknown; isError?: boolean };
	opts?: { expanded?: boolean; isPartial?: boolean; spinnerFrame?: number; renderContext?: Record<string, unknown>; expandKey?: string };
}

/** 한 렌더러의 모든 시나리오를 변형(테마·기호)×폭으로 그려 행으로 모은다. */
export async function sweep(tool: string, renderer: any, cases: Case[], use: (v: [string, string]) => Promise<void>, variants = VARIANTS) {
	const { m } = await setup();
	const kb = await import(`${REF}/tui/src/keybindings.ts`);
	const rows: unknown[] = [];
	for (const v of variants) {
		await use(v);
		for (const c of cases) {
			const opts = { expanded: false, isPartial: false, ...c.opts };
			// 확장 키 표시는 전역 키 바인딩에서 읽힌다: 시나리오가 키를 지정하면 그 값으로 등록한다.
			kb.setKeybindings(new kb.KeybindingsManager(opts.expandKey ? { "app.tools.expand": { defaultKeys: opts.expandKey, description: "x" } } : {}));
			const steps: unknown[] = [];
			if (c.args !== undefined && !c.result) {
				const comp = renderer.renderCall(c.args, opts, m.theme);
				for (const w of TOOL_WIDTHS) steps.push([w, comp.render(w)]);
			} else if (c.result) {
				const comp = renderer.renderResult(c.result, opts, m.theme, c.args);
				for (const w of TOOL_WIDTHS) steps.push([w, comp.render(w)]);
			}
			rows.push({ v, tool, args: c.args ?? null, result: c.result ?? null, opts, steps });
		}
	}
	return rows;
}

const text = (t: string) => [{ type: "text", text: t }];

export async function run(): Promise<void> {
	const { use } = await setup();
	const { Settings } = await import(`${REF}/ca/coding-agent/src/config/settings.ts`);
	await Settings.init({ inMemory: true, cwd: "/tmp/tuiref/tmpd", agentDir: "/tmp/tuiref/home/.gjc/agent" });
	const rows: unknown[] = [];

	// ── move_session ──
	const ms = (await import(`${T}/tools/move-session.ts`)).moveSessionToolRenderer;
	const home = process.env.HOME ?? "";
	rows.push(...await sweep("move_session", ms, [
		{ args: { path: "/tmp/한글 경로/세션\t탭" } },
		{ args: { path: "x".repeat(200) } },
		{ args: {} },
		{ args: { path: 3 } },
		{ result: { content: text("ok"), details: { from: `${home}/a/b`, to: "/var/한글/c" } } },
		{ result: { content: text("ok"), details: { from: "x".repeat(130), to: "y" } } },
		{ result: { content: text("ok"), details: undefined } },
		{ result: { content: text("fail"), isError: true, details: { from: "a", to: "b" } } },
	], use));

	// ── search_tool_bm25 ──
	const bm = (await import(`${T}/tools/search-tool-bm25.ts`)).searchToolBm25Renderer;
	const mk = (n: number, long = false) => Array.from({ length: n }, (_, i) => ({
		name: `tool_${i}`, label: long ? `라벨 ${"긴".repeat(90)}` : `Label ${i}`, description: long ? `설명 ${"d".repeat(120)}` : i % 2 ? "" : ` 설명\t${i} `,
		server_name: i % 3 === 0 ? "서버" : undefined, mcp_tool_name: undefined, schema_keys: ["a"], score: 1.23456789 / (i + 1),
	}));
	const det = (tools: unknown[], extra: object = {}) => ({ query: "한글\t질의", limit: 8, total_tools: 20, activated_tools: [], active_selected_tools: ["a", "b"], tools, ...extra });
	rows.push(...await sweep("search_tool_bm25", bm, [
		{ args: { query: "  hi\tthere ", limit: 3 } },
		{ args: { query: "" } },
		{ args: { query: "q", limit: 0 } },
		{ args: { query: 5 } },
		{ result: { content: text("fb line\n긴 줄 " + "z".repeat(150)) } },
		{ result: { content: [] } },
		{ result: { content: text(""), details: det([]) } },
		{ result: { content: text(""), details: det([], { total_tools: 0 }) } },
		{ result: { content: text(""), details: det(mk(3)) } },
		{ result: { content: text(""), details: det(mk(9)) } },
		{ result: { content: text(""), details: det(mk(9)), }, opts: { expanded: true } },
		{ result: { content: text(""), details: det(mk(2, true)) }, opts: { expanded: true } },
	], use));

	// ── goal ──
	const gl = (await import(`${T}/goals/tools/goal-tool.ts`)).goalToolRenderer;
	const goal = (status: string, extra: object = {}) => ({ id: "g", objective: ` ${"긴 목표 ".repeat(30)} `, status, tokensUsed: 1234567, timeUsedSeconds: 3725, ...extra });
	rows.push(...await sweep("goal", gl, [
		...["create", "get", "complete", "resume", "pause", "drop", "weird"].map(op => ({ args: { op, objective: "  목표 설명\t " } })),
		{ args: { op: "create" } },
		{ args: { op: "create", objective: "x".repeat(200) } },
		{ args: {} },
		{ result: { content: text("boom text"), isError: true, details: { op: "get", goal: null } } },
		{ result: { content: [], isError: true } },
		{ result: { content: text("none"), details: { op: "get", goal: null } }, args: { op: "get" } },
		{ result: { content: text("none") }, args: { op: "drop" } },
		...["active", "paused", "complete", "dropped", "blocked"].map(s => ({ result: { content: text("ok"), details: { op: "create", goal: goal(s) } } })),
		{ result: { content: text("ok"), details: { op: "get", goal: goal("active", { timeUsedSeconds: 0, tokensUsed: 5 }) } } },
	], use));

	// ── resolve ──
	const rs = (await import(`${T}/tools/resolve.ts`)).resolveToolRenderer;
	const rd = (o: object) => ({ action: "apply", reason: "이유", label: "plan: 요약 제목", ...o });
	rows.push(...await sweep("resolve", rs, [
		{ args: { action: "apply", reason: " 승인합니다 " } },
		{ args: { action: "discard", reason: "r".repeat(100) } },
		{ args: { action: "discard" } },
		{ result: { content: text("ok"), details: rd({}) } },
		{ result: { content: text("ok"), details: rd({ action: "discard" }) } },
		{ result: { content: text("ok"), details: rd({}), isError: true } },
		{ result: { content: text("ok"), details: rd({ action: "discard" }), isError: true } },
		{ result: { content: text("ok"), details: rd({ label: "라벨만" }) } },
		{ result: { content: text("ok"), details: rd({ label: ": 앞콜론", reason: "  " }) } },
		{ result: { content: text("ok"), details: rd({ label: `${"긴".repeat(40)}: ${"제목".repeat(30)}` }) } },
		{ result: { content: text("ok") } },
	], use));

	out("ui_tools_small", rows);

	// ── find ──
	const fd = (await import(`${T}/tools/find.ts`)).findToolRenderer;
	const many = (n: number) => Array.from({ length: n }, (_, i) => (i % 4 === 3 ? `src/디렉토리${i}/` : `src/한글/파일_${i}.${["ts", "rs", "md", "json"][i % 4]}`));
	const fr: unknown[] = [];
	fr.push(...await sweep("find", fd, [
		{ args: { paths: ["src", "한글/경로"], limit: 5 } },
		{ args: {} },
		{ args: { paths: [] } },
		{ args: { limit: 0 } },
		{ result: { content: text("a"), isError: true, details: { error: "깨짐\n둘째" } } },
		{ result: { content: text("boom"), isError: true } },
		{ result: { content: [], isError: true } },
		{ result: { content: text("No files found") } },
		{ result: { content: text("   ") } },
		{ result: { content: [] } },
		{ result: { content: text(many(12).join("\n")) }, args: { paths: ["src"] } },
		{ result: { content: text(many(12).join("\n")) }, args: { paths: ["src"] }, opts: { expanded: true } },
		{ result: { content: text("a.ts\n\n  \nb\u001b]0;x\u0007.ts") } },
		{ result: { content: text("x"), details: { fileCount: 0, files: [] } }, args: { paths: ["p"] } },
		{ result: { content: text("x"), details: { fileCount: 0, files: [], missingPaths: ["m1", "m2"] } } },
		{ result: { content: text("x"), details: { fileCount: 3, files: many(3), scopePath: "src/한글" } }, args: { paths: ["src"] } },
		{ result: { content: text("x"), details: { fileCount: 12, files: many(12), truncated: true, resultLimitReached: 12, cwd: "/w" } } },
		{ result: { content: text("x"), details: { fileCount: 12, files: many(12), meta: { limits: { resultLimit: { reached: 100 } }, truncation: { truncatedBy: "lines", artifactId: "7" } }, missingPaths: ["z"] } } },
		{ result: { content: text("x"), details: { fileCount: 12, files: many(12), truncation: { truncatedBy: "bytes" } } }, opts: { expanded: true } },
		{ result: { content: text("x"), details: { fileCount: 2, files: ["a\nb.ts", "dir\u001b[31m/", "\u0007x.rs"] } } },
	], use));
	out("ui_tools_find", fr);

	// ── search ──
	const sr = (await import(`${T}/tools/search.ts`)).searchToolRenderer;
	const grp = (nf: number, nm: number) => Array.from({ length: nf }, (_, f) => [`## 파일${f}.ts`, ...Array.from({ length: nm }, (_, m) => `*${f * 10 + m}│한글 일치 줄 ${m} ${"x".repeat(30)}`)].join("\n")).join("\n\n");
	const srr: unknown[] = [];
	srr.push(...await sweep("search", sr, [
		{ args: { pattern: "한글\tfoo", paths: ["src", "lib"], i: true, gitignore: false, skip: 3, timeout: 9 } },
		{ args: { pattern: "", timeout: 5, skip: 0 } },
		{ args: { pattern: "p", paths: [], gitignore: true, timeout: 0 } },
		{ result: { content: text("x"), isError: true, details: { error: "정규식 오류" } } },
		{ result: { content: [], isError: true } },
		{ result: { content: text("No matches found") } },
		{ result: { content: text("") } },
		{ result: { content: text("a\n\nb\nc\u001b]0;t\u0007d\n1\n2\n3\n4\n5\n6\n7\n8") }, args: { pattern: "q" } },
		{ result: { content: text("a\nb\nc\nd\ne\nf\ng\nh"), details: { displayContent: "disp1\ndisp2" } }, args: { pattern: "q" }, opts: { expanded: true } },
		{ result: { content: text("x"), details: { matchCount: 0, fileCount: 0 } }, args: { pattern: "z" } },
		{ result: { content: text("x"), details: { matchCount: 0, fileCount: 0, missingPaths: ["m"] } } },
		{ result: { content: text(""), details: { matchCount: 4, fileCount: 2, displayContent: grp(2, 2), scopePath: "src", searchPath: "/w" } }, args: { pattern: "k" } },
		{ result: { content: text(""), details: { matchCount: 40, fileCount: 8, displayContent: grp(8, 4), fileLimitReached: 8, perFileLimitReached: 4, truncated: true } }, args: { pattern: "k" } },
		{ result: { content: text(""), details: { matchCount: 40, fileCount: 8, displayContent: grp(8, 4), fileLimitReached: 8, perFileLimitReached: 4, truncated: true } }, args: { pattern: "k" }, opts: { expanded: true } },
		{ result: { content: text(grp(3, 2)), details: { matchCount: 6, fileCount: 3, meta: { truncation: { truncatedBy: "lines", artifactId: "9" }, limits: { columnTruncated: { maxColumn: 300 } } }, missingPaths: ["a", "b"] } } },
		{ result: { content: text(grp(1, 3)), details: { matchCount: 3, fileCount: 1, meta: { truncation: { truncatedBy: "bytes" } } } }, opts: { expanded: true } },
		{ result: { content: text("# dir/\n## a.ts (3 replacements)\n*1│x\n\n# root.ts\n*2│y\n"), details: { matchCount: 2, fileCount: 2 } } },
	], use));
	out("ui_tools_search", srr);

	// ── write ──
	const wr = (await import(`${T}/tools/write.ts`)).writeToolRenderer;
	const body = (n: number) => Array.from({ length: n }, (_, i) => `줄 ${i + 1}\t탭 ${"w".repeat(i % 5 * 10)}`).join("\n");
	const diag = (n: number, errored = true) => ({ errored, summary: "2 error(s), 1 warning(s)", messages: ["src/a.ts:3:5 [error] 타입 불일치 [TS2322]", "src/a.ts:1:1 [warning] 미사용", "src/b.rs:9:2 [error] 한글 메시지", "plain unparsed\tmsg", ...Array.from({ length: n }, (_, i) => `src/c${i}.ts:${i + 1}:1 [info] note ${i}`)] });
	const wrr: unknown[] = [];
	wrr.push(...await sweep("write", wr, [
		{ args: { path: `${home}/proj/한글.ts` } },
		{ args: { file_path: "/etc/x.rs", content: "" } },
		{ args: {} },
		{ args: { path: "a.md", content: body(3) }, opts: { spinnerFrame: 2 } },
		{ args: { path: "a.md", content: body(30) }, opts: { spinnerFrame: 0 } },
		{ args: { path: "a.md", content: "one" } },
		{ args: { path: "x", content: "\u001b[31mred\u001b[0m\r\nCR" } },
		{ result: { content: text("ok") }, args: { path: "a.ts", content: body(3) } },
		{ result: { content: text("ok") }, args: { path: "a.ts", content: body(3) }, opts: { expanded: true } },
		{ result: { content: text("ok") }, args: { path: "a.ts", content: body(20) } },
		{ result: { content: text("ok") }, args: { path: "a.ts", content: body(20) }, opts: { expanded: true } },
		{ result: { content: text("ok") }, args: { path: "a.ts", content: "x" } },
		{ result: { content: text("ok") }, args: { path: `${home}/h.json` } },
		{ result: { content: text("ok") } },
		{ result: { content: text("ok"), details: { diagnostics: diag(0) } }, args: { path: "a.ts", content: "x\ny" } },
		{ result: { content: text("ok"), details: { diagnostics: diag(8, false) } }, args: { path: "a.ts", content: "x\ny" } },
		{ result: { content: text("ok"), details: { diagnostics: diag(8) } }, args: { path: "a.ts", content: "x\ny" }, opts: { expanded: true } },
		{ result: { content: text("ok"), details: { diagnostics: { errored: false, summary: "none", messages: [] } } }, args: { path: "a.ts", content: "x" } },
	], use));
	out("ui_tools_write", wrr);

	// ── todo_write ──
	const tw = (await import(`${T}/tools/todo-write.ts`)).todoWriteToolRenderer;
	const st = ["pending", "in_progress", "completed", "abandoned"];
	const phase = (name: string, n: number, notes = false) => ({ name, tasks: Array.from({ length: n }, (_, i) => ({ content: `작업 ${i} ${"긴".repeat(i * 7)}`, status: st[i % 4], ...(notes && i % 2 ? { notes: ["메모 하나\n둘째 줄", { a: 1 }, "셋째"].slice(0, 1 + (i % 3)) } : {}) })) });
	const tdr: unknown[] = [];
	tdr.push(...await sweep("todo_write", tw, [
		{ args: { ops: [{ op: "init", phase: "한글 단계", items: ["a", "b"] }, { op: "done", task: "t1" }, { task: "x", phase: "p", items: ["z"] }, {}] } },
		{ args: {} },
		{ args: { ops: [] } },
		{ result: { content: text("boom"), isError: true } },
		{ result: { content: text("") } },
		{ result: { content: [] } },
		{ result: { content: text("No todos here"), details: { phases: [], storage: "session" } } },
		{ result: { content: text("x"), details: { phases: [{ name: "빈", tasks: [] }], storage: "memory" } } },
		{ result: { content: text("x"), details: { phases: [phase("단일", 3)], storage: "session" } } },
		{ result: { content: text("x"), details: { phases: [phase("단일", 12)], storage: "session" } } },
		{ result: { content: text("x"), details: { phases: [phase("단일", 12)], storage: "session" } }, opts: { expanded: true } },
		{ result: { content: text("x"), details: { phases: [phase("기초", 4, true), phase("Core", 3, true), phase("빈", 0), phase("마무리", 10, true)], storage: "session" } } },
		{ result: { content: text("x"), details: { phases: [phase("기초", 4, true), phase("Core", 3, true)], storage: "session" } }, opts: { expanded: true } },
		{ result: { content: text("x"), details: { phases: Array.from({ length: 14 }, (_, i) => phase(`P${i}`, 1)), storage: "session" } } },
	], use));
	out("ui_tools_todo", tdr);

	// ── ask ──
	const ak = (await import(`${T}/tools/ask.ts`)).askToolRenderer;
	const opts = (...l: string[]) => l.map(label => ({ label }));
	const askr: unknown[] = [];
	askr.push(...await sweep("ask", ak, [
		{ args: {} },
		{ args: { question: "" } },
		{ args: { question: "무엇을 **선택**할까요?\n\n- 가\n- 나" } },
		{ args: { question: "q", multi: true, options: opts("한글 `코드` 옵션", "**굵게** 긴 옵션 ".repeat(6), "3. 숫자 시작") } },
		{ args: { question: "q", options: [] } },
		{ args: { questions: [{ id: "a", question: "첫째?", options: opts("x", "y"), multi: true }, { id: "한글", question: "둘째 질문\n긴 줄 ".repeat(4), options: [] }, { id: "c", question: "셋째", options: opts("only") }] } },
		{ args: { questions: [] , question: "단일로 폴백" } },
		{ result: { content: text("fb"), details: undefined } },
		{ result: { content: [] } },
		{ result: { content: text("") } },
		{ result: { content: text("fb text"), details: {} } },
		{ result: { content: text("x"), details: { question: "q?", selectedOptions: ["a", "**b**"] } } },
		{ result: { content: text("x"), details: { question: "q?", selectedOptions: [], customInput: "직접\n입력 둘째줄" } } },
		{ result: { content: text("x"), details: { question: "q?", selectedOptions: ["a"], clarificationQuestion: "뭐라고?" } } },
		{ result: { content: text("x"), details: { question: "q?", selectedOptions: [] } } },
		{ result: { content: text("x"), details: { question: "q?" } } },
		{ result: { content: text("x"), details: { results: [
			{ id: "a", question: "첫째", options: ["x"], multi: false, selectedOptions: ["x", "y"] },
			{ id: "b", question: "둘째", options: [], multi: false, selectedOptions: [], customInput: "자유\n서술" },
			{ id: "c", question: "셋째", options: [], multi: false, selectedOptions: [], clarificationQuestion: "왜?" },
			{ id: "d", question: "넷째", options: [], multi: false, selectedOptions: [] },
		] } } },
		{ result: { content: text("x"), details: { results: [{ id: "a", question: "첫째", options: [], multi: false, selectedOptions: [] }] } } },
	], use));
	out("ui_tools_ask", askr);

	// ── read ──
	const rd2 = (await import(`${T}/tools/read.ts`)).readToolRenderer;
	const trunc = (extra: object = {}) => ({ direction: "head", truncatedBy: "lines", totalLines: 500, totalBytes: 20000, outputLines: 100, outputBytes: 4000, shownRange: { start: 1, end: 100 }, nextOffset: 101, ...extra });
	const code = (n: number) => Array.from({ length: n }, (_, i) => `fn 한글_${i}() { /* 탭\t */ }`).join("\n");
	const rr: unknown[] = [];
	rr.push(...await sweep("read", rd2, [
		{ args: {} },
		{ args: { path: `${home}/p/한글.rs` } },
		{ args: { file_path: "a.ts", offset: 5 } },
		{ args: { path: "a.ts", limit: 10 } },
		{ args: { path: "a.ts", offset: 5, limit: 10 } },
		{ args: { path: "https://example.com/a/b/c?x=1", raw: true } },
		{ args: { path: "www.example.com" } },
		{ result: { content: text("Error: 파일 없음\n둘째"), isError: true }, args: { path: "nope.ts", offset: 2 } },
		{ result: { content: [], isError: true }, args: {} },
		{ result: { content: text("Error: net fail"), isError: true }, args: { path: "https://ex.com/p" } },
		{ result: { content: text("Error: x"), isError: true, details: { kind: "url", url: "https://a.com/x", finalUrl: "https://b.com/y", contentType: "text/html", method: "GET", truncated: false, notes: [] } } },
		{ result: { content: text("a\nb"), details: { kind: "url", url: "https://a.com/x", finalUrl: "https://a.com/x", contentType: "text/html", method: "GET", truncated: false, notes: [] } } },
		{ result: { content: text("preamble\n---\n\n본문 1\n\n본문 2\n\n본문 3\n본문 4\n본문 5"), details: { kind: "url", url: "https://a.com/x", finalUrl: "https://www.b.com/한글/" + "p".repeat(80), contentType: "", method: "fetch", truncated: true, notes: ["n1", "n2"], meta: { truncation: trunc({ artifactId: "5" }) } } } },
		{ result: { content: text("preamble\n---\n\n본문 1\n\n본문 2\n\n본문 3\n본문 4\n본문 5"), details: { kind: "url", url: "https://a.com", finalUrl: "https://a.com", contentType: "text/plain", method: "GET", truncated: false, notes: [] } }, opts: { expanded: true } },
		{ result: { content: text(""), details: { kind: "url", url: "https://a.com", finalUrl: "https://a.com", contentType: "text/plain", method: "GET", truncated: false, notes: [] } } },
		{ result: { content: text("plain 내용\n둘째 줄"), details: {} }, args: { path: "a.txt" } },
		{ result: { content: text(code(30)), details: { displayContent: { text: code(30), startLine: 1 } } }, args: { path: "src/a.rs" } },
		{ result: { content: text(code(30)), details: { displayContent: { text: code(30), startLine: 1 } } }, args: { path: "src/a.rs" }, opts: { expanded: true } },
		{ result: { content: text(code(3) + "\n\n[Showing lines 1-3 of 500 lines. Use :4 to continue]"), details: { meta: { truncation: trunc({ outputLines: 3 }) } } }, args: { path: "a.ts:1-3" } },
		{ result: { content: text(code(3)), details: { resolvedPath: "/abs/a.ts", meta: { truncation: trunc({ artifactId: "7", noticeOwner: "body" }) } } }, args: { path: "a.ts" } },
		{ result: { content: text(code(3)), details: { meta: { truncation: trunc({ noticeOwner: "body", totalLines: 3, outputLines: 3, totalBytes: 100, outputBytes: 100 }) } } }, args: { path: "a.ts" } },
		{ result: { content: text(code(3)), details: { truncation: { firstLineExceedsLimit: true, outputBytes: 51200, totalBytes: 99999 }, meta: { truncation: trunc({ artifactId: "9" }) } } }, args: { path: "a.ts" } },
		{ result: { content: text(code(3)), details: { truncation: { firstLineExceedsLimit: true, totalBytes: 2048 }, meta: { truncation: trunc() } } }, args: { path: "a.ts" } },
		{ result: { content: text(code(2)), details: { suffixResolution: { from: "a.tsx", to: `${home}/a.ts` } } }, args: { path: "a.tsx" } },
		{ result: { content: text(code(2)), details: { summary: { lines: 10, elidedSpans: 1, elidedLines: 4 }, conflictCount: 1 } }, args: { path: "a.ts" } },
		{ result: { content: text(code(2)), details: { summary: { lines: 10, elidedSpans: 3, elidedLines: 4 }, conflictCount: 3 } }, args: { path: "a.ts" } },
		{ result: { content: text("# 제목\n\n- 목록\n- **굵게**\n\n```ts\nlet a = 1;\n```"), details: { contentType: "text/markdown" } }, args: { path: "r.md" } },
		{ result: { content: text("# 제목\n\n- 목록"), details: { contentType: "text/markdown" } }, args: { path: "r.md:raw" } },
		{ result: { content: text("# 제목\n\n- 목록"), details: { contentType: "text/markdown" } }, args: { path: "r.md:2-5:raw" } },
		{ result: { content: text("# 제목\n\n- 목록"), details: { contentType: "text/markdown" } }, args: { path: "r.md:2-5" } },
		{ result: { content: text("# 제목"), details: { contentType: "text/markdown" } }, args: { path: "r.md", raw: true } },
		{ result: { content: [{ type: "text", text: "img info\nline2" }, { type: "image", data: "AAAA", mimeType: "image/png" }] }, args: { path: "p.png" } },
		{ result: { content: [{ type: "image", data: "AAAA", mimeType: "image/png" }] }, args: {} },
		{ result: { content: [{ type: "image", data: "AAAA", mimeType: "image/png" }], details: { suffixResolution: { from: "x.pn", to: "x.png" }, meta: { truncation: trunc() } } }, args: { path: "x.pn" } },
		{ result: { content: text("한글 " + "긴 줄 ".repeat(60)) }, args: { path: "w.txt" } },
		{ result: { content: text(""), details: {} } },
	], use));
	out("ui_tools_read", rr);

	// ── bash ──
	const bs = (await import(`${T}/tools/bash.ts`)).bashToolRenderer;
	const long = Array.from({ length: 30 }, (_, i) => `출력 줄 ${i} ${"x".repeat(i % 7 * 12)}`).join("\n");
	const br: unknown[] = [];
	const bt = (extra: object = {}) => ({ direction: "tail", truncatedBy: "lines", totalLines: 500, totalBytes: 20000, outputLines: 30, outputBytes: 4000, shownRange: { start: 471, end: 500 }, ...extra });
	br.push(...await sweep("bash", bs, [
		{ args: {} },
		{ args: { command: "ls -la\t한글" } },
		{ args: { command: "echo hi", cwd: "/tmp/tuiref/sub", env: { b: "2", A: "x\"$y`z\\", _u: "1", a: "l\n", B9: "t\tab" } } },
		{ args: { command: "echo hi", cwd: "/tmp/tuiref", __partialJson: '{"command":"echo hi","env":{"FOO":"ba\\"r\\n\\u00e9","BAZ":"par' } },
		{ args: { command: "x", env: { K: "v" }, __partialJson: '{"env":{"K":"old","Z":"zz"}' }, opts: { expandKey: "ctrl+o" } },
		{ args: { command: "echo", cwd: `${home}/elsewhere` } },
		{ args: { command: Array.from({ length: 12 }, (_, i) => `echo 줄 ${i}`).join("\n") } },
		{ args: { command: Array.from({ length: 12 }, (_, i) => `echo 줄 ${i}`).join("\n") }, opts: { expanded: true } },
		{ args: { command: Array.from({ length: 12 }, (_, i) => `echo ${"긴".repeat(40)} ${i}`).join("\n") }, opts: { expandKey: "ctrl+o" } },
		{ args: { command: Array.from({ length: 8 }, (_, i) => `echo ${i}`).join("\n") }, opts: { renderContext: { expanded: true } } },
		{ result: { content: text("hello\n한글 출력") }, args: { command: "echo hello" } },
		{ result: { content: text("") }, args: { command: "true" } },
		{ result: { content: text("   \n") } },
		{ result: { content: text("out") }, opts: { isPartial: true }, args: { command: "sleep 1" } },
		{ result: { content: text("fail output\ncode 1"), isError: true }, args: { command: "false" } },
		{ result: { content: text(long) }, args: { command: "seq 30" } },
		{ result: { content: text(long) }, args: { command: "seq 30" }, opts: { expandKey: "ctrl+o" } },
		{ result: { content: text(long) }, args: { command: "seq 30" }, opts: { expanded: true } },
		{ result: { content: text("x"), details: { timeoutSeconds: 30 } }, args: { command: "c" } },
		{ result: { content: text("x"), details: { timeoutSeconds: 30, requestedTimeoutSeconds: 600 } }, args: { command: "c" } },
		{ result: { content: text("x"), details: { timeoutSeconds: 30, requestedTimeoutSeconds: 30 } }, args: { command: "c" } },
		{ result: { content: text("x") }, args: { command: "c" }, opts: { renderContext: { timeout: 90, output: "ctx 출력\n둘째", previewLines: 1 } } },
		{ result: { content: text(long), details: { meta: { truncation: bt({ artifactId: "3" }) } } }, args: { command: "seq" } },
		{ result: { content: text(long), details: { meta: { truncation: bt({ artifactId: "3" }) } } }, args: { command: "seq" }, opts: { expanded: true, renderContext: { isFullOutput: true } } },
		{ result: { content: text(long), details: { meta: { truncation: bt() } } }, args: { command: "seq" }, opts: { expanded: true } },
		{ result: { content: text("body\n\n[Showing last 30 of 500 lines]"), details: { meta: { truncation: bt() } } }, args: { command: "seq" } },
		{ result: { content: text("a\tb\r\nc") }, args: { command: "printf" } },
		{ result: { content: text(long) }, opts: { renderContext: { expanded: true, previewLines: 3 } } },
		{ result: { content: text("x") }, args: { command: Array.from({ length: 12 }, (_, i) => `echo ${i}`).join("\n") } },
	], use));
	out("ui_tools_bash", br);

	// ── diff(modes/components/diff.ts) ──
	const dfm = await import(`${T}/modes/components/diff.ts`);
	const edLn = (p: string, n: number, c: string) => `${p}${n}|${c}`;
	const long1 = "x".repeat(300), long2 = "z".repeat(700);
	const dfCases: { diff: string; filePath?: string }[] = [
		{ diff: [edLn(" ", 1, "const a = 1;"), edLn("-", 2, "const b = 2;"), edLn("+", 2, "const b = 3;"), edLn(" ", 3, "end")].join("\n"), filePath: "a.ts" },
		{ diff: [edLn("-", 5, "\tfoo(bar, baz);"), edLn("+", 5, "\tfoo(bar, qux);")].join("\n") },
		{ diff: [edLn("-", 5, "    한글 단어 하나"), edLn("+", 5, "    한글 단어 둘")].join("\n") },
		{ diff: [edLn("-", 1, "a b c"), edLn("-", 2, "d"), edLn("+", 1, "A B"), edLn("+", 2, "E"), edLn("+", 3, "F")].join("\n") },
		{ diff: [edLn(" ", 9, "..."), edLn(" ", 10, "x"), edLn("+", 11, "\t\t  new\tline"), edLn("-", 11, "old")].join("\n"), filePath: "b.py" },
		{ diff: [edLn("-", 1, "same words"), edLn("+", 1, "same  words")].join("\n") },
		{ diff: [edLn("-", 1, long1 + " a"), edLn("+", 1, long1 + " b")].join("\n") },
		{ diff: [edLn("-", 1, long2 + " a"), edLn("+", 1, long2 + " b")].join("\n") },
		{ diff: [edLn("-", 1, "prefix middle suffix"), edLn("+", 1, "prefix MID suffix")].join("\n") },
		{ diff: [edLn("-", 1, "foo(a)"), edLn("+", 1, "foo(a, b)")].join("\n") },
		{ diff: [edLn("-", 10, "x"), edLn("+", 10, "y"), edLn(" ", 11, "z"), edLn("+", 12, "w"), edLn(" ", 100, "z")].join("\n") },
		{ diff: "-1 legacy old\n+1 legacy new\n 2 edCtx\nplain text line\n\ttabbed\n" },
		{ diff: " \n+\n-\n" },
		{ diff: [edLn("+", 1, "a\u001b[31mb"), edLn(" ", 2, "   ")].join("\n") },
	];
	const dfOut: unknown[] = [];
	for (const v of VARIANTS) {
		await use(v);
		for (const d of dfCases) dfOut.push({ v, diff: d.diff, filePath: d.filePath ?? null, out: dfm.renderDiff(d.diff, { filePath: d.filePath }) });
	}
	out("ui_diff", dfOut);

	// ── edit ──
	const edR = (await import(`${T}/edit/renderer.ts`)).editToolRenderer;
	const edRd: any = (t: string, o?: { filePath?: string }) => dfm.renderDiff(t, o);
	edRd.toJSON = () => true;
	const edCtx = (extra: object = {}) => ({ renderDiff: edRd, ...extra });
	const edBig = Array.from({ length: 30 }, (_, i) => [edLn("-", i * 20 + 1, `old ${i}`), edLn("+", i * 20 + 1, `new ${i}`), edLn(" ", i * 20 + 2, "edCtx")]).flat().join("\n");
	const edSmall = [edLn(" ", 1, "const a = 1;"), edLn("-", 2, "const b = 2;"), edLn("+", 2, "const b = 3;"), edLn("+", 3, "한글 줄 추가")].join("\n");
	const edDiag = { errored: true, summary: "1 error", messages: ["/p/a.ts:3:4 [error] boom (TS2304)", "/p/a.ts:5:1 [warning] w"] };
	const edAp = (body: string) => `*** Begin Patch\n${body}\n*** End Patch`;
	const edRows: unknown[] = [];
	edRows.push(...await sweep("edit", edR, [
		{ args: { path: "src/한글.ts", edits: [{ old_text: "a", new_text: "b" }] } },
		{ args: { path: "src/a.rs", edits: [{ op: "create", diff: "x" }] } },
		{ args: { path: "src/a.rs", edits: [{ op: "delete" }] } },
		{ args: { path: "src/a.rs", rename: "src/b.rs", op: "update" }, opts: { expanded: true } },
		{ args: { path: "src/a.rs", rename: "src/b.rs", op: "update" } },
		{ args: { path: "a.ts", edits: [{ path: "a.ts" }, { path: "b.ts" }, { path: "a.ts" }] }, opts: { spinnerFrame: 2 } },
		{ args: { path: "a.ts", diff: "l1\nl2\n\t탭\n" + "긴".repeat(60), newText: "n" }, opts: { expanded: true } },
		{ args: { path: "a.ts", diff: edSmall, op: "update" }, opts: { expanded: true, isPartial: true } },
		{ args: { path: "a.ts", diff: Array.from({ length: 20 }, (_, i) => edLn("+", i + 1, `l${i}`)).join("\n"), op: "update" }, opts: { expanded: true } },
		{ args: { path: "a.ts", previewDiff: edSmall }, opts: { expanded: true } },
		{ args: { path: "a.ts", newText: Array.from({ length: 9 }, (_, i) => `줄 ${i}`).join("\n") }, opts: { expanded: true } },
		{ args: { path: "a.ts", patch: "p1\np2" }, opts: { expanded: true } },
		{ args: { path: "a.ts" }, opts: { expanded: true, renderContext: edCtx({ editStreamingFallback: "fallback 텍스트" }) } },
		{ args: { path: "a.ts" }, opts: { expanded: true, renderContext: edCtx({ perFileDiffPreview: [{ path: "a.ts", diff: edSmall }, { path: "b.ts", error: "미리보기 오류\tx" }, { path: "c.ts" }] }) } },
		{ args: { __partialJson: '{"edits":[{"path":"a.ts"},{"path":"b/한글\\u00e9' }, opts: { isPartial: true } },
		{ args: { __partialJson: '{"path":"x\\' }, opts: { isPartial: true } },
		{ args: { input: edAp("*** Update File: a.ts\n@@\n-x\n+y\n*** Add File: b.ts\n+z") } },
		{ args: { input: edAp("*** Update File: a.ts\n*** Move to: c.ts\n@@\n-x\n+y") }, opts: { expanded: true } },
		{ args: { input: "*** Begin Patch\n*** Delete File: a.ts" }, opts: { isPartial: true } },
		{ args: { input: "garbage" }, opts: { expanded: true } },
		{ args: { input: "§a.ts\n≔1ab\nx\n§'b c.ts'\n*** End Patch\n§z" }, opts: { renderContext: { editMode: "hashline" } } },
		{ args: { input: "no header", path: "p.ts" }, opts: { renderContext: { editMode: "hashline" } } },
		// ── 결과 ──
		{ result: { content: text("ok"), details: { diff: edSmall, path: "/p/a.ts", firstChangedLine: 2 } }, args: { path: "a.ts" } },
		{ result: { content: text("ok"), details: { diff: edSmall, path: "/p/a.ts", firstChangedLine: 2 } }, args: { path: "a.ts" }, opts: { expanded: true, renderContext: edCtx() } },
		{ result: { content: text("ok"), details: { diff: edSmall } }, args: { path: "a.ts" }, opts: { expanded: true } },
		{ result: { content: text("ok"), details: { diff: edBig } }, args: { path: "a.ts" }, opts: { expanded: true, renderContext: edCtx() } },
		{ result: { content: text("ok"), details: { diff: edBig } }, args: { path: "a.ts" }, opts: { expanded: true } },
		{ result: { content: text("ok"), details: { diff: edSmall, diagnostics: edDiag } }, args: { path: "a.ts" } },
		{ result: { content: text("ok"), details: { diff: edSmall, diagnostics: edDiag } }, args: { path: "a.ts" }, opts: { expanded: true, renderContext: edCtx() } },
		{ result: { content: text("ok"), details: { diff: "", op: "create", move: "z.ts" } }, args: { path: "a.ts" }, opts: { expanded: true } },
		{ result: { content: text("fail\n둘째"), isError: true }, args: { path: "a.ts" } },
		{ result: { content: text("fail\n둘째\ttab"), isError: true }, args: { path: "a.ts" }, opts: { expanded: true } },
		{ result: { content: text("fail"), isError: true, details: { displayErrorText: "표시용 오류", errorText: "e" } }, args: { path: "a.ts" } },
		{ result: { content: text("fail"), isError: true, details: { errorText: "상세 오류 " + "긴".repeat(60) } }, args: { path: "a.ts" } },
		{ result: { content: text("  \n  "), isError: true }, args: { path: "a.ts" } },
		{ result: { content: text("ok"), details: { diff: "" } }, args: { path: "a.ts" }, opts: { renderContext: edCtx({ editDiffPreview: { diff: edSmall, firstChangedLine: 7 } }) , expanded: true } },
		{ result: { content: text("ok") }, args: { path: "a.ts" }, opts: { renderContext: edCtx({ editDiffPreview: { error: "프리뷰 오류" } }), expanded: true } },
		{ result: { content: text("ok") }, args: { path: "a.ts" }, opts: { renderContext: edCtx({ editDiffPreview: { diff: edSmall, firstChangedLine: 7 } }) } },
		{ result: { content: text("ok"), details: { diff: edSmall } }, args: { input: edAp("*** Update File: q.ts\n@@\n-a\n+b") } },
		{ result: { content: text("ok"), details: { diff: edSmall } }, args: { edits: [{ path: "e.ts", op: "create", firstChangedLine: 4 }] } },
		// 다중 파일
		{ result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: edSmall, firstChangedLine: 2 }, { path: "b.ts", diff: "", isError: true, errorText: "b 실패" }, { path: "c.ts", diff: edBig, op: "create", diagnostics: edDiag }] } }, args: { edits: [{ path: "a.ts" }, { path: "b.ts" }, { path: "c.ts" }] } },
		{ result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: edSmall }, { path: "b.ts", diff: edBig, move: "m.ts" }] } }, args: { edits: [{ path: "a.ts" }, { path: "b.ts", rename: "n.ts" }] }, opts: { expanded: true, renderContext: edCtx() } },
		{ result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: edSmall }] } }, args: { edits: [{ path: "a.ts" }, { path: "b.ts" }, { path: "c.ts" }] }, opts: { isPartial: true, spinnerFrame: 1 } },
		{ result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: edSmall }] } }, args: { edits: [{ path: "a.ts" }, { path: "b.ts" }] }, opts: { isPartial: true, renderContext: edCtx({ perFileDiffPreview: [{ path: "a.ts", diff: edBig, firstChangedLine: 9 }, { path: "b.ts", error: "x" }] }), expanded: true } },
		{ result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: edSmall }, { path: "b.ts", diff: edSmall }] } }, args: { input: edAp("*** Update File: a.ts\n@@\n-a\n+b\n*** Update File: b.ts\n*** Move to: r.ts\n@@\n-a\n+b") }, opts: { renderContext: { editMode: "apply_patch" } } },
	], use));
	out("ui_tools_edit", edRows);

	// ── BashExecutionComponent(!cmd 사용자 실행 블록) ──
	const be = await import(`${T}/modes/components/bash-execution.ts`);
	const lines = (n: number, p = "줄") => Array.from({ length: n }, (_, i) => `${p} ${i}`).join("\n");
	type Op = { op: string; gap?: boolean; [k: string]: unknown };
	const beTr = { direction: "tail", truncatedBy: "lines", totalLines: 500, totalBytes: 20000, outputLines: 30, outputBytes: 4000, shownRange: { start: 471, end: 500 } };
	const beScen: { command: string; exclude?: boolean; ops: Op[] }[] = [
		{ command: "echo 한글", ops: [{ op: "render" }, { op: "append", chunk: "hello\n" }, { op: "render" }, { op: "append", chunk: "wor", gap: true }, { op: "append", chunk: "dropped" }, { op: "append", chunk: "ld\n둘째", gap: true }, { op: "render" }] },
		{ command: "seq 100", exclude: true, ops: [{ op: "append", chunk: lines(100) }, { op: "render" }, { op: "expand", v: true }, { op: "render" }, { op: "expand", v: false }, { op: "complete", exitCode: 0 }, { op: "render" }] },
		{ command: "false", ops: [{ op: "complete", exitCode: 1, output: lines(30) }, { op: "render" }, { op: "expand", v: true }, { op: "render" }] },
		{ command: "kill", ops: [{ op: "complete", exitCode: 137, signal: "SIGKILL", output: "x\ty\r\nz" }, { op: "render" }] },
		{ command: "sleep", ops: [{ op: "append", chunk: "partial" }, { op: "complete", cancelled: true }, { op: "render" }] },
		{ command: "long", ops: [{ op: "complete", exitCode: 0, output: "가".repeat(2500) + "\n" + "x".repeat(4100) + "\nshort" }, { op: "render" }, { op: "expand", v: true }, { op: "render" }] },
		{ command: "trunc", ops: [{ op: "complete", exitCode: 0, output: lines(5), truncation: beTr }, { op: "render" }] },
		{ command: "empty", ops: [{ op: "complete", exitCode: undefined, output: "" }, { op: "render" }] },
		{ command: "x".repeat(120) + " 한글", ops: [{ op: "render" }, { op: "append", chunk: Array.from({ length: 30 }, (_, i) => `${"긴".repeat(30)}${i}`).join("\n") }, { op: "render" }] },
	];
	const beOut: unknown[] = [];
	for (const v of VARIANTS) {
		await use(v);
		for (const sc of beScen) {
			const ui = { requestRender: () => {}, terminal: { columns: 80 } };
			// 청크 문(50ms setTimeout)은 가짜 타이머로 직접 푼다: 실제 대기는 로더 프레임을 흘려 결과가 흔들린다.
			const realSetTimeout = globalThis.setTimeout;
			const pending: (() => void)[] = [];
			(globalThis as any).setTimeout = (fn: () => void) => { pending.push(fn); return 0; };
			const comp = new be.BashExecutionComponent(sc.command, ui as never, sc.exclude ?? false);
			const renders: unknown[] = [];
			for (const op of sc.ops) {
				if (op.gap) while (pending.length) pending.shift()!();
				if (op.op === "append") comp.appendOutput(op.chunk as string);
				else if (op.op === "expand") comp.setExpanded(op.v as boolean);
				else if (op.op === "complete") comp.setComplete(op.exitCode as number | undefined, (op.cancelled as boolean) ?? false, { output: op.output as string | undefined, signal: op.signal as string | undefined, truncation: op.truncation as never });
				else if (op.op === "render") renders.push(TOOL_WIDTHS.map(w => [w, comp.render(w)]));
			}
			globalThis.setTimeout = realSetTimeout;
			beOut.push({ v, ...sc, renders, output: comp.getOutput() });
			comp.dispose();
		}
	}
	out("ui_bash_exec", beOut);

	// ── ToolExecutionComponent ──
	const te = await import(`${T}/modes/components/tool-execution.ts`);
	const tui = await import(`${REF}/tui/src/terminal-capabilities.ts`);
	const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
	const teText = (t: string) => [{ type: "text", text: t }];
	type TeOp = { op: string; [k: string]: unknown };
	const teSmall = [edLn(" ", 1, "const a = 1;"), edLn("-", 2, "const b = 2;"), edLn("+", 2, "const b = 3;")].join("\n");
	const teScen: { tool: string; args: unknown; label?: string; ops: TeOp[] }[] = [
		{ tool: "bash", args: { command: "echo 한글" }, ops: [{ op: "render" }, { op: "result", result: { content: teText("hello\n한글 출력") }, partial: true }, { op: "render" }, { op: "result", result: { content: teText("hello\n한글 출력") } }, { op: "render" }, { op: "expand", v: true }, { op: "render" }] },
		{ tool: "bash", args: { command: "false", timeout: 5000 }, ops: [{ op: "result", result: { content: teText("boom"), isError: true } }, { op: "render" }, { op: "manual", v: true }, { op: "expand", v: false }, { op: "render" }] },
		{ tool: "bash", args: { command: "x", timeout: 0.2 }, ops: [{ op: "result", result: { content: teText(Array.from({ length: 30 }, (_, i) => `l${i}`).join("\n")) } }, { op: "render" }] },
		{ tool: "read", args: { path: "a.ts" }, ops: [{ op: "render" }, { op: "result", result: { content: teText("1|x\n2|y"), details: {} } }, { op: "render" }] },
		{ tool: "write", args: { path: "a.ts", content: "l1\nl2" }, ops: [{ op: "render" }, { op: "args", args: { path: "a.ts", content: "l1\nl2\nl3" } }, { op: "render" }, { op: "complete" }, { op: "result", result: { content: teText("ok"), details: {} } }, { op: "render" }] },
		{ tool: "edit", args: { path: "a.ts", edits: [{ old_text: "a", new_text: "b" }] }, ops: [{ op: "render" }, { op: "expand", v: true }, { op: "render" }, { op: "complete" }, { op: "result", result: { content: teText("ok"), details: { diff: teSmall, path: "/p/a.ts", firstChangedLine: 2 } } }, { op: "render" }] },
		{ tool: "edit", args: { edits: [{ path: "a.ts" }, { path: "b.ts" }, { path: "c.ts" }] }, ops: [{ op: "result", result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: teSmall }, { path: "b.ts", diff: "", isError: true, errorText: "b 실패" }] } }, partial: true }, { op: "render" }, { op: "result", result: { content: [], details: { diff: "", perFileResults: [{ path: "a.ts", diff: teSmall }, { path: "b.ts", diff: teSmall }, { path: "c.ts", diff: "", isError: true, errorText: "c 실패" }] } } }, { op: "render" }, { op: "expand", v: true }, { op: "render" }] },
		{ tool: "apply_patch", args: { input: "*** Begin Patch\n*** Update File: a.ts\n@@\n-x\n+y\n*** End Patch" }, ops: [{ op: "render" }, { op: "result", result: { content: teText("ok"), details: { diff: teSmall } } }, { op: "render" }] },
		{ tool: "skill", args: { name: "ralplan", args: "go" }, label: "Skill", ops: [{ op: "render" }, { op: "expand", v: true }, { op: "render" }, { op: "result", result: { content: teText("") } }, { op: "render" }, { op: "expand", v: false }, { op: "result", result: { content: teText("plain 출력\n둘\t셋\n3\n4\n5\n6") } }, { op: "render" }, { op: "expand", v: true }, { op: "render" }] },
		{ tool: "skill_discovery", args: { query: "a", limit: 3, _i: "intent" }, ops: [{ op: "result", result: { content: teText(JSON.stringify({ candidates: [{ name: "a", description: "설명", source: "bundled" }, { name: "b", description: "d".repeat(100) }], notice: "n" })) } }, { op: "render" }, { op: "expand", v: true }, { op: "render" }] },
		{ tool: "skill_discovery", args: {}, ops: [{ op: "result", result: { content: teText("[]") } }, { op: "render" }, { op: "result", result: { content: teText("{bad json") } }, { op: "render" }] },
		{ tool: "unknown_tool", args: { a: "x".repeat(100), b: [1, 2], c: { d: 1 } }, ops: [{ op: "render" }, { op: "result", result: { content: teText("긴 줄 ".repeat(40)) }, partial: true }, { op: "render" }] },
		{ tool: "goal", args: { op: "get" }, ops: [{ op: "result", result: { content: teText("x"), isError: true, details: { failureKind: "execution" } } }, { op: "render" }, { op: "result", result: { content: teText("y"), isError: true, details: { failureKind: "bogus" } } }, { op: "render" }, { op: "result", result: { content: teText("z\tt"), isError: true, details: { failureKind: "argument_validation" } } }, { op: "render" }] },
		{ tool: "bash", args: { command: "img" }, ops: [{ op: "result", result: { content: [{ type: "text", text: "pic" }, { type: "image", data: png, mimeType: "image/png" }] } }, { op: "render" }, { op: "images", v: false }, { op: "render" }] },
	];
	const teOut: unknown[] = [];
	for (const v of VARIANTS) {
		await use(v);
		for (const sc of teScen) {
			const ui = { requestRender: () => {}, terminal: { columns: 80 } };
			const kbm = await import(`${REF}/tui/src/keybindings.ts`);
			kbm.setKeybindings(new kbm.KeybindingsManager({ "app.tools.expand": { defaultKeys: "ctrl+o", description: "x" } }));
			const comp = new te.ToolExecutionComponent(sc.tool, sc.args, {}, sc.label ? { label: sc.label } : undefined, ui as never, "/tmp/tuiref");
			const renders: unknown[] = [];
			for (const op of sc.ops) {
				if (op.op === "render") renders.push(TOOL_WIDTHS.map(w => [w, comp.render(w)]));
				else if (op.op === "result") comp.updateResult(op.result as never, (op.partial as boolean) ?? false);
				else if (op.op === "args") comp.updateArgs(op.args);
				else if (op.op === "complete") comp.setArgsComplete();
				else if (op.op === "expand") comp.setExpanded(op.v as boolean);
				else if (op.op === "manual") comp.setManuallyExpanded(op.v as boolean);
				else if (op.op === "images") comp.setShowImages(op.v as boolean);
			}
			teOut.push({ v, ...sc, renders, imageProtocol: tui.TERMINAL.imageProtocol ?? null });
			comp.dispose();
		}
	}
	out("ui_tool_execution", teOut);

	// ── WelcomeComponent ──
	const wc = await import(`${T}/modes/components/welcome.ts`);
	const WELCOME_WIDTHS = [3, 4, 10, 30, 50, 60, 80, 120];
	const longLog = ["## [0.20.0] - 2026-01-01", "### Added", "- **굵게** 새 `기능` 하나", "- [링크](http://x) 둘 _밑줄_ ~취소~", "1. 번호 항목", "> 인용 줄", "---", "```", "- 코드 안은 무시", "```", ...Array.from({ length: 14 }, (_, i) => `* 항목 ${i} ${"긴".repeat(20)}`)].join("\n");
	const sess = (n: number) => Array.from({ length: n }, (_, i) => ({ name: i % 2 ? `세션 이름 ${"길".repeat(30)}` : `session ${i}\x1b[31m`, timeAgo: `${i + 1}h ago` }));
	const lsp = [{ name: "typescript", status: "ready", fileTypes: [".ts", ".tsx", ".js", ".mjs"] }, { name: "rust-analyzer\t분석", status: "error", fileTypes: [".rs"] }, { name: "pyright", status: "connecting", fileTypes: [] }, { name: "gopls", status: "idle", fileTypes: [".go"] }, { name: "extra", status: "ready", fileTypes: [".x"] }, { name: "n".repeat(300), status: "ready", fileTypes: ["x".repeat(300), ".ok"] }];
	type WcSc = { version: string; model: string; provider: string; sessions: unknown[]; lsp: unknown[]; logo: string; opts: { changelog?: string; gutter?: number; collapse?: boolean; platform?: string; viewport?: number | null; reserved?: number; reduced?: boolean }; intro?: number[] };
	const wcScen: WcSc[] = [
		{ version: "0.20.0", model: "gpt-5 한글", provider: "OpenAI", sessions: [], lsp: [], logo: "unicode", opts: {} },
		{ version: "0.20.0", model: "m", provider: "p", sessions: sess(5), lsp, logo: "unicode", opts: { changelog: longLog } },
		{ version: "1.2.3", model: "m\x1b[31m", provider: "p\tq", sessions: sess(2), lsp: lsp.slice(0, 2), logo: "square", opts: { changelog: longLog, collapse: true } },
		{ version: "1.2.3", model: "model", provider: "prov", sessions: sess(3), lsp: [], logo: "ascii", opts: { changelog: "no heading only text\n- one\n- two", platform: "darwin" } },
		{ version: "1.2.3", model: "model", provider: "prov", sessions: sess(3), lsp, logo: "unicode", opts: { changelog: "# only heading\n---", platform: "win32", gutter: 4 } },
		{ version: "0.20.0", model: "m", provider: "p", sessions: sess(4), lsp, logo: "unicode", opts: { changelog: longLog, viewport: 40, reserved: 3 } },
		{ version: "0.20.0", model: "m", provider: "p", sessions: sess(4), lsp, logo: "unicode", opts: { changelog: longLog, viewport: 16, reserved: 2 } },
		{ version: "0.20.0", model: "m", provider: "p", sessions: sess(1), lsp: lsp.slice(0, 1), logo: "unicode", opts: { viewport: 8 } },
		{ version: "0.20.0", model: "m", provider: "p", sessions: [], lsp: [], logo: "unicode", opts: { viewport: 3, gutter: 2 } },
		{ version: "0.20.0", model: "m", provider: "p", sessions: [], lsp: [], logo: "unicode", opts: { viewport: 0 } },
		{ version: "0.20.0", model: "m", provider: "p", sessions: sess(2), lsp: lsp.slice(0, 1), logo: "unicode", opts: { changelog: longLog }, intro: [0, 150, 1000, 2999, 3000, 5000] },
		{ version: "0.20.0", model: "m", provider: "p", sessions: sess(2), lsp: [], logo: "unicode", opts: { reduced: true }, intro: [0, 500] },
	];
	const wcOut: unknown[] = [];
	const realNow = performance.now.bind(performance);
	const realSetInterval = globalThis.setInterval;
	const realClearInterval = globalThis.clearInterval;
	for (const v of VARIANTS) {
		await use(v);
		for (const sc of wcScen) {
			let fakeNow = 1000;
			let intervalFn: (() => void) | undefined;
			performance.now = () => fakeNow;
			(globalThis as any).setInterval = (fn: () => void) => { intervalFn = fn; return { unref() {} } as never; };
			(globalThis as any).clearInterval = () => { intervalFn = undefined; };
			const o = sc.opts;
			const comp = new wc.WelcomeComponent(sc.version, sc.model, sc.provider, sc.sessions, sc.lsp, sc.logo, {
				changelogMarkdown: o.changelog, collapseChangelog: o.collapse, rightGutterWidth: o.gutter, buildLabel: "build-label", reducedMotion: o.reduced,
				keyDisplayContext: { platform: o.platform ?? "linux" },
				getViewportRows: o.viewport === undefined ? undefined : () => o.viewport ?? undefined,
				getReservedBottomRows: o.reserved === undefined ? undefined : () => o.reserved ?? 0,
			});
			const renders: unknown[] = [];
			const snap = () => WELCOME_WIDTHS.map(w => [w, comp.render(w)]);
			if (!sc.intro) renders.push([null, snap()]);
			else {
				comp.playIntro(() => {});
				for (const e of sc.intro) {
					fakeNow = 1000 + e;
					intervalFn?.();
					renders.push([e, snap()]);
				}
			}
			comp.dispose();
			performance.now = realNow;
			globalThis.setInterval = realSetInterval;
			globalThis.clearInterval = realClearInterval;
			wcOut.push({ v, ...sc, renders, trueColor: tui.TERMINAL.trueColor });
		}
	}
	out("ui_welcome", wcOut);
}
