// 원본 coding-agent 화면 구성 요소의 기대 출력(Rust 시험 gjc-ui/tests/components_parity.rs).
// 실행: cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_components
import { makeRng, out, REF } from "./gen_fixtures.ts";

const C = `${REF}/ca/coding-agent/src/modes/components`;

export async function run(): Promise<void> {
	const home = process.env.GJC_CODING_AGENT_DIR ?? "";
	if (!home.startsWith("/tmp/")) throw new Error("GJC_CODING_AGENT_DIR를 /tmp 아래로 지정하세요");
	const m = await import(`${REF}/ca/coding-agent/src/modes/theme/theme.ts`);
	const tui = await import(`${REF}/tui/src/index.ts`);
	const { Text, Box } = tui;
	const db = await import(`${C}/dynamic-border.ts`);
	const dtt = await import(`${C}/dynamic-theme-text.ts`);
	const chrome = await import(`${C}/chrome.ts`);
	const hints = await import(`${C}/keybinding-hints.ts`);
	const mf = await import(`${C}/message-frame.ts`);
	const um = await import(`${C}/user-message.ts`);
	const tc = await import(`${C}/two-column-body.ts`);
	const vt = await import(`${C}/visual-truncate.ts`);
	const bl = await import(`${C}/bordered-loader.ts`);
	const ct = await import(`${C}/countdown-timer.ts`);
	makeRng(0xc0a7);

	Bun.env.COLORTERM = "truecolor";
	const variants: [string, string][] = [["red-claw", "unicode"], ["blue-crab", "ascii"], ["codex", "nerd"]];
	const use = async ([name, preset]: [string, string]) => {
		await m.setSymbolPreset(preset);
		await m.setTheme(name);
	};
	await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);
	const widths = [0, 1, 2, 3, 5, 8, 12, 20, 33, 41, 60, 80];

	// ── 1. DynamicBorder · DynamicThemeText ──
	const borders: unknown[] = [];
	const dyn: unknown[] = [];
	const samples = ["", "plain", "한글 😀 text", "a\x1b[31mred\x1b[39m b", "line1\nline2", "x".repeat(50), " lead", "tab\tx"];
	for (const v of variants) {
		await use(v);
		for (const w of widths) {
			borders.push([v, w, new db.DynamicBorder().render(w), new db.DynamicBorder((s: string) => `<${s}>`).render(w)]);
			for (const s of samples) dyn.push([v, w, s, new dtt.DynamicThemeText(() => m.theme.fg("accent", s)).render(w)]);
		}
	}
	const dtSeq: unknown[] = [];
	{
		await use(variants[0]!);
		let n = 0;
		const comp = new dtt.DynamicThemeText(() => m.theme.fg("accent", `v${n}`));
		for (let i = 0; i < 4; i++) { n = i; dtSeq.push([i, comp.render(20)]); }
		await use(variants[1]!);
		dtSeq.push(["theme-switch", comp.render(20)]);
	}
	out("ui_comp_border", { borders, dyn, dtSeq });

	// ── 2. FramedSelect ──
	const items = [
		{ value: "a", label: "Alpha", description: "first item" },
		{ value: "b", label: "Beta" },
		{ value: "c", label: "Gamma 한글", description: "설명 텍스트 description that is rather long and gets truncated at narrow widths" },
		{ value: "d", label: "Delta", hint: "hint" },
		{ value: "e", label: "Epsilon" },
		{ value: "f", label: "Zeta", description: "z" },
		{ value: "g", label: "Eta" },
	];
	const framed: unknown[] = [];
	const keysSeq = ["\x1b[B", "\x1b[B", "\x1b[A", "\r", "\x1b", "\x1b[B", "\x1b[B", "\x1b[B", "\x1b[B", "\x1b[B", "\x1b[B", "\x1b[B", "\r"];
	for (const v of variants) {
		await use(v);
		for (const cfg of [
			{ title: "Pick one", items, opts: {} },
			{ title: undefined, items, opts: { maxVisible: 3 } },
			{ title: "한글 제목", items: items.slice(0, 3), opts: { selectedValue: "b" } },
			{ title: "Sel", items, opts: { selectedValue: "f", maxVisible: 4 } },
			{ title: "Missing sel", items, opts: { selectedValue: "nope" } },
			{ title: "", items: [], opts: {} },
			{ title: "One", items: items.slice(0, 1), opts: {} },
		]) {
			for (const w of [1, 10, 24, 40, 80]) {
				const events: unknown[] = [];
				const fs = chrome.FramedSelect(cfg.title, cfg.items, { ...cfg.opts, onSelect: (i: { value: string }) => events.push(["select", i.value]), onCancel: () => events.push(["cancel"]), onSelectionChange: (i: { value: string }) => events.push(["change", i.value]) });
				const steps: unknown[] = [fs.container.render(w)];
				for (const k of keysSeq) {
					fs.selectList.handleInput(k);
					steps.push([k, fs.container.render(w)]);
				}
				framed.push([v, cfg, w, steps, events]);
			}
		}
	}
	out("ui_comp_framed", framed);

	// ── 3. keybinding hints ──
	await use(variants[0]!);
	const actions = ["tui.select.confirm", "tui.select.cancel", "tui.select.up", "tui.select.down", "tui.editor.cursorLeft", "tui.input.submit", "tui.nope.unknown"];
	const fakeKb = (map: Record<string, string[]>) => ({ getKeys: (a: string) => map[a] ?? [] });
	const appMaps: Record<string, string[]>[] = [{ x: [] }, { x: ["ctrl+c"] }, { x: ["ctrl+c", "escape"] }, { x: ["a", "b", "c"] }];
	out("ui_comp_hints", {
		editor: actions.map(a => [a, hints.editorKey(a), hints.keyHint(a, "to do")]),
		app: appMaps.map(mp => [mp.x, hints.appKey(fakeKb(mp), "x"), hints.appKeyHint(fakeKb(mp), "x", "cancel")]),
		raw: [["↑↓", "navigate"], ["", ""], ["esc", "한글 설명"]].map(([k, d]) => [k, d, hints.rawKeyHint(k!, d!)]),
	});

	// ── 4. renderFramedMessage ──
	const frames: unknown[] = [];
	const contents: unknown[] = [
		"plain **bold** text",
		"line1\nline2\nline3\nline4\nline5",
		"# heading\n\n- a\n- b\n\n```ts\nlet x = 1;\n```",
		[{ type: "text", text: "block one" }, { type: "image" }, { type: "text", text: "block two\nsecond line" }],
		[{ type: "image" }],
		[],
		[{ type: "text" }, { type: "text", text: "after undefined" }],
		"",
		"한글 *기울임* `code`",
	];
	for (const v of variants) {
		await use(v);
		for (const content of contents) for (const expanded of [true, false]) for (const collapse of [undefined, 0, 2, 3]) for (const w of [10, 40, 80]) {
			const box = new Box(1, 1, (s: string) => m.theme.bg("customMessageBg", s));
			const r = mf.renderFramedMessage({ message: { customType: "note", content }, box, expanded, collapseAfterLines: collapse });
			frames.push([v, content, expanded, collapse ?? null, w, r === undefined, box.render(w)]);
		}
		for (const kind of ["component", "undefined", "throw"]) {
			const box = new Box(1, 1);
			const renderer = (_m: unknown, o: { expanded: boolean }) => { if (kind === "throw") throw new Error("x"); return kind === "component" ? new Text(`custom expanded=${o.expanded}`, 0, 0) : undefined; };
			const r = mf.renderFramedMessage({ message: { customType: "k", content: "body" }, box, expanded: true, customRenderer: renderer });
			frames.push([v, "custom-" + kind, true, null, 40, r === undefined, r ? r.render(40) : box.render(40)]);
		}
	}
	out("ui_comp_frame", frames);

	// ── 5. UserMessageComponent ──
	const msgs = ["hello", "", "첫 줄\n둘째 줄", "**bold** and *italic* and `code`", "- a\n- b\n  - c\n\n1. one\n2. two", "```ts\nlet x = 1;\nlet y = 2;\n```", "> quote\n\ntext after", "| a | b |\n|---|---|\n| 1 | 2 |", "# H1\n\n## H2\n\npara with ~~strike~~ text", "very long line ".repeat(12), "ends with newline\n", "\ttabbed\ttext", "---", "한글과 😀 이모지가 섞인 아주 긴 문장입니다. ".repeat(4)];
	const umRows: unknown[] = [];
	for (const v of variants) {
		await use(v);
		for (const t of msgs) for (const syn of [false, true]) for (const w of [1, 8, 20, 40, 80]) umRows.push([v, t, syn, w, new um.UserMessageComponent(t, syn).render(w)]);
	}
	out("ui_comp_user", umRows);

	// ── 6. TwoColumnBody ──
	const tcRows: unknown[] = [];
	const paneTexts = ["", "a", "left pane text that wraps around because it is long", "한글 왼쪽 패널\n두번째 줄\n세번째 줄", "x\ny\nz\nw\nv\nu\nt\ns", "\x1b[31mred\x1b[39m colored text here"];
	for (const v of variants) {
		await use(v);
		for (const l of paneTexts) for (const r of paneTexts) for (const w of [0, 1, 3, 5, 7, 10, 25, 41, 80]) for (const h of [0, 1, 3, 100]) {
			tcRows.push([v, l, r, w, h, new tc.TwoColumnBody(new Text(l, 0, 0), new Text(r, 1, 0), h).render(w)]);
		}
	}
	out("ui_comp_two_column", tcRows);

	// ── 7. truncateToVisualLines ──
	const vtRows: unknown[] = [];
	const vtTexts = ["", "a", "one\ntwo\nthree\nfour\nfive", "wrap ".repeat(30), "한글 줄바꿈 테스트 ".repeat(8), "a\n\nb\n\n\nc", "tab\tsep\nline", "\x1b[31mred\x1b[0m ".repeat(10), "😀".repeat(40)];
	for (const t of vtTexts) for (const maxL of [0, 1, 2, 3, 10]) for (const w of [1, 5, 10, 20, 80]) for (const px of [0, 1, 2]) vtRows.push([t, maxL, w, px, vt.truncateToVisualLines(t, maxL, w, px)]);
	for (const px of [0, 1]) for (const t of ["x\ny", "z", "x\ny"]) vtRows.push([t, 5, 20, px, vt.truncateToVisualLines(t, 5, 20, px)]);
	out("ui_comp_visual", vtRows);

	// ── 8. BorderedLoader ──
	const blRows: unknown[] = [];
	for (const v of variants) {
		await use(v);
		for (const msg of ["Loading...", "", "한글 메시지 😀", "long message ".repeat(8)]) for (const w of [1, 10, 30, 80]) {
			let renders = 0;
			const ui = { requestRender: () => { renders++; }, terminal: { columns: 80 } };
			const loader = new bl.BorderedLoader(ui as never, m.theme, msg);
			let aborts = 0;
			loader.onAbort = () => { aborts++; };
			const before = loader.render(w);
			loader.handleInput("a");
			const afterOther = [loader.signal.aborted, aborts];
			loader.handleInput("\x1b");
			const afterEsc = [loader.signal.aborted, aborts];
			loader.dispose();
			blRows.push([v, msg, w, before, afterOther, afterEsc]);
		}
	}
	out("ui_comp_bordered_loader", blRows);

	// ── 9. CountdownTimer(가짜 타이머로 시각 진행; 같은 시각이면 먼저 만든 타이머가 먼저 돈다) ──
	const timerRows: unknown[] = [];
	const scenarios: { timeout: number; steps: [string, number][] }[] = [
		{ timeout: 3000, steps: [["adv", 500], ["adv", 1000], ["adv", 1500], ["adv", 2999], ["adv", 3000], ["adv", 9000]] },
		{ timeout: 2500, steps: [["adv", 1000], ["adv", 2000], ["adv", 2500], ["adv", 5000]] },
		{ timeout: 1000, steps: [["adv", 999], ["adv", 1000], ["adv", 2000]] },
		{ timeout: 0, steps: [["adv", 0], ["adv", 1000]] },
		{ timeout: 1, steps: [["adv", 1], ["adv", 5000]] },
		{ timeout: 5000, steps: [["adv", 1200], ["reset", 1200], ["adv", 3000], ["adv", 6199], ["adv", 6200], ["adv", 7000]] },
		{ timeout: 5000, steps: [["adv", 2000], ["dispose", 2000], ["adv", 9000]] },
		{ timeout: 4200, steps: [["adv", 1], ["adv", 1000], ["adv", 1001], ["adv", 4199], ["adv", 4200], ["reset", 4300], ["adv", 8500], ["adv", 8501]] },
	];
	const RealDate = Date, rsT = globalThis.setTimeout, rsI = globalThis.setInterval, rcT = globalThis.clearTimeout, rcI = globalThis.clearInterval;
	const g = globalThis as unknown as Record<string, unknown>;
	for (const sc of scenarios) {
		let now = 1_000_000;
		type Timer = { id: number; at: number; every?: number; fn: () => void; seq: number };
		const timers = new Map<number, Timer>();
		let nextId = 1, seq = 0;
		class FakeDate extends RealDate { constructor(...a: unknown[]) { if (a.length === 0) super(now); else super(...(a as [number])); } static now() { return now; } }
		g.Date = FakeDate;
		g.setTimeout = (fn: () => void, ms: number) => { const id = nextId++; timers.set(id, { id, at: now + ms, fn, seq: seq++ }); return id; };
		g.setInterval = (fn: () => void, ms: number) => { const id = nextId++; timers.set(id, { id, at: now + ms, every: ms, fn, seq: seq++ }); return id; };
		g.clearTimeout = (id: number) => { timers.delete(id); };
		g.clearInterval = (id: number) => { timers.delete(id); };
		const log: unknown[] = [];
		let renderReqs = 0;
		const t0 = now;
		const timer = new ct.CountdownTimer(sc.timeout, { requestRender: () => { renderReqs++; } } as never, (s: number) => log.push(["tick", now - t0, s]), () => log.push(["expire", now - t0]));
		const stepLogs: unknown[] = [];
		const advance = (to: number) => {
			for (;;) {
				const due = [...timers.values()].filter(t => t.at <= t0 + to).sort((a, b) => a.at - b.at || a.seq - b.seq)[0];
				if (!due) break;
				now = due.at;
				if (due.every) { due.at += due.every; due.seq = seq++; } else timers.delete(due.id);
				due.fn();
			}
			now = t0 + to;
		};
		for (const [kind, t] of sc.steps) {
			if (kind === "adv") advance(t);
			else if (kind === "reset") { advance(t); timer.reset(); }
			else if (kind === "dispose") { advance(t); timer.dispose(); }
			stepLogs.push([kind, t, log.length, renderReqs]);
		}
		timer.dispose();
		timerRows.push([sc, log, stepLogs]);
		g.Date = RealDate;
		g.setTimeout = rsT;
		g.setInterval = rsI;
		g.clearTimeout = rcT;
		g.clearInterval = rcI;
	}
	out("ui_comp_countdown", timerRows);
}
