// 마크다운 외 컴포넌트(image·settings-list·tab-bar·secret-input) 시나리오 픽스처.
import { REF, makeRng, out, randomText } from "./gen_fixtures.ts";

const E = "\x1b";
const b64 = (bytes: number[]) => Buffer.from(bytes).toString("base64");
const u32 = (n: number) => [(n >>> 24) & 255, (n >>> 16) & 255, (n >>> 8) & 255, n & 255];
const u16 = (n: number) => [(n >> 8) & 255, n & 255];
const l16 = (n: number) => [n & 255, (n >> 8) & 255];
const l32 = (n: number) => [n & 255, (n >> 8) & 255, (n >> 16) & 255, (n >>> 24) & 255];
const asc = (s: string) => [...s].map(c => c.charCodeAt(0));

function png(w: number, h: number, extra = 40) { return b64([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, ...u32(13), ...asc("IHDR"), ...u32(w), ...u32(h), ...new Array(extra).fill(7)]); }
function jpeg(w: number, h: number, pad = 0) { return b64([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0, 0, ...new Array(pad).fill(0), 0xff, 0xc0, 0x00, 0x11, 8, ...u16(h), ...u16(w), 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]); }
function gif(w: number, h: number) { return b64([...asc("GIF89a"), ...l16(w), ...l16(h), 0, 0, 0, 0]); }
function webp(kind: string, w: number, h: number) {
	const head = [...asc("RIFF"), 0, 0, 0, 0, ...asc("WEBP"), ...asc(kind)];
	const body = new Array(40).fill(0);
	if (kind === "VP8 ") { const o = 26 - 16; body[o] = (w & 0xff); body[o + 1] = ((w >> 8) & 0x3f) | 0x40; body[o + 2] = h & 0xff; body[o + 3] = ((h >> 8) & 0x3f) | 0x80; }
	if (kind === "VP8L") { const bits = ((w - 1) & 0x3fff) | (((h - 1) & 0x3fff) << 14); const o = 21 - 16; const v = l32(bits >>> 0); for (let i = 0; i < 4; i++) body[o + i] = v[i]!; }
	if (kind === "VP8X") { const o = 24 - 16; const ww = w - 1, hh = h - 1; body[o] = ww & 255; body[o + 1] = (ww >> 8) & 255; body[o + 2] = (ww >> 16) & 255; body[o + 3] = hh & 255; body[o + 4] = (hh >> 8) & 255; body[o + 5] = (hh >> 16) & 255; }
	return b64([...head, ...body]);
}
const big = (n: number) => b64(Array.from({ length: n }, (_, i) => (i * 31 + 7) & 255));

