// 원본 coding-agent theme.ts의 색 해석·기호·테마 로드·전역 상태 기대값을 만든다(Rust 시험 gjc-ui/tests/theme_parity.rs).
// 실행: cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_theme
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { makeRng, out, REF } from "./gen_fixtures.ts";

const THEMES = ["blue-crab", "claude-code", "codex", "gruvbox-dark", "opencode", "ouroboros", "red-claw"];
const DEFAULTS = "/root/tmp/gjc-native/upstream/packages/coding-agent/src/modes/theme/defaults";

export async function run(): Promise<void> {
	const home = process.env.GJC_CODING_AGENT_DIR ?? "";
	if (!home.startsWith("/tmp/")) throw new Error("GJC_CODING_AGENT_DIR를 /tmp 아래로 지정하세요(운영 ~/.gjc 보호)");
	const chalk = (await import("chalk")).default;
	if (chalk.level === 0) throw new Error("FORCE_COLOR=3 으로 실행하세요(chalk 수식어 출력)");
	const themesDir = `${home}/themes`;
	rmSync(themesDir, { recursive: true, force: true });
	mkdirSync(themesDir, { recursive: true });

	const m = await import(`${REF}/ca/coding-agent/src/modes/theme/theme.ts`);
	const KEYS: string[] = [...m.THEME_COLOR_KEYS];
	const bgKeys = new Set(["selectedBg", "userMessageBg", "customMessageBg", "toolPendingBg", "toolSuccessBg", "toolErrorBg", "statusLineBg"]);
	const setMode = (mode: "truecolor" | "256color") => {
		if (mode === "truecolor") {
			Bun.env.COLORTERM = "truecolor";
		} else {
			Bun.env.COLORTERM = "";
			Bun.env.TERM = "linux";
		}
	};
	const dump = () => {
		const t = m.theme;
		const fg: Record<string, string> = {}, bg: Record<string, string> = {};
		for (const k of KEYS) (bgKeys.has(k) ? (bg[k] = t.getBgAnsi(k)) : (fg[k] = t.getFgAnsi(k)));
		return { fg, bg, svg: t.getSvgPalette(), mode: t.getColorMode(), preset: t.getSymbolPreset() };
	};
	const dumpSymbols = () => {
		const t = m.theme;
		const all: Record<string, string> = {};
		const groups = ["status", "nav", "tree", "boxRound", "boxSharp", "sep", "icon", "thinking", "checkbox", "format", "md"];
		for (const g of groups) for (const [k, v] of Object.entries(t[g])) all[`${g}.${k}`] = v as string;
		return { all, spinnerStatus: t.getSpinnerFrames("status"), spinnerActivity: t.getSpinnerFrames("activity"), spinnerDefault: t.spinnerFrames, preset: t.getSymbolPreset() };
	};

	await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);

	// ── 1. 색 문자열 → ANSI (Bun.color 경로) ──
	const rng = makeRng(0xc010);
	const hex = (n: number, w: number) => n.toString(16).padStart(w, "0");
	const colors: string[] = [];
	for (let v = 0; v < 4096; v++) colors.push(`#${hex(v, 3)}`);
	for (let i = 0; i < 4000; i++) colors.push(`#${hex(rng.int(0x1000000), 6)}`);
	for (let i = 0; i < 300; i++) colors.push(`#${hex(rng.int(0x10000), 4)}`);
	for (let i = 0; i < 300; i++) colors.push(`#${hex(rng.int(0x100000000), 8)}`);
	for (let v = 0; v < 256; v++) colors.push(`#${hex(v, 2).repeat(3)}`);
	const edge = [0, 46, 47, 48, 49, 94, 95, 96, 114, 115, 116, 134, 135, 136, 154, 155, 156, 174, 175, 176, 194, 195, 196, 214, 215, 216, 234, 235, 236, 255, 8, 18, 28, 38, 58, 78, 98, 118, 138, 158, 178, 198, 218, 238];
	for (const r of edge) for (const g of edge) for (let k = 0; k < 4; k++) colors.push(`#${hex(r, 2)}${hex(g, 2)}${hex(edge[rng.int(edge.length)]!, 2)}`);
	colors.push("#ABCDEF", "#AbC", "  #ff0000", "#ff0000  ", "\t#ff0000\n", "#", "#1", "#12", "#12345", "#1234567", "#123456789", "#gggggg", "#ff 00 00", "ff0000", "", "#FFF", "#ffff", "#ff000080", "#0g0", "#é00", "# ff000");
	out("ui_color", colors.map(c => [c, Bun.color(c, "ansi-16m"), Bun.color(c, "ansi-256")]));

	// ── 2. 내장 테마 전체: 색(모드×색맹) · 기호(프리셋) ──
	const builtinColors: unknown[] = [];
	const builtinSymbols: unknown[] = [];
	for (const name of THEMES) {
		for (const mode of ["truecolor", "256color"] as const) {
			for (const blind of [false, true]) {
				setMode(mode);
				await m.setColorBlindMode(blind);
				const r = await m.setTheme(name);
				if (!r.success) throw new Error(`${name}: ${r.error}`);
				builtinColors.push([name, mode, blind, dump()]);
			}
		}
		await m.setColorBlindMode(false);
		setMode("truecolor");
		for (const preset of [undefined, "unicode", "nerd", "ascii"]) {
			if (preset) await m.setSymbolPreset(preset);
			else await m.setSymbolPreset(m.getSymbolPresetOverride() ?? "unicode");
			await m.setTheme(name);
			builtinSymbols.push([name, preset ?? null, dumpSymbols()]);
		}
		await m.setSymbolPreset("unicode");
	}
	out("ui_theme_colors", builtinColors);
	out("ui_theme_symbols", builtinSymbols);

	// ── 3. 내보내기·밝기·사용 가능한 테마 ──
	const info: unknown[] = [];
	for (const name of THEMES) {
		info.push([name, m.isLightTheme(name), await m.getThemeExportColors(name), await m.getResolvedThemeColors(name)]);
	}
	out("ui_theme_info", info);

	// ── 4. 사용자 테마 파일(스키마 오류·변수 해석·기호 덮어쓰기) ──
	const base = JSON.parse(readFileSync(`${DEFAULTS}/codex.json`, "utf8"));
	const clone = () => structuredClone(base);
	const custom: [string, string][] = [];
	const add = (name: string, v: unknown) => custom.push([name, typeof v === "string" ? v : JSON.stringify(v)]);
	add("ok-plain", clone());
	{ const c = clone(); c.colors.accent = 208; c.colors.border = ""; c.colors.userMessageBg = 236; c.colors.toolErrorBg = ""; add("ok-numbers", c); }
	{ const c = clone(); c.vars = { ...c.vars, a: "b", b: "c", c: "#123456" }; c.colors.accent = "a"; c.colors.border = "b"; add("ok-chain", c); }
	{ const c = clone(); c.vars = { a: "b", b: "a" }; c.colors.accent = "a"; add("bad-circular", c); }
	{ const c = clone(); c.colors.accent = "no_such_var"; add("bad-varref", c); }
	{ const c = clone(); c.colors.accent = "red"; add("bad-cssname", c); }
	{ const c = clone(); c.colors.accent = "#zzzzzz"; add("bad-hex", c); }
	{ const c = clone(); c.colors.statusLineBg = "#zzzzzz"; c.colors.accent = "#yyyyyy"; add("bad-two-hex", c); }
	{ // 키 순서를 뒤집어도 오류가 스키마 순서로 나오는지
		const c = clone(); const rev: Record<string, unknown> = {};
		for (const k of Object.keys(c.colors).reverse()) rev[k] = c.colors[k];
		rev.accent = "no_var_1"; rev.border = "no_var_2"; c.colors = rev; add("bad-order", c);
	}
	{ const c = clone(); delete c.colors.accent; delete c.colors.border; add("bad-missing", c); }
	{ const c = clone(); c.colors.accent = 300; add("bad-range-hi", c); }
	{ const c = clone(); c.colors.accent = -1; add("bad-range-lo", c); }
	{ const c = clone(); c.colors.accent = 1.5; add("bad-float", c); }
	{ const c = clone(); c.colors.accent = null; c.colors.border = true; c.colors.text = ["x"]; c.colors.muted = {}; add("bad-types", c); }
	{ const c = clone(); c.name = 5; add("bad-name", c); }
	{ const c = clone(); delete c.name; add("bad-name-missing", c); }
	{ const c = clone(); c.$schema = 5; add("bad-schema-key", c); }
	{ const c = clone(); c.vars = 5; add("bad-vars-number", c); }
	{ const c = clone(); c.vars = null; add("bad-vars-null", c); }
	{ const c = clone(); c.vars = []; add("bad-vars-array", c); }
	{ const c = clone(); c.vars = { x: [1], y: 1.5, z: 999 }; add("bad-vars-values", c); }
	{ const c = clone(); c.colors = 5; add("bad-colors-number", c); }
	{ const c = clone(); c.colors = []; add("bad-colors-array", c); }
	{ const c = clone(); c.symbols = { preset: "foo", overrides: { a: 1, b: "x" } }; add("bad-symbols", c); }
	{ const c = clone(); c.symbols = 5; add("bad-symbols-type", c); }
	{ const c = clone(); c.symbols = { preset: 5, overrides: [] }; add("bad-symbols-preset-type", c); }
	{ const c = clone(); c.export = { pageBg: {}, cardBg: 5, infoBg: 300 }; add("bad-export", c); }
	{ const c = clone(); c.export = "x"; add("bad-export-type", c); }
	add("bad-json-array", "[]");
	add("bad-json-null", "null");
	add("bad-json-number", "5");
	add("bad-json-string", '"x"');
	add("bad-json-empty-obj", "{}");
	add("bad-json-syntax", "{");
	{ const c = clone(); c.symbols = { preset: "ascii", overrides: { "icon.git": "G", "status.success": "OK!", "no.such.key": "x" } }; add("ok-symbols-ascii", c); }
	{ const c = clone(); c.symbols = { preset: "nerd" }; add("ok-symbols-nerd", c); }
	{ const c = clone(); c.symbols = { overrides: { "sep.dot": " * " } }; add("ok-symbols-override-only", c); }
	{ const c = clone(); c.extra = { anything: 1 }; c.colors.unknownKey = "#fff"; add("ok-extra-keys", c); }
	{ const c = clone(); c.vars = { ...c.vars, pg: "#101010", cg: 17, ig: "pg" }; c.export = { pageBg: "pg", cardBg: "$cg", infoBg: "$ig" }; add("ok-export-vars", c); }
	{ const c = clone(); c.vars = { ...c.vars, pg: "nope" }; c.vars.q = "q2"; c.vars.q2 = "q"; c.export = { pageBg: "q", cardBg: "#222" }; add("ok-export-circular", c); }
	{ const c = clone(); c.export = { pageBg: "unknown_name", cardBg: "", infoBg: 100 }; add("ok-export-plain", c); }
	{ const c = clone(); c.colors.userMessageBg = "#f5f5f5"; add("light-theme", c); }
	{ const c = clone(); c.colors.userMessageBg = 255; add("light-number-bg", c); }
	{ const c = clone(); c.colors.userMessageBg = "#fff"; add("light-short-hex", c); }
	{ const c = clone(); c.colors.userMessageBg = ""; add("light-empty-bg", c); }
	{ const c = clone(); c.colors.toolDiffAdded = "#00ff88"; c.colors.userMessageBg = "#808080"; add("colorblind-hex", c); }
	{ const c = clone(); c.colors.toolDiffAdded = 34; add("colorblind-number", c); }
	{ const c = clone(); c.vars = { ...c.vars, g: "#12ab9c" }; c.colors.toolDiffAdded = "g"; add("colorblind-var", c); }
	{ const c = clone(); c.colors.toolDiffAdded = "#abc"; add("colorblind-short", c); }
	{ const c = clone(); c.colors.toolDiffAdded = "#000000"; add("colorblind-black", c); }
	{ const c = clone(); c.colors.toolDiffAdded = "#ffffff"; add("colorblind-white", c); }
	for (const [name, raw] of custom) writeFileSync(`${themesDir}/${name}.json`, raw);
	writeFileSync(`${themesDir}/not-json.txt`, "x");

	const customResults: unknown[] = [];
	const probes: { mode: "truecolor" | "256color"; blind: boolean; preset?: string }[] = [
		{ mode: "truecolor", blind: false },
		{ mode: "256color", blind: false },
		{ mode: "truecolor", blind: true },
		{ mode: "256color", blind: true },
		{ mode: "truecolor", blind: false, preset: "ascii" },
	];
	for (const [name] of custom) {
		const per: unknown[] = [];
		for (const p of probes) {
			setMode(p.mode);
			await m.setColorBlindMode(p.blind);
			await m.setSymbolPreset((p.preset as "ascii" | undefined) ?? "unicode");
			const r = await m.setTheme(name);
			per.push([p, r, r.success ? dump() : null, r.success ? dumpSymbols() : null]);
		}
		customResults.push([name, per, m.isLightTheme(name), await m.getThemeExportColors(name), await settle(() => m.getResolvedThemeColors(name))]);
	}
	await m.setColorBlindMode(false);
	await m.setSymbolPreset("unicode");
	setMode("truecolor");
	const missing = await m.setTheme("does-not-exist");
	out("ui_theme_custom", { files: custom, results: customResults, missing, available: await m.getAvailableThemes(), withPaths: (await m.getAvailableThemesWithPaths()).map((t: { name: string; path?: string }) => [t.name, t.path ? t.path.replace(home, "<AGENT>") : null]) });

	// ── 5. Theme 메서드: 스타일 함수·생각 테두리·언어 아이콘 ──
	await m.setTheme("red-claw");
	const t = m.theme;
	const samples = ["", "plain", "한글 😀", "a\nb", "x\r\ny", "\x1b[1mbold\x1b[22m tail", "\x1b[22m", "a\x1b[3mi\x1b[23mb", "\n", "\x1b[39mq"];
	const styled = samples.map(s => [s, t.fg("accent", s), t.bg("userMessageBg", s), t.bold(s), t.italic(s), t.underline(s), t.strikethrough(s), t.inverse(s), t.styledSymbol("status.success", "success")]);
	const levels = ["off", "minimal", "low", "medium", "high", "xhigh", "max", "inherit", "weird", ""];
	const thinking = levels.map(l => [l, t.getThinkingBorderColor(l)("T"), t.getBashModeBorderColor()("B"), t.getPythonModeBorderColor()("P")]);
	const langs = ["typescript", "TS", "tsx", "Rust", "c++", "7z", "unknown", "", "bash", "Dockerfile", "İ", "TOML", "mjs", "png", "wasm", "plain", "JSON", "ʻ"];
	const langIcons = [...langs.map(l => [l, t.getLangIcon(l)]), [null, t.getLangIcon(undefined)]];
	out("ui_theme_methods", { styled, thinking, langIcons });

	// ── 6. 전역 상태 기계 ──
	type Step = { op: string; a?: unknown; b?: unknown };
	const scenarios: Step[][] = [
		[{ op: "env", a: { COLORFGBG: "15;0" } }, { op: "init", a: [null, null] }, { op: "env", a: { COLORFGBG: "0;15" } }, { op: "resize" }],
		[{ op: "env", a: { COLORFGBG: "0;15" } }, { op: "init", a: ["codex", "opencode"] }, { op: "mapping", a: ["light", "gruvbox-dark"] }, { op: "mapping", a: ["dark", "ouroboros"] }, { op: "appearance", a: "dark" }, { op: "appearance", a: "light" }, { op: "appearance", a: "light" }],
		[{ op: "env", a: { COLORFGBG: "bad" } }, { op: "init", a: [null, null] }, { op: "set", a: "codex" }, { op: "appearance", a: "light" }, { op: "enableAuto" }],
		[{ op: "env", a: { COLORFGBG: "7;8" } }, { op: "init", a: ["nope", "blue-crab"] }, { op: "env", a: { COLORFGBG: "0" } }, { op: "resize" }],
		[{ op: "env", a: { COLORFGBG: "" } }, { op: "init", a: ["codex", "codex"] }, { op: "preview", a: "gruvbox-dark" }, { op: "restore", a: "codex" }, { op: "preview", a: "missing-theme" }, { op: "set", a: "missing-theme" }],
		[{ op: "env", a: { COLORFGBG: "1;2;3" } }, { op: "init", a: [null, null] }, { op: "instance" }, { op: "appearance", a: "light" }],
		[{ op: "env", a: { COLORFGBG: " 12 ;  9x" } }, { op: "init", a: [null, null] }, { op: "env", a: { COLORFGBG: "0;-1" } }, { op: "resize" }, { op: "preset", a: "ascii" }, { op: "blind", a: true }],
		[{ op: "env", a: { COLORFGBG: "0;15" } }, { op: "init", a: [null, null] }, { op: "preview", a: "codex" }, { op: "resize" }, { op: "restore", a: "codex" }],
	];
	const states: unknown[] = [];
	for (const sc of scenarios) {
		const log: unknown[] = [];
		let changes = 0;
		m.onThemeChange(() => { changes++; });
		let demand: boolean[] = [];
		m.onTerminalAppearanceDemandChange((n: boolean) => demand.push(n));
		for (const s of sc) {
			let res: unknown = null;
			switch (s.op) {
				case "env": for (const [k, v] of Object.entries(s.a as Record<string, string>)) Bun.env[k] = v; break;
				case "init": await m.initTheme(true, undefined, false, (s.a as string[])[0] ?? undefined, (s.a as string[])[1] ?? undefined, false); break;
				case "resize": process.emit("SIGWINCH"); break;
				case "appearance": m.onTerminalAppearanceChange(s.a); break;
				case "mapping": m.setAutoThemeMapping((s.a as string[])[0], (s.a as string[])[1]); break;
				case "set": res = await m.setTheme(s.a as string); break;
				case "preview": res = await m.previewTheme(s.a as string); break;
				case "restore": res = await m.restoreThemePreview(s.a as string); break;
				case "enableAuto": m.enableAutoTheme(); break;
				case "instance": m.setThemeInstance(m.theme); break;
				case "preset": await m.setSymbolPreset(s.a); break;
				case "blind": await m.setColorBlindMode(s.a as boolean); break;
			}
			await Bun.sleep(1);
			log.push({ op: s, res, name: m.getCurrentThemeName(), accent: m.theme.getFgAnsi("accent"), settings: m.getDetectedThemeSettingsPath(), changes, demand: [...demand], preset: m.getSymbolPresetOverride() ?? null, blind: m.getColorBlindMode() });
		}
		states.push(log);
		await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);
		m.stopThemeWatcher();
		Bun.env.COLORFGBG = "";
	}
	out("ui_theme_state", states);

	// ── 7. TUI 헬퍼 ──
	await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);
	const sl = m.getSelectListTheme();
	const md = m.getMarkdownTheme();
	const sw = ["", "텍스트 😀", "line\nbreak"];
	const tuiHelpers = {
		symbols: m.getSymbolTheme(),
		selectList: sw.map(s => [s, sl.selectedPrefix(s), sl.selectedText(s), sl.description(s), sl.scrollInfo(s), sl.noMatch(s)]),
		markdown: sw.map(s => [s, md.heading(s), md.link(s), md.linkUrl(s), md.code(s), md.codeBlock(s), md.codeBlockBorder(s), md.quote(s), md.quoteBorder(s), md.hr(s), md.listBullet(s), md.bold(s), md.italic(s), md.underline(s), md.strikethrough(s)]),
		mdHighlight: ["a\nb", "", "let x = 1;"].map(c => [c, md.highlightCode(c, "typescript"), md.highlightCode(c, undefined), m.highlightCode(c, "rust")]),
		ascii: null as unknown,
	};
	await m.setSymbolPreset("ascii");
	tuiHelpers.ascii = m.getSymbolTheme();
	await m.setSymbolPreset("nerd");
	(tuiHelpers as Record<string, unknown>).nerd = m.getSymbolTheme();
	out("ui_theme_tui", tuiHelpers);
}

async function settle<T>(f: () => Promise<T>): Promise<{ ok: T } | { err: string }> {
	try {
		return { ok: await f() };
	} catch (e) {
		return { err: String(e instanceof Error ? e.message : e) };
	}
}
