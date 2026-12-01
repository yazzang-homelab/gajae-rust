import { REF, makeRng, out } from "./gen_fixtures.ts";

const E = "\x1b";

export async function run(): Promise<void> {
	const kb = await import(`${REF}/tui/src/keybindings.ts`);
	const k = await import(`${REF}/tui/src/keys.ts`);
	const bp = await import(`${REF}/tui/src/bracketed-paste.ts`);
	const kr = await import(`${REF}/tui/src/kill-ring.ts`);
	const rng = makeRng(0xfeed);

	// ── 키 바인딩 ──
	const datas = ["\x03", "\x01", "\x02", "\x06", "\x0b", "\x15", "\x17", "\x19", "\x1f", "\x1d", "\r", "\t", "\x7f", "\x08", E, `${E}[A`, `${E}[B`, `${E}[C`, `${E}[D`, `${E}[H`, `${E}[F`, `${E}[3~`, `${E}[5~`, `${E}[6~`,
		`${E}b`, `${E}f`, `${E}d`, `${E}y`, `${E}\x7f`, `${E}[1;3D`, `${E}[1;5D`, `${E}[1;5C`, `${E}[13;2u`, `${E}[13u`, `${E}[100;6u`, `${E}[68;6u`, `${E}[45;5u`, `${E}[95;5u`, `${E}[93;5u`, `${E}[93;7u`, `${E}[3;3~`,
		`${E}[27;2;95~`, `${E}[95;2u`, `${E}[45;2u`, `${E}[43;2u`, `${E}[61;2u`, `${E}[127;5u`, `${E}[127;3u`, "_", "-", "+", "a", "ㅁ", `${E}[12625;5u`, `${E}[12599;3u`, `${E}[1;2A`, `${E}[120;5u`];
	const defs = kb.TUI_KEYBINDINGS;
	const ids = Object.keys(defs);
	const mgr = new kb.KeybindingsManager(defs);
	const rows: unknown[] = [];
	for (const d of datas) {
		const r: unknown[] = [d];
		for (const kitty of [false, true]) {
			k.setKittyProtocolActive(kitty);
			r.push(ids.filter(id => mgr.matches(d, id)));
		}
		rows.push(r);
	}
	k.setKittyProtocolActive(false);

	// 사용자 재정의 시나리오
	const overrides: unknown[] = [
		{},
		{ "tui.input.submit": "ctrl+j", "tui.input.newLine": ["Enter", "ENTER", "shift+enter"] },
		{ "tui.select.up": ["Up", "ctrl+p", "up"], "tui.select.down": "ctrl+n", "tui.editor.cursorUp": "ctrl+p" },
		{ "tui.editor.pageUp": "ctrl+PageUp", "tui.editor.pageDown": ["ctrl+pagedown", "alt+PAGEDOWN"] },
		{ "tui.editor.undo": ["shift+-", "ctrl+z"], "tui.input.tab": "_" },
		{ "unknown.action": "ctrl+x", "tui.input.copy": undefined },
		{ "tui.input.copy": [], "tui.select.cancel": ["escape"] },
		{ "tui.editor.yank": "ctrl+y", "tui.editor.yankPop": "ctrl+y", "tui.editor.undo": "ctrl+y" },
	];
	const mgrCases: unknown[] = [];
	for (const o of overrides) {
		const m = new kb.KeybindingsManager(defs, o);
		const matched: unknown[] = [];
		for (const d of datas) {
			k.setKittyProtocolActive(false);
			matched.push(ids.filter(id => m.matches(d, id)));
		}
		mgrCases.push({
			user: Object.entries(o as object).map(([key, v]) => [key, v === undefined ? null : v]),
			keys: ids.map(id => m.getKeys(id)),
			conflicts: m.getConflicts().map((c: any) => [c.key, c.keybindings]),
			resolved: Object.entries(m.getResolvedBindings()),
			matched,
		});
	}
	out("keybindings", {
		ids,
		defaults: ids.map(id => [id, [defs[id].defaultKeys].flat(), defs[id].description]),
		datas,
		rows,
		mgrCases,
		collisions: kb.detectDefaultKeyCollisions(defs).map((c: any) => [c.key, c.keybindings]),
	});

	// ── 붙여넣기 괄호 ──
	const pieces = [`${E}[200~`, `${E}[201~`, "hello", "한글😀", `${E}[`, `${E}[2`, `${E}[20`, `${E}[200`, `${E}`, "x", "\n", `${E}[201`, "abc\ndef", "tail"];
	const paste: unknown[] = [];
	for (let n = 0; n < 1200; n++) {
		const h = new bp.BracketedPasteHandler();
		let t = 1000;
		const chunks = 1 + rng.int(7);
		const row: unknown[] = [];
		for (let i = 0; i < chunks; i++) {
			const data = rng.pick(pieces) + (rng.int(3) === 0 ? rng.pick(pieces) : "");
			const dt = rng.pick([0, 1, 10, 999, 1000, 1500]);
			t += dt;
			const r = h.process(data, t);
			row.push([data, dt, r.handled, r.handled ? r.leading : null, r.handled ? (r.pasteContent ?? null) : null, r.handled ? r.remaining : null, h.hasPendingFrame]);
		}
		paste.push(row);
	}
	// 거대 프레임
	{
		const h = new bp.BracketedPasteHandler();
		const big = "x".repeat(bp.BRACKETED_PASTE_FRAME_MAX_BYTES);
		const rows2: unknown[] = [];
		for (const d of [`${E}[200~`, big, "y", "z"]) {
			const r = h.process(d, 5);
			rows2.push([d.length > 100 ? `LEN${d.length}` : d, r.handled, r.handled ? (r.leading.length > 100 ? `LEN${r.leading.length}` : r.leading) : null, r.handled ? (r.pasteContent == null ? null : r.pasteContent.length > 100 ? `LEN${r.pasteContent.length}` : r.pasteContent) : null, r.handled ? r.remaining : null, h.hasPendingFrame]);
		}
		out("paste_big", rows2);
	}
	out("paste", paste);

	// ── 킬 링 ──
	const killOps: unknown[] = [];
	for (let n = 0; n < 400; n++) {
		const ring = new kr.KillRing();
		const ops: unknown[] = [];
		for (let i = 0; i < 1 + rng.int(12); i++) {
			const op = rng.int(5);
			if (op <= 1) {
				const text = rng.pick(["", "a", "bc", "한글", "😀", "x y"]);
				const prepend = rng.int(2) === 0;
				const accumulate = rng.int(2) === 0 ? true : rng.int(2) === 0 ? false : undefined;
				ring.push(text, { prepend, accumulate });
				ops.push(["push", text, prepend, accumulate ?? false, ring.peek() ?? null, ring.length]);
			} else if (op === 2) { ring.rotate(); ops.push(["rotate", ring.peek() ?? null, ring.length]); }
			else if (op === 3) { ops.push(["peek", ring.peek() ?? null, ring.length]); }
			else { ring.clear(); ops.push(["clear", ring.peek() ?? null, ring.length]); }
		}
		killOps.push(ops);
	}
	out("killring", killOps);
}