export async function run(): Promise<void> {
	const tc = await import(`${REF}/tui/src/terminal-capabilities.ts`);
	const { Image } = await import(`${REF}/tui/src/components/image.ts`);
	const { SettingsList } = await import(`${REF}/tui/src/components/settings-list.ts`);
	const { TabBar } = await import(`${REF}/tui/src/components/tab-bar.ts`);
	const { SecretInput } = await import(`${REF}/tui/src/components/secret-input.ts`);
	const k = await import(`${REF}/tui/src/keys.ts`);
	const rng = makeRng(0x77696467);
	k.setKittyProtocolActive(false);

	// ── 그림 부호화 순수 함수 ──
	const datas: [string, string][] = [
		["image/png", png(800, 600)], ["image/png", png(1, 1)], ["image/png", png(4000, 10)], ["image/png", png(33, 777)], ["image/jpeg", jpeg(640, 480)], ["image/jpeg", jpeg(1920, 1080, 30)], ["image/gif", gif(320, 200)],
		["image/webp", webp("VP8 ", 500, 300)], ["image/webp", webp("VP8L", 123, 456)], ["image/webp", webp("VP8X", 1024, 768)], ["image/bmp", png(10, 10)], ["image/png", "AAAA"], ["image/png", ""], ["image/jpeg", "/9j/"], ["image/png", big(30)], ["image/png", "not base64!!"],
	];
	const dims: unknown[] = [];
	for (const [mime, d] of datas) dims.push([mime, d, tc.getImageDimensions(d, mime)]);
	out("img_dims", dims);

	const enc: unknown[] = [];
	const payloads = ["", "AAAA", "QUJD", "QUI=", "QQ==", "A", "AAA", "AA=A", "AB==", "A*AA", big(100), big(3000), big(3071), big(3072), big(5000), big(12345), "ABC!"];
	const tryS = (f: () => string) => { try { return { ok: f() }; } catch (e: any) { return { err: String(e.message) }; } };
	for (const p of payloads) {
		enc.push(["id", p, tc.kittyImageId(p)]);
		enc.push(["trans", "a=t,f=100,q=2,i=5", p, tryS(() => tc.encodeKittyTransmission("a=t,f=100,q=2,i=5", p))]);
		enc.push(["trans", "a=T,f=100,q=2,c=40,r=10,i=4294967295,p=2147483647", p, tryS(() => tc.encodeKittyTransmission("a=T,f=100,q=2,c=40,r=10,i=4294967295,p=2147483647", p))]);
		for (const o of [{}, { columns: 10, rows: 5 }, { columns: 10, rows: 5, imageId: 7 }, { imageId: 7, placementId: 9 }, { placementId: 3 }, { columns: 0, rows: 0, imageId: 0 }]) enc.push(["kitty", p, o, tryS(() => tc.encodeKitty(p, o))]);
		enc.push(["transmit", p, 12, tryS(() => tc.encodeKittyTransmit(p, 12))]);
		for (const o of [{}, { width: 10 }, { width: "auto", height: "auto" }, { width: 5, height: "auto", name: "한글 파일.png" }, { name: "" }, { inline: false }, { preserveAspectRatio: false }, { preserveAspectRatio: true, inline: true, width: "50%" }]) enc.push(["iterm2", p, o, tryS(() => tc.encodeITerm2(p, o))]);
	}
	enc.push(["place", tc.encodeKittyPlacement({ imageId: 1, placementId: 2, columns: 3, rows: 4 })]);
	for (const [w, h, tw, cw, ch] of [[800, 600, 40, 9, 18], [1, 1, 1, 9, 18], [100, 1000, 10, 9, 18], [3, 7, 33, 7, 13], [4000, 10, 80, 10, 20]] as number[][]) enc.push(["rows", w, h, tw, cw, ch, tc.calculateImageRows({ widthPx: w, heightPx: h }, tw, { widthPx: cw, heightPx: ch })]);
	out("img_enc", enc);

	// ── 그림 컴포넌트 시나리오 ──
	const PROTOS: [string, string | null][] = [["kitty", E + "_G"], ["iterm2", E + "]1337;File="], ["sixel", E + "Pq"], ["none", null]];
	const mimes = ["image/png", "image/jpeg", "image/gif", "image/webp", "image/bmp", "image/x\nevil"];
	const names = [undefined, "a.png", "한글 이름.png", "ev\x1b[31mil\nname.png", "", "x".repeat(60), "bidi\u202eabc\u200e.png"];
	const imgScen: unknown[] = [];
	for (let i = 0; i < 160; i++) {
		const [pname, proto] = rng.pick(PROTOS);
		tc.setTerminalImageProtocol(proto);
		tc.resetKittyTransmissions();
		const cell = rng.pick([{ widthPx: 9, heightPx: 18 }, { widthPx: 7, heightPx: 15 }, { widthPx: 10, heightPx: 20 }]);
		tc.setCellDimensions(cell);
		const choice = rng.int(10);
		let mime: string, data: string;
		if (choice === 0) { mime = "image/png"; data = "not base64!!"; }
		else if (choice === 1) { mime = "image/png"; data = big(rng.pick([300, 3500, 9000])); }
		else if (choice === 2) { mime = rng.pick(mimes); data = ""; }
		else { [mime, data] = rng.pick(datas.slice(0, 11)); }
		const explicitDims = rng.int(4) === 0 ? { widthPx: 1 + rng.int(3000), heightPx: 1 + rng.int(3000) } : undefined;
		const opts: any = {};
		if (rng.int(2)) opts.maxWidthCells = rng.pick([0, -3, 1, 10, 40, 200, 1.7]);
		if (rng.int(2)) opts.maxHeightCells = rng.pick([1, 5, 20, 0.4, 300]);
		const fn = rng.pick(names); if (fn !== undefined) opts.filename = fn;
		const useRefetch = rng.int(3) === 0;
		if (useRefetch) opts.refetch = () => data;
		const fallbackScope = rng.pick([0, 0, 1, 2]); // 0 없음, 1 그림 억제, 2 억제+커서 중립 허용
		const transmitted: string[] = [];
		tc.setKittyTransmitWriter((s: string) => transmitted.push(s));
		const img = new Image(data, mime, { fallbackColor: (s: string) => `${E}[33m${s}${E}[39m` }, opts, explicitDims);
		const steps: unknown[] = [];
		const nsteps = 1 + rng.int(5);
		for (let j = 0; j < nsteps; j++) {
			const op = rng.pick(["render", "render", "render", "invalidate", "proto"]);
			if (op === "invalidate") { img.invalidate(); steps.push(["invalidate"]); continue; }
			if (op === "proto") { const [n2, p2] = rng.pick(PROTOS); tc.setTerminalImageProtocol(p2); steps.push(["proto", n2]); continue; }
			const w = rng.pick([1, 2, 3, 10, 40, 80, 200]);
			transmitted.length = 0;
			const doRender = () => img.render(w);
			const lines = fallbackScope === 0 ? doRender() : tc.withTerminalGraphicsFallback(doRender, fallbackScope === 2 ? { allowCursorNeutralImages: true } : undefined);
			steps.push(["render", w, lines, [...transmitted], img.retainedBase64DataForTest === undefined]);
		}
		imgScen.push([{ proto: pname, cell, mime, data, explicitDims: explicitDims ?? null, opts: { ...opts, refetch: useRefetch }, fallbackScope }, steps]);
	}
	tc.setTerminalImageProtocol(null);
	out("img_scen", imgScen);

	// ── 설정 목록 ──
	const labels = ["Theme", "Model", "한글 설정", "😀 emoji", "A very long setting label that goes beyond thirty columns", "x", "", "a\tb", "Tab", "tabs & spaces"];
	const vals = ["on", "off", "dark", "light", "한글 값", "v".repeat(70), "ev\x1b[31mil\x1b[0m", "line\nbreak", "", "bidi\u202e"];
	const descs = [undefined, undefined, "짧은 설명", "A longer description that should wrap around when the width is narrow enough to need it.", "한글 설명이 길어지면 줄바꿈이 됩니다 ".repeat(3), ""];
	const keyPool = [`${E}[A`, `${E}[B`, `${E}[A`, `${E}[B`, "\r", "\r", "\r", "\n", " ", E, "y", "y", "k", "z", "z", "n", "\x03", "a", "b", "한", "x", "\x7f", "\x08", "y", "k", "n", "e\u0301", "😀", `${E}[5~`, "\t"];
	const themeSpec = { cursor: "→ " };
	const lists: unknown[] = [];
	for (let i = 0; i < 160; i++) {
		const count = rng.int(11);
		const mk = (jj: number, tag = "") => {
			const kind = rng.int(5);
			const label = rng.pick(labels) + (rng.int(3) === 0 ? `${jj}` : "") + tag;
			const spec: any = { id: `id${jj}${tag}`, label, currentValue: rng.pick(vals), description: rng.pick(descs) };
			if (kind <= 1) spec.values = rng.int(2) ? ["on", "off"] : ["a", "b", "c", "한"];
			else if (kind <= 3) spec.submenu = true;
			return spec;
		};
		const specs = Array.from({ length: count }, (_, j) => mk(j));
		const maxVisible = 1 + rng.int(6);
		const descRows = rng.pick([0, 0, 0, 1, 3]);
		const events: string[] = [];
		const subLog: string[] = [];
		const build = (sp: any) => ({
			id: sp.id, label: sp.label, currentValue: sp.currentValue, description: sp.description, values: sp.values,
			submenu: sp.submenu ? (cur: string, done: any, stored?: string) => ({
				render: (w: number) => [`sub:${JSON.stringify(cur)}:${JSON.stringify(stored)}:${w}`],
				handleInput: (d: string) => {
					subLog.push(d);
					if (d === "y") done("picked");
					else if (d === "k") done("ignored", false);
					else if (d === "n") done(undefined);
					else if (d === "z") done("z", true);
				},
				invalidate: () => subLog.push("inv"),
			}) : undefined,
		});
		const sl = new SettingsList(
			specs.map(build), maxVisible,
			{ label: (t: string, s: boolean) => `${E}[${s ? 1 : 2}m${t}${E}[0m`, value: (t: string, s: boolean) => `${E}[${s ? 36 : 90}m${t}${E}[0m`, description: (t: string) => `${E}[3m${t}${E}[23m`, cursor: themeSpec.cursor, hint: (t: string) => `${E}[2m${t}${E}[22m` },
			(id: string, v: string) => events.push(`change:${id}=${JSON.stringify(v)}`),
			() => events.push("cancel"),
			(it: any) => events.push(`sel:${it?.id ?? "-"}`),
			descRows,
		);
		const w0 = rng.pick([12, 20, 33, 41, 60, 80]);
		const steps: unknown[] = [["init", w0, sl.render(w0), [...events]]];
		events.length = 0;
		const nsteps = 1 + rng.int(20);
		for (let j = 0; j < nsteps; j++) {
			const w = rng.pick([12, 20, 33, 41, 60, 80]);
			const op = rng.int(14);
			if (op === 0) {
				const sp = Array.from({ length: rng.int(8) }, (_, jj) => mk(jj, "s"));
				sl.setItems(sp.map(build));
				steps.push([["setItems", sp], sl.render(w), [...events], [...subLog], w]);
			} else if (op === 1 && specs.length) {
				const id = rng.pick(specs).id, nv = rng.pick(vals);
				sl.updateValue(id, nv);
				steps.push([["update", id, nv], sl.render(w), [...events], [...subLog], w]);
			} else if (op === 2) {
				sl.invalidate();
				steps.push([["invalidate"], sl.render(w), [...events], [...subLog], w]);
			} else {
				const data = rng.pick(keyPool);
				sl.handleInput(data);
				steps.push([["key", data], sl.render(w), [...events], [...subLog], w]);
			}
			events.length = 0;
			subLog.length = 0;
		}
		lists.push([{ specs, maxVisible, descRows }, steps]);
	}
	out("wid_settings", lists);

	// ── 탭 막대 ──
	const tlabels = ["Config", "Tools", "한글 탭", "😀", "A very long tab label for wrapping tests", "x", "Model", "e\u0301"];
	const tabs: unknown[] = [];
	for (let i = 0; i < 120; i++) {
		const n = 1 + rng.int(6);
		const tl = Array.from({ length: n }, (_, j) => ({ id: `t${j}`, label: rng.pick(tlabels) }));
		const init = rng.int(n + 1) - (rng.int(5) === 0 ? 1 : 0);
		const label = rng.pick(["Settings", "설정", "", "A long label prefix here"]);
		const hint = rng.int(3) === 0 ? rng.pick(["(←/→ 이동)", "", "hint"]) : undefined;
		const events: string[] = [];
		const tb = new TabBar(label, tl, { label: (t: string) => `${E}[1m${t}${E}[22m`, activeTab: (t: string) => `${E}[7m${t}${E}[27m`, inactiveTab: (t: string) => `${E}[2m${t}${E}[22m`, hint: (t: string) => `${E}[90m${t}${E}[39m` }, init, hint);
		tb.onTabChange = (t: any, idx: number) => events.push(`${t.id}@${idx}`);
		const initial = tb.render(20);
		const steps: unknown[] = [];
		const nsteps = 1 + rng.int(10);
		for (let j = 0; j < nsteps; j++) {
			const w = rng.pick([1, 5, 10, 20, 33, 60, 100]);
			const op = rng.int(5);
			let desc: unknown, handled: unknown = null;
			if (op === 0) { const ix = rng.int(n + 4) - 2; tb.setActiveIndex(ix); desc = ["set", ix]; }
			else if (op === 1) { tb.nextTab(); desc = ["next"]; }
			else if (op === 2) { tb.prevTab(); desc = ["prev"]; }
			else { const d = rng.pick(["\t", `${E}[Z`, `${E}[C`, `${E}[D`, "a", "\r"]); handled = tb.handleInput(d); desc = ["key", d]; }
			steps.push([desc, handled, tb.getActiveIndex(), tb.getActiveTab()?.id ?? null, tb.render(w), [...events]]);
			events.length = 0;
		}
		tabs.push([{ label, tl, init, hint: hint ?? null }, initial, steps]);
	}
	out("wid_tabbar", tabs);

	// ── 비밀 입력 ──
	const skeys = ["a", "b", " ", "한", "글", "😀", "e\u0301", "\u1112\u1161\u11ab", "foo", "bar baz", "\x7f", `${E}[3~`, `${E}[D`, `${E}[C`, `${E}[H`, `${E}[F`, "\x01", "\x05", "\x02", "\x06", "\x0b", "\x15", "\x17", "\x19", `${E}b`, `${E}f`, "\r", "\n", E, "\x03", `${E}[200~붙여넣\n기${E}[201~`, `${E}[200~abc${E}[201~`];
	const secrets: unknown[] = [];
	for (let i = 0; i < 120; i++) {
		const opt = rng.int(3) === 0 ? { placeholder: rng.pick(["API 키 입력", "key", "😀🇰🇷 긴 안내 문구를 여기에 적습니다"]) } : rng.int(4) === 0 ? {} : undefined;
		const si = new SecretInput(opt as any);
		const events: string[] = [];
		si.onSubmit = (v: any) => { events.push(`submit:${JSON.stringify(v.consume())}:${JSON.stringify(v.consume())}`); };
		si.onEscape = () => events.push("escape");
		const steps: unknown[] = [];
		const w = rng.pick([1, 2, 3, 4, 6, 10, 20, 40]);
		const n = 1 + rng.int(25);
		for (let j = 0; j < n; j++) {
			let data = rng.pick(skeys);
			let rec: unknown = data;
			if (rng.int(30) === 0) { si.clear(); rec = ["clear"]; }
			else if (rng.int(60) === 0) { si.dispose(); rec = ["dispose"]; }
			else si.handleInput(data);
			si.focused = true;
			const f = si.render(w);
			si.focused = false;
			steps.push([rec, f, si.render(w), [...events]]);
			events.length = 0;
		}
		secrets.push([opt?.placeholder ?? null, opt === undefined, w, steps]);
	}
	out("wid_secret", secrets);
}
