// 선택기 컴포넌트(hook·세션·트리·모델)의 기대 출력(Rust 시험 gjc-ui/tests/selectors_parity.rs).
// 실행: cd /tmp/tuiref && TZ=UTC FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_selectors
// 입력은 모두 이 파일에 고정한 값이다(시각은 `Date.now`를 고정, 세션·트리·모델 목록은 아래 상수). 바깥 상태에 기대지 않는다.
import { out, REF } from "./gen_fixtures.ts";

const C = `${REF}/ca/coding-agent/src/modes/components`;
const VARIANTS: [string, string][] = [["red-claw", "unicode"], ["blue-crab", "ascii"]];
const NOW = Date.UTC(2026, 10, 19, 9, 0, 0);
const K = {
	up: "\x1b[A", down: "\x1b[B", left: "\x1b[D", right: "\x1b[C", pageUp: "\x1b[5~", pageDown: "\x1b[6~", enter: "\r", esc: "\x1b", ctrlC: "\x03",
	ctrlS: "\x13", del: "\x1b[3~", tab: "\t", ctrlO: "\x0f", bs: "\x7f", home: "\x1b[H", end: "\x1b[F",
};
const tick = () => new Promise(r => setTimeout(r, 0));

async function setup() {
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

/** 키를 한 번에 하나씩 넣으며 그때마다 화면을 적는다. */
async function drive(comp: any, widths: number[], keys: string[], events: unknown[]) {
	const rows: unknown[] = [widths.map(w => comp.render(w))];
	for (const k of keys) {
		comp.handleInput(k);
		await tick();
		rows.push([k, widths.map(w => comp.render(w)), events.length]);
	}
	return rows;
}

// ── 세션 목록 입력(고정) ──
const MIN = 60_000;
function sessionRows() {
	const mk = (o: Record<string, unknown>) => ({ cwd: "/work/x", starred: false, messageCount: 3, created: new Date(NOW - 9 * 86400_000), ...o });
	return [
		mk({ path: "/s/a_alpha.jsonl", id: "alpha-0001", title: "Fix the flaky test", firstMessage: "please fix the flaky test in tests/net.rs", allMessagesText: "please fix the flaky test in tests/net.rs sure looking", modified: new Date(NOW - 20_000), size: 812 }),
		mk({ path: "/s/b_beta.jsonl", id: "beta-0002", firstMessage: "한글로 된 첫 메시지입니다 길게 길게 길게 길게 길게 길게 길게 길게 길게 길게 길게 길게", allMessagesText: "한글로 된 첫 메시지입니다 답변", modified: new Date(NOW - 5 * MIN), size: 5120 }),
		mk({ path: "/s/c_gamma.jsonl", id: "gamma-0003", title: "Recap session", firstMessage: "refactor\nthe parser\twith tabs", allMessagesText: "refactor the parser", modified: new Date(NOW - 61 * MIN), size: 1_536_000, recap: { text: "Refactored the\nparser; tests green" } }),
		mk({ path: "/s/d_delta.jsonl", id: "delta-0004", title: "Starred one", firstMessage: "starred first", allMessagesText: "starred first", modified: new Date(NOW - 26 * 60 * MIN), size: 3_000_000_000, starred: true }),
		mk({ path: "/s/e_eps.jsonl", id: "eps-0005", firstMessage: "(no messages)", allMessagesText: "(no messages)", modified: new Date(NOW - 3 * 86400_000), size: 100 }),
		mk({ path: "/s/f_zeta.jsonl", id: "zeta-0006", title: "Old one", firstMessage: "old first message", allMessagesText: "old first message needle", modified: new Date(NOW - 8 * 86400_000), size: 2048 }),
		mk({ path: "/s/g_eta.jsonl", id: "eta-0007", firstMessage: "x".repeat(300), allMessagesText: "x", modified: new Date(NOW - 2 * 3600_000), size: 1023 * 1024 }),
		mk({ path: "/s/h_theta.jsonl", id: "theta-0008", title: "Second star", firstMessage: "second starred", allMessagesText: "second", modified: new Date(NOW - 59 * MIN), size: 4 * 1024 * 1024, starred: true }),
	];
}

export async function run(): Promise<void> {
	const { m, use } = await setup();
	const realNow = Date.now;
	Date.now = () => NOW;
	const ss = await import(`${C}/session-selector.ts`);
	const hs = await import(`${C}/hook-selector.ts`);
	const widths = [20, 41, 80];

	// ── hook-selector ──
	{
		const cases: unknown[] = [];
		const opts: [string, string[], Record<string, unknown>, string[][]][] = [
			["Pick one", ["Yes", "No"], {}, [[], [K.down], [K.down, K.enter], [K.enter], ["j", "k", K.enter], [K.esc], [K.ctrlC]]],
			["Resume this session?", ["Yes", "No"], { acceleratorMap: { y: "Yes", n: "No" } }, [["y"], ["N"], ["x"], [K.down, "y"]]],
			["**Bold** title with `code` and 한글", Array.from({ length: 9 }, (_, i) => `option ${i + 1} *em*`), { maxVisible: 4, helpText: "custom help" }, [[], [K.down, K.down, K.down, K.down, K.down], [K.up], [K.down, K.down, K.down, K.down, K.down, K.down, K.down, K.down, K.down, K.down]]],
			["Index", ["a", "b", "c"], { initialIndex: 2 }, [[], [K.enter], [K.left, K.right]]],
			["Delete selected session transcript and artifacts?\nmy title\nThis cannot be undone. Other sessions and topic/history metadata are not deleted.", ["Yes", "No"], {}, [[], [K.down, K.enter]]],
		];
		for (const v of VARIANTS) {
			await use(v);
			for (const [title, options, o, seqs] of opts) {
				for (const keys of seqs) {
					const events: unknown[] = [];
					const sel = new hs.HookSelectorComponent(title, options, (x: string) => events.push(["select", x]), () => events.push(["cancel"]), { ...o, onLeft: () => events.push(["left"]), onRight: () => events.push(["right"]) });
					const rows = await drive(sel, widths, keys, events);
					cases.push([v, title, options, o, keys, rows, events]);
				}
			}
		}
		out("ui_sel_hook", cases);
	}

	// ── session-selector ──
	{
		type Cfg = { name: string; picker: boolean };
		const cfgs: Cfg[] = [{ name: "resume", picker: false }, { name: "picker", picker: true }];
		const seqs: string[][] = [
			[],
			[K.down, K.down, K.down, K.down, K.down, K.down, K.down, K.down],
			[K.pageDown, K.pageDown, K.pageUp, K.up, K.up],
			["n", "e", "e", "d"],
			["n", "e", "e", "d", K.enter],
			["z", "z", "q", "q", K.enter, K.bs, K.bs, K.bs, K.bs],
			[K.ctrlS, K.ctrlS, K.down, K.ctrlS, K.down, K.ctrlS],
			[K.del, K.enter],
			[K.down, K.del, K.down, K.enter],
			[K.down, K.del, K.esc, K.enter],
			[K.enter],
			[K.down, K.enter, "y"],
			[K.down, K.enter, "n"],
			[K.down, K.enter, K.esc],
			[K.down, K.down, K.enter],
			[K.down, K.down, K.down, K.down, K.down, K.down, K.enter],
			[K.esc],
			[K.ctrlC],
			[K.esc, K.down, K.enter],
		];
		const cases: unknown[] = [];
		for (const v of VARIANTS) {
			await use(v);
			for (const cfg of cfgs) {
				for (const keys of seqs) {
					const events: unknown[] = [];
					const sessions = sessionRows();
					const inspector = async (p: string) => {
						events.push(["inspect", p]);
						if (p.includes("b_beta")) return { kind: "resumable", identity: { id: p } };
						if (p.includes("c_gamma")) return { kind: "error", reason: "too-large" };
						return { kind: "terminal", identity: { id: p } };
					};
					const sel = new ss.SessionSelectorComponent(
						sessions,
						(p: string) => { events.push(["select", p]); if (p.includes("e_eps")) throw new Error("open failed\twith tab"); },
						() => events.push(["cancel"]),
						() => events.push(["exit"]),
						async (s: { path: string }) => { events.push(["delete", s.path]); if (s.path.includes("g_eta")) throw new Error(`Failed to delete session: ${"boom".repeat(70)}`); return !s.path.includes("e_eps"); },
						cfg.picker ? inspector : undefined,
						cfg.picker ? (s: unknown) => events.push(["selection", s && (s as any).kind === "selected" ? { kind: "selected", path: (s as any).path, action: (s as any).action } : s]) : undefined,
						async (s: { path: string }, starred: boolean) => { events.push(["star", s.path, starred]); if (s.path.includes("h_theta") && starred === false) throw new Error("star failed"); },
					);
					const rows = await drive(sel, widths, keys, events);
					cases.push([v, cfg.name, keys, rows, events]);
				}
			}
		}
		out("ui_sel_session", { now: NOW, sessions: sessionRows().map(s => ({ ...s, modified: (s.modified as Date).getTime(), created: undefined })), cases });
	}

	// ── tree-selector ──
	{
		const ts = await import(`${C}/tree-selector.ts`);
		let n = 0;
		const ent = (parentId: string | null, type: string, extra: Record<string, unknown>) => ({ type, id: `e${++n}`, parentId, timestamp: "2026-01-01T00:00:00Z", ...extra });
		const msg = (parentId: string | null, message: Record<string, unknown>) => ent(parentId, "message", { message });
		const node = (entry: any, children: any[] = [], label?: string) => (label === undefined ? { entry, children } : { entry, children, label });
		const build = () => {
			n = 0;
			const u1 = msg(null, { role: "user", content: "first question\twith tab\nand newline" });
			const mc = ent(u1.id, "model_change", { model: "mock/m", role: "default" });
			const a1 = msg(mc.id, { role: "assistant", content: [{ type: "text", text: "Sure, looking." }], stopReason: "stop" });
			const u2 = msg(a1.id, { role: "user", content: [{ type: "text", text: "read the file please " }, { type: "image" }, { type: "text", text: "한글 질문" }] });
			const a2 = msg(u2.id, { role: "assistant", content: [{ type: "toolCall", id: "t1", name: "read", arguments: { path: "/work/src/main.rs", offset: 10, limit: 20 } }], stopReason: "toolUse" });
			const tr1 = msg(a2.id, { role: "toolResult", toolCallId: "t1", toolName: "read", content: [{ type: "text", text: "ok" }] });
			const a3 = msg(tr1.id, { role: "assistant", content: [{ type: "text", text: "Done reading. " + "long ".repeat(60) }], stopReason: "stop" });
			const u3 = msg(a3.id, { role: "user", content: "run it" });
			const a4 = msg(u3.id, { role: "assistant", content: [{ type: "toolCall", id: "t2", name: "bash", arguments: { command: "cargo test --workspace -- --nocapture 2>&1 | tail -n 100 && echo done" } }, { type: "toolCall", id: "t3", name: "search", arguments: { pattern: "foo", paths: ["a", "b"] } }, { type: "toolCall", id: "t4", name: "custom_tool", arguments: { x: 1, y: "abcdefghijklmnopqrstuvwxyz0123456789" } }, { type: "toolCall", id: "t5", name: "find", arguments: { pattern: "*.rs" } }, { type: "toolCall", id: "t6", name: "ls", arguments: {} }], stopReason: "toolUse" });
			const tr2 = msg(a4.id, { role: "toolResult", toolCallId: "t2", toolName: "bash", content: [] });
			const tr3 = msg(tr2.id, { role: "toolResult", toolCallId: "t3", toolName: "search", content: [] });
			const tr4 = msg(tr3.id, { role: "toolResult", toolCallId: "t4", toolName: "custom_tool", content: [] });
			const tr5 = msg(tr4.id, { role: "toolResult", toolCallId: "t5", toolName: "find", content: [] });
			const tr6 = msg(tr5.id, { role: "toolResult", toolCallId: "t6", toolName: "ls", content: [] });
			const trx = msg(tr6.id, { role: "toolResult", toolCallId: "nope", toolName: "zzz", content: [] });
			const a5 = msg(trx.id, { role: "assistant", content: [], stopReason: "aborted" });
			const a5e = msg(a5.id, { role: "assistant", content: [], stopReason: "error", errorMessage: "Rate limit\nexceeded " + "e".repeat(100) });
			const a5n = msg(a5e.id, { role: "assistant", content: [], stopReason: "length" });
			// 두 번째 가지(a1의 또 다른 자식)와 깊은 가지
			const ub = msg(a1.id, { role: "user", content: "alternative branch" });
			const ab = msg(ub.id, { role: "assistant", content: "branch answer", stopReason: "stop" });
			const th = ent(ab.id, "thinking_level_change", { thinkingLevel: "high" });
			const dev = msg(th.id, { role: "developer", content: "dev note" });
			const bash = msg(dev.id, { role: "bashExecution", command: "ls -la\n/tmp" });
			const cm = ent(bash.id, "custom_message", { customType: "note", content: "custom msg body", display: true });
			const cm2 = ent(cm.id, "custom_message", { customType: "note2", content: [{ type: "text", text: "blocks " }, { type: "text", text: "joined" }], display: true });
			const comp = ent(cm2.id, "compaction", { summary: "s", firstKeptEntryId: u1.id, tokensBefore: 123456 });
			const bs = ent(comp.id, "branch_summary", { fromId: u1.id, summary: "summary\nof branch" });
			const cu = ent(bs.id, "custom", { customType: "state", data: {} });
			const lab = ent(cu.id, "label", { targetId: u1.id, label: "mylabel" });
			const unk = msg(lab.id, { role: "mystery", content: "?" });
			const uc = msg(a1.id, { role: "user", content: "third branch" });
			const ac = msg(uc.id, { role: "assistant", content: "c1", stopReason: "stop" });
			const ud = msg(ac.id, { role: "user", content: "c2a" });
			const ue = msg(ac.id, { role: "user", content: "c2b" });
			const uf = msg(ue.id, { role: "user", content: "c3a" });
			const ug = msg(ue.id, { role: "user", content: "c3b" });
			const uh = msg(ug.id, { role: "user", content: "deep1" });
			const ui = msg(uh.id, { role: "user", content: "deep2" });
			const uj = msg(uh.id, { role: "user", content: "deep2b" });
			const uk = msg(uj.id, { role: "user", content: "deep3" });
			const ul = msg(uj.id, { role: "user", content: "deep3b" });
			const um = msg(ul.id, { role: "user", content: "deep4" });
			const un = msg(ul.id, { role: "user", content: "deep4b" });
			const leafHint = { u1, a1, a5n, unk, um, ac, tr2 };
			const chain = (entries: any[], tail: any[] = []) => entries.reduceRight((acc: any[], e: any) => [node(e, acc)], tail)[0];
			const b1 = chain([u2, a2, tr1, a3, u3, a4, tr2, tr3, tr4, tr5, tr6, trx, a5, a5e, a5n]);
			const b2 = chain([ub, ab, th, dev, bash, cm, cm2, comp, bs, cu, lab, unk]);
			const b3 = chain([uc, ac], [node(ud), chain([ue], [node(uf), chain([ug, uh], [node(ui), chain([uj], [node(uk), chain([ul], [node(um), node(un)])])])])]);
			const T = node(u1, [node(mc, [node(a1, [b1, b2, b3])])], "root label");
			return { roots: [T], leafHint: Object.fromEntries(Object.entries(leafHint).map(([k, v]) => [k, v.id])) };
		};
		const multi = () => {
			const t = build();
			n = 100;
			const r2 = msg(null, { role: "user", content: "second root" });
			const r2a = msg(r2.id, { role: "assistant", content: "ra", stopReason: "stop" });
			const r3 = msg(null, { role: "user", content: "third root" });
			return { roots: [...t.roots, node(r2, [node(r2a)]), node(r3)], leafHint: { ...t.leafHint, r2a: r2a.id, r3: r3.id } };
		};
		const seqs: string[][] = [
			[],
			[K.down, K.down, K.down, K.up, K.up, K.up, K.up],
			[K.right, K.right, K.left, K.left, K.left],
			["\x0f", "\x0f", "\x0f", "\x0f", "\x0f"],
			["\x1ba", "\x1bt", "\x1bu", "\x1bl", "\x1bd"],
			["\x1bu", K.down, K.down],
			["a", "l", "t", K.bs, K.bs, K.esc],
			["c", "2", "b", K.enter],
			["z", "z", "z", "q"],
			["L", "m", "y", K.enter, "\x1bl"],
			["L", "x", K.esc, "\x1bl"],
			["L", K.bs, K.bs, K.enter, "\x1bl"],
			[K.esc],
			[K.ctrlC],
			[K.enter],
			["r", "e", "a", "d", K.enter, "\x1ba", K.end],
		];
		const cases: unknown[] = [];
		for (const v of VARIANTS) {
			await use(v);
			for (const [name, make] of [["single", build], ["multi", multi]] as const) {
				const probe = make();
				for (const leafKey of Object.keys(probe.leafHint)) {
					if (!["u1", "a5n", "um", "r2a", "tr2"].includes(leafKey)) continue;
					const picks = leafKey === "a5n" || leafKey === "r2a" ? seqs : [seqs[0]!, seqs[3]!, seqs[7]!];
					for (const keys of picks) {
						for (const [h, mode] of [[20, "default"], [60, "no-tools"]] as const) {
							const tree = make();
							const events: unknown[] = [];
							const leaf = tree.leafHint[leafKey];
							const sel = new ts.TreeSelectorComponent(tree.roots, leaf, h, (id: string) => events.push(["select", id]), () => events.push(["cancel"]), (id: string, label: string | undefined) => events.push(["label", id, label ?? null]), mode);
							const rows = await drive(sel, [41, 80], keys, events);
							cases.push([v, name, leaf, h, mode, keys, rows, events]);
						}
					}
				}
			}
		}
		out("ui_sel_tree", { trees: { single: build().roots, multi: multi().roots }, cases });
	}

	Date.now = realNow;
	await use(VARIANTS[0]!);
	void m;
}
