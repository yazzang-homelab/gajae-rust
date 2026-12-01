import { REF, makeRng, out, PIECES, randomText } from "./gen_fixtures.ts";

const E = "\x1b";
const bg = (s: string) => `${E}[44m${s}${E}[49m`;

export async function run(): Promise<void> {
	const { Text } = await import(`${REF}/tui/src/components/text.ts`);
	const { TruncatedText } = await import(`${REF}/tui/src/components/truncated-text.ts`);
	const { Box } = await import(`${REF}/tui/src/components/box.ts`);
	const { Spacer } = await import(`${REF}/tui/src/components/spacer.ts`);
	const { Input } = await import(`${REF}/tui/src/components/input.ts`);
	const { SelectList } = await import(`${REF}/tui/src/components/select-list.ts`);
	const k = await import(`${REF}/tui/src/keys.ts`);
	const rng = makeRng(0xc0de);
	const widths = [1, 2, 3, 5, 8, 12, 20, 33, 41, 60, 80];

	// ── Text ── [text, px, py, bg, width, lines]
	const text: unknown[] = [];
	for (let i = 0; i < 400; i++) {
		const t = i < 6 ? ["", " ", "\n", "a", "한글", "a\tb"][i]! : randomText(rng, 12);
		const px = rng.int(4), py = rng.int(3), useBg = rng.int(2) === 1, w = rng.pick(widths);
		text.push([t, px, py, useBg, w, new Text(t, px, py, useBg ? bg : undefined).render(w)]);
	}
	out("comp_text", text);

	// ── TruncatedText ──
	const trunc: unknown[] = [];
	for (let i = 0; i < 400; i++) {
		const t = randomText(rng, 8), px = rng.int(5), py = rng.int(3), w = rng.pick(widths);
		trunc.push([t, px, py, w, new TruncatedText(t, px, py).render(w)]);
	}
	out("comp_truncated", trunc);

	// ── Box (자식: Text/Spacer 섞음) ── [spec, px, py, bg, width, lines]
	const boxes: unknown[] = [];
	for (let i = 0; i < 300; i++) {
		const n = rng.int(4);
		const spec: unknown[] = [];
		for (let j = 0; j < n; j++) spec.push(rng.int(3) === 0 ? ["spacer", 1 + rng.int(2)] : ["text", randomText(rng, 6), rng.int(3), rng.int(2)]);
		const px = rng.int(4), py = rng.int(3), useBg = rng.int(2) === 1, w = rng.pick(widths);
		const b = new Box(px, py, useBg ? bg : undefined);
		for (const c of spec as any[]) b.addChild(c[0] === "spacer" ? new Spacer(c[1]) : new Text(c[1], c[2], c[3]));
		boxes.push([spec, px, py, useBg, w, b.render(w)]);
	}
	out("comp_box", boxes);

	// ── Input ── 시나리오: 입력열 → 단계마다 [value, 포커스 렌더(w), 비포커스 렌더(w), 이벤트]
	const keyPool = ["a", "b", " ", "한", "글", "😀", "e\u0301", "\u1112\u1161\u11ab", "foo", "bar baz", "ㅎ", "x_y", "-", "'",
		"\x7f", "\x08", `${E}[3~`, `${E}[D`, `${E}[C`, `${E}[H`, `${E}[F`, "\x01", "\x05", "\x02", "\x06", "\x0b", "\x15", "\x17", "\x19", `${E}y`, `${E}b`, `${E}f`, `${E}d`, `${E}\x7f`, `${E}[1;5D`, `${E}[1;5C`, "\x1f", "\x1a",
		"\r", "\n", E, "\x03", `${E}[200~붙여넣\n기 😀\r\n\t끝${E}[201~`, `${E}[200~abc${E}[201~def`, `x${E}[200~한${E}[201~`, `${E}[97u`, `${E}[12593u`, `${E}[97;2u`, `${E}[A`, "\t"];
	const inputs: unknown[] = [];
	for (let i = 0; i < 120; i++) {
		const kitty = rng.int(2) === 1;
		k.setKittyProtocolActive(kitty);
		const inp = new Input();
		const events: string[] = [];
		inp.onSubmit = (v: string) => events.push(`submit:${v}`);
		inp.onEscape = () => events.push("escape");
		inp.onEdit = () => events.push("edit");
		const steps: unknown[] = [];
		const w = rng.pick([2, 3, 4, 6, 10, 20, 40]);
		const n = 1 + rng.int(25);
		for (let j = 0; j < n; j++) {
			const data = rng.pick(keyPool);
			events.length = 0;
			inp.handleInput(data);
			inp.focused = true;
			const f = inp.render(w);
			inp.focused = false;
			steps.push([data, inp.getValue(), f, inp.render(w), [...events]]);
		}
		inputs.push([kitty, w, steps]);
	}
	k.setKittyProtocolActive(false);
	out("comp_input", inputs);

	// ── SelectList ──
	const theme = {
		selectedPrefix: (s: string) => `${E}[36m${s}${E}[39m`,
		selectedText: (s: string) => `${E}[1m${s}${E}[22m`,
		description: (s: string) => `${E}[2m${s}${E}[22m`,
		scrollInfo: (s: string) => `${E}[3m${s}${E}[23m`,
		noMatch: (s: string) => `${E}[33m${s}${E}[39m`,
		symbols: { cursor: "❯" } as any,
	};
	const labels = ["alpha", "beta", "gamma", "델타", "엡실론 설정", "😀 smile", "a\tb", "line\none", "", "x".repeat(50), "한글".repeat(15)];
	const descs = [undefined, undefined, "short desc", "긴 설명입니다 ".repeat(6), "multi\nline\tdesc  here", "", "d".repeat(80)];
	const navKeys = [`${E}[A`, `${E}[B`, `${E}[5~`, `${E}[6~`, "\r", "\n", E, "\x03", "\x10", "\x0e", "x"];
	const lists: unknown[] = [];
	for (let i = 0; i < 150; i++) {
		const count = rng.int(14);
		const items: any[] = [];
		for (let j = 0; j < count; j++) {
			const label = rng.pick(labels);
			items.push({ value: `${rng.pick(["Foo", "bar", "Baz", "한", "qux"])}${j}`, label, description: rng.pick(descs), disabled: rng.int(4) === 0 });
		}
		const maxVisible = 1 + rng.int(6);
		const layout: any = {};
		const lv = rng.int(4);
		if (lv === 1) layout.minPrimaryColumnWidth = 5 + rng.int(20);
		if (lv === 2) { layout.minPrimaryColumnWidth = 8; layout.maxPrimaryColumnWidth = 20 + rng.int(20); }
		if (lv === 3) layout.maxPrimaryColumnWidth = 12;
		const sl = new SelectList(items, maxVisible, theme, layout);
		const events: string[] = [];
		sl.onSelect = (it: any) => events.push(`select:${it.value}`);
		sl.onCancel = () => events.push("cancel");
		sl.onSelectionChange = (it: any) => events.push(`change:${it.value}`);
		const w = rng.pick([10, 30, 41, 60, 100]);
		const steps: unknown[] = [["init", sl.render(w), sl.getSelectedItem()?.value ?? null, []]];
		const n = 1 + rng.int(14);
		for (let j = 0; j < n; j++) {
			events.length = 0;
			const r = rng.int(10);
			let op: unknown[];
			if (r === 0) { const f = rng.pick(["", "f", "B", "bar", "한", "zzz"]); op = ["filter", f]; sl.setFilter(f); }
			else if (r === 1) { const ix = rng.int(count + 3) - 1; op = ["index", ix]; sl.setSelectedIndex(ix); }
			else { const key = rng.pick(navKeys); op = ["key", key]; sl.handleInput(key); }
			steps.push([op, sl.render(w), sl.getSelectedItem()?.value ?? null, [...events]]);
		}
		lists.push([items, maxVisible, layout, w, steps]);
	}
	out("comp_select", lists);
}
