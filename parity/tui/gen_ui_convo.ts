// 대화 화면 컴포넌트(요약·커스텀·훅·todo 알림 등)의 기대 출력(Rust 시험 gjc-ui/tests/convo_parity.rs).
// 실행: cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_convo
import { out, REF } from "./gen_fixtures.ts";

const C = `${REF}/ca/coding-agent/src/modes/components`;
export const VARIANTS: [string, string][] = [["red-claw", "unicode"], ["blue-crab", "ascii"], ["codex", "nerd"]];
export const WIDTHS = [1, 8, 20, 41, 80];

export interface ConvoCtx {
	out: typeof out;
	setup: typeof setup;
	VARIANTS: typeof VARIANTS;
	WIDTHS: typeof WIDTHS;
}

export async function setup() {
	const home = process.env.GJC_CODING_AGENT_DIR ?? "";
	if (!home.startsWith("/tmp/")) throw new Error("GJC_CODING_AGENT_DIR를 /tmp 아래로 지정하세요");
	const m = await import(`${REF}/ca/coding-agent/src/modes/theme/theme.ts`);
	Bun.env.COLORTERM = "truecolor";
	await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);
	const use = async ([name, preset]: [string, string]) => {
		await m.setSymbolPreset(preset);
		await m.setTheme(name);
	};
	return { m, use };
}

export async function run(): Promise<void> {
	const { use } = await setup();
	const sm = await import(`${C}/compaction-summary-message.ts`);
	const bm = await import(`${C}/branch-summary-message.ts`);
	const cm = await import(`${C}/custom-message.ts`);
	const hm = await import(`${C}/hook-message.ts`);
	const tr = await import(`${C}/todo-reminder.ts`);
	const { Text } = await import(`${REF}/tui/src/index.ts`);

	// ── 압축·분기 요약 ──
	const summaries = ["", "짧은 요약", "## 제목\n\n- 항목 **굵게**\n- 한글 😀 줄\n\n```ts\nconst a = 1;\n```\n\n긴 문장이 폭을 넘어서 줄바꿈이 일어나야 하는 경우를 시험한다 ".repeat(1) + "x".repeat(60)];
	const tokens = [0, 999, 1000, 12345, 1234567];
	const sumRows: unknown[] = [];
	for (const v of VARIANTS) {
		await use(v);
		for (const sum of summaries) for (const tok of tokens.slice(0, 5)) for (const short of [undefined, "", "단문 요약 한 줄"]) {
			const msg = { role: "compactionSummary", summary: sum, shortSummary: short, tokensBefore: tok, timestamp: 0 };
			const comp = new sm.CompactionSummaryMessageComponent(msg);
			const steps: unknown[] = [];
			for (const w of WIDTHS) steps.push([false, w, comp.render(w)]);
			comp.setExpanded(true);
			for (const w of WIDTHS) steps.push([true, w, comp.render(w)]);
			comp.setExpanded(false);
			comp.invalidate();
			steps.push([false, 20, comp.render(20)]);
			sumRows.push([v, "compaction", sum, short ?? null, tok, steps]);
		}
		for (const sum of summaries) {
			const comp = new bm.BranchSummaryMessageComponent({ role: "branchSummary", summary: sum, fromId: "x", timestamp: 0 });
			const steps: unknown[] = [];
			for (const w of WIDTHS) steps.push([false, w, comp.render(w)]);
			comp.setExpanded(true);
			for (const w of WIDTHS) steps.push([true, w, comp.render(w)]);
			sumRows.push([v, "branch", sum, null, 0, steps]);
		}
	}
	out("ui_convo_summary", sumRows);

	// ── 커스텀·훅 메시지 ──
	const bodies: unknown[] = ["body", "한글 😀 본문\n둘째 줄", "1\n2\n3\n4\n5\n6\n7\n8", [{ type: "text", text: "블록 a" }, { type: "image", data: "x", mimeType: "image/png" }, { type: "text", text: "블록 b" }], ""];
	const msgRows: unknown[] = [];
	for (const v of VARIANTS) {
		await use(v);
		for (const kind of ["custom", "hook"]) for (const body of bodies) for (const rk of ["none", "component", "null", "throw"]) {
			const message = { role: kind === "hook" ? "hookMessage" : "custom", customType: "note", content: body, display: true, timestamp: 0 };
			const renderer = rk === "none" ? undefined : (_m: unknown, o: { expanded: boolean }) => {
				if (rk === "throw") throw new Error("x");
				if (rk === "null") return undefined;
				return new Text(`custom expanded=${o.expanded}`, 0, 0);
			};
			const comp = kind === "hook" ? new hm.HookMessageComponent(message, renderer) : new cm.CustomMessageComponent(message, renderer);
			const steps: unknown[] = [];
			for (const w of WIDTHS) steps.push([false, w, comp.render(w)]);
			comp.setExpanded(true);
			for (const w of WIDTHS) steps.push([true, w, comp.render(w)]);
			comp.invalidate();
			steps.push([true, 20, comp.render(20)]);
			comp.setExpanded(false);
			steps.push([false, 20, comp.render(20)]);
			msgRows.push([v, kind, body, rk, steps]);
		}
	}
	out("ui_convo_custom", msgRows);

	// ── todo 알림 ──
	const todoRows: unknown[] = [];
	const lists = [["하나"], ["첫째 할 일", "둘째 한글 😀 할 일이 아주 길어서 줄바꿈이 필요하다 " + "y".repeat(40)], []];
	for (const v of VARIANTS) {
		await use(v);
		for (const list of lists) for (const [at, mx] of [[1, 3], [2, 2]]) {
			const comp = new tr.TodoReminderComponent(list.map(content => ({ content, status: "pending" })), at, mx);
			todoRows.push([v, list, at, mx, WIDTHS.map(w => [w, comp.render(w)])]);
		}
	}
	out("ui_convo_todo", todoRows);
	await (await import("./gen_ui_assistant.ts")).run({ out, setup, VARIANTS, WIDTHS });
}
