// 원본 coding-agent 상태줄(status-line/*)과 보조 함수의 기대값(Rust 시험 gjc-ui/tests/status_parity.rs).
// 실행: cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_status
import { mkdirSync } from "node:fs";
import * as os from "node:os";
import { makeRng, out, REF } from "./gen_fixtures.ts";

const SL = `${REF}/ca/coding-agent/src/modes/components/status-line`;

export async function run(): Promise<void> {
	const home = process.env.GJC_CODING_AGENT_DIR ?? "";
	if (!home.startsWith("/tmp/")) throw new Error("GJC_CODING_AGENT_DIR를 /tmp 아래로 지정하세요");
	if (!process.env.HOME?.startsWith("/tmp/")) throw new Error("HOME을 /tmp 아래로 지정하세요");
	const tmpd = "/tmp/tuiref/tmpd";
	process.env.TMPDIR = tmpd;

	const m = await import(`${REF}/ca/coding-agent/src/modes/theme/theme.ts`);
	const seg = await import(`${SL}/segments.ts`);
	const pr = await import(`${SL}/priority-row.ts`);
	const sep = await import(`${SL}/separators.ts`);
	const presets = await import(`${SL}/presets.ts`);
	const mn = await import(`${SL}/model-name.ts`);
	const tr = await import(`${SL}/token-rate.ts`);
	const ct = await import(`${SL}/context-thresholds.ts`);
	const gu = await import(`${SL}/git-utils.ts`);
	const gh = await import(`${SL}/gh.ts`);
	const cmd = await import(`${SL}/command.ts`);
	const utils = await import(`${REF}/utils/src/index.ts`);
	const tui = await import(`${REF}/tui/src/terminal-capabilities.ts`);
	const shared = await import(`${REF}/ca/coding-agent/src/modes/shared.ts`);
	const sc = await import(`${REF}/ca/coding-agent/src/utils/session-color.ts`);
	const ru = await import(`${REF}/ca/coding-agent/src/tools/render-utils.ts`);
	const think = await import(`${REF}/ca/coding-agent/src/thinking.ts`);
	const mt = await import(`${REF}/ca/ai/src/model-thinking.ts`);

	Bun.env.COLORTERM = "truecolor";
	await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);
	const rng = makeRng(0x57a7);
	const pick = <T>(a: readonly T[]): T => a[rng.int(a.length)]!;
	const chance = (p: number) => rng.int(1000) < p * 1000;

	// ── 보조 함수 ──
	const nums = [0, 1, 7, 99, 999, 1000, 1001, 1049, 1050, 1051, 1500, 9949, 9950, 9999, 10000, 10499, 10500, 99499, 99500, 999499, 999500, 999999, 1e6, 1.5e6, 9.95e6, 9949999, 9950000, 99999999, 999499999, 999500000, 1e9, 1.25e9, 9.95e9, 1e10, 1.4e10, 2.5e11, 0.5, 12.75, -5, -1500, 1e21, NaN, Infinity];
	const fmtNums = [...nums, ...Array.from({ length: 800 }, () => Math.round(rng.next() * 10 ** rng.int(11)) / (chance(0.3) ? 100 : 1))];
	const durs = [0, 1, 999, 1000, 1049, 1050, 59949, 59950, 59999, 60000, 61000, 119999, 3599999, 3600000, 3660000, 86399999, 86400000, 90000000, 172800000, 1e10, -5, 5.5, ...Array.from({ length: 600 }, () => Math.round(rng.next() * 10 ** (1 + rng.int(9))))];
	const fixedCases = [0.25, 0.125, 0.35, 1.005, 2.5, 0.05, 0.95, 1234.5678, 99.95, 100, 33.35, 12.25, 0.45, 5e-7, 1e21, -0.25, -1.25];
	const sanitize = ["", "plain", "  pad  ", "a\x1b[31mred\x1b[0mb", "\x1b]0;title\x07x", "\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\", "tab\tnl\ncr\r", "\x9b31mC1", "\x1bPdcs\x1b\\x", "\x1b_apc\x1b\\y", "\x1b^pm\x1b\\z", "\x1bM single", "a    b     c", "\u00a0nbsp\u00a0", "한글\x07bell", "\x7fdel\x80c1\x9fend", "\x1b[", "\x1b]unterminated", "\u2003em\u2003", "\ufefftrim\ufeff", "a\u0085b"];
	const homes = ["/tmp/tuiref/home", "/root", "/", ""];
	const shorts: [string, string][] = [];
	for (const h of homes) for (const p of [`${h}/a/b`, h, `${h}x/y`, "/other", "", `${h}/`, "~", "relative/p"]) shorts.push([p, h]);
	const accents = ["", "a", "main", "한글세션", "session-1", "x".repeat(40), "🙂", "Zz"];
	out2("ui_status_helpers", {
		formatNumber: fmtNums.map(n => [n, utils.formatNumber(n)]),
		formatDuration: durs.map(n => [n, utils.formatDuration(n)]),
		toFixed: fixedCases.flatMap(n => [0, 1, 2].map(d => [n, d, n.toFixed(d)])),
		sanitize: sanitize.map(s => [s, shared.sanitizeStatusText(s)]),
		shorten: shorts.map(([p, h]) => [p, h, ru.shortenPath(p, h)]),
		accent: accents.map(n => [n, sc.getSessionAccentHex(n), sc.getSessionAccentAnsi(sc.getSessionAccentHex(n))]),
		accentAnsi: ["", "#ffffff", "#000", "bogus", "#12345"].map(h => [h, sc.getSessionAccentAnsi(h) ?? null]),
	});

	// ── 모델 이름·토큰 속도·임계값 ──
	const ids: (string | null | undefined)[] = [undefined, null, "", "  ", "claude-sonnet-4-5-20250929", "anthropic/claude-sonnet-4-5-20250929", "openai/gpt-4o-2024-05-13", "gpt-4o", "claude-3-5-haiku-latest", "claude", "claude-", "-claude-x", "CLAUDE-opus-4-1", "a/b/c/d-1-2-3", "x/", "/", "provider/", "gemini-2.5-pro-preview-06-05", "o3-mini-2025-01-31", "model-v2", "model-v2.1.3", "model-20250101", "model-123456", "model-1234567", "llama-3-1-70b", "1-2-3-4", "9-9", "claude-1-2-3", "deepseek/deepseek-r1-0528", "한글-모델-4-5", "a-2025-01-01-v1", "-2025-01-01", "x-v1", "MiniMax-M2.5", "MiniMax-M3[1m]", "qwen3-coder-480b-a35b-instruct", "claude-opus-4-1-20250805-v1"];
	const names = ids.map(i => [i ?? null, mn.shortenModelId(i)]);
	const msgs = (arr: unknown[]) => arr as never;
	const rates: unknown[] = [];
	const bases = [{ role: "assistant", timestamp: 1000, duration: 2000, usage: { output: 100 } }, { role: "assistant", timestamp: 1000, usage: { output: 100 } }, { role: "assistant", timestamp: 1000, duration: 50, usage: { output: 5 } }, { role: "user", timestamp: 1 }, { role: "assistant", timestamp: 1, duration: 1000, usage: { output: 0 } }, { role: "assistant", timestamp: 1, duration: 1000, usage: { output: NaN } }, { role: "assistant", timestamp: 5, duration: 100, usage: { output: 3 } }, { role: "assistant", duration: 100, usage: { output: 3 } }, { role: "assistant", timestamp: 1, duration: -5, usage: { output: 3 } }, { role: "assistant", timestamp: 1, duration: 0, usage: { output: 7 } }, { role: "assistant", timestamp: 1, duration: 3, usage: {} }];
	for (const a of bases) for (const b of [null, ...bases]) for (const streaming of [false, true]) for (const now of [1100, 1099, 5000, 1e9]) {
		const list = b ? [b, a] : [a];
		// JSON은 NaN·undefined를 잃으므로 값을 문자열 표식으로 함께 적는다.
		rates.push([list.map(x => ({ role: x.role ?? null, timestamp: x.timestamp ?? null, duration: x.duration ?? null, output: x.usage ? (x.usage.output ?? null) : null, outputNaN: Number.isNaN(x.usage?.output) })), streaming, now, tr.calculateTokensPerSecond(msgs(list), streaming, now)]);
	}
	const thresholds: unknown[] = [];
	for (const w of [0, -1, NaN, 1000, 100_000, 200_000, 272_000, 400_000, 500_000, 1_000_000, 2_000_000, Infinity]) for (const p of [NaN, -3, 0, 0.1, 10, 25, 49.99, 50, 50.01, 60, 69.99, 70, 80, 89.99, 90, 99, 100, 120]) {
		const l = ct.getContextUsageLevel(p, w);
		thresholds.push([p, w, l, ct.getContextUsageThemeColor(l)]);
	}
	for (const w of [100_000, 200_000, 300_000, 1_000_000]) for (let tokens = 0; tokens <= w; tokens += w / 200) {
		const p = (tokens / w) * 100, l = ct.getContextUsageLevel(p, w);
		thresholds.push([p, w, l, ct.getContextUsageThemeColor(l)]);
	}
	out2("ui_status_small", { names, rates, thresholds });

	// ── 구분자·프리셋·명령 옵션 ──
	const seps: unknown[] = [];
	for (const preset of ["unicode", "nerd", "ascii"] as const) {
		await m.setSymbolPreset(preset);
		await m.setTheme("red-claw");
		for (const style of ["powerline", "powerline-thin", "slash", "pipe", "block", "none", "ascii", "weird", ""]) seps.push([preset, style, sep.getSeparator(style, m.theme)]);
	}
	await m.setSymbolPreset("unicode");
	await m.setTheme("red-claw");
	const presetNames = Object.keys(presets.STATUS_LINE_PRESETS);
	const presetDefs = [...presetNames, "unknown", ""].map(n => [n, presets.getPreset(n)]);
	const cmdCases: unknown[] = [undefined, null, {}, "x", 5, { command: "  ls  " }, { command: 5 }, { timeoutMs: 1 }, { timeoutMs: 1e9 }, { timeoutMs: 49.9 }, { timeoutMs: "100" }, { timeoutMs: NaN }, { refreshMs: 100 }, { refreshMs: 70000.7 }, { refreshMs: -Infinity }, { maxLength: 0 }, { maxLength: 300 }, { maxLength: 12.9 }, { maxLength: null }, { command: "\tx\n", timeoutMs: 600.5, refreshMs: 251, maxLength: 99 }];
	const cmds = cmdCases.map(c => [JSON.stringify(c === undefined ? "__undef__" : c), cmd.normalizeStatusLineCommandOptions(c)]);
	out2("ui_status_defs", { seps, presetDefs, cmds, allIds: seg.ALL_SEGMENT_IDS });

	// ── git·gh ──
	const remotes = ["https://github.com/owner/repo.git", "https://github.com/owner/repo", "git@github.com:owner/repo.git", "ssh://git@github.com/owner/repo.git", "git://github.com/o/r", "https://gitlab.com/o/r.git", "https://github.com/o", "https://github.com/o/r/extra", "github.com:a/b.git.git", "", "https://github.com/한글/repo.git", "https://notgithub.com/a/b", "x github.com/a/b y"];
	const refs = ["origin/main", "origin/feature/x", "main", "", "a/b/c", "/x"];
	const ctxs = [["a", "r1"], ["a", null], ["b", "r1"], ["", ""]] as const;
	const reuse: unknown[] = [];
	for (const c1 of ctxs) for (const c2 of [...ctxs, null, undefined]) for (const pr0 of [undefined, null, { number: 1, url: "u" }]) {
		const cc = c1 ? gu.createPrCacheContext(c1[0], c1[1]) : undefined;
		const cur = c2 === undefined ? null : c2 === null ? null : gu.createPrCacheContext(c2[0], c2[1]);
		reuse.push([c1, c2 === undefined ? "none" : c2, pr0 === undefined ? "undef" : pr0, gu.canReuseCachedPr(pr0, cc, cur)]);
	}
	const heads: unknown[] = [];
	for (const h of [null, { kind: "ref", branchName: "main", ref: "refs/heads/main", headPath: "/r/.git/HEAD" }, { kind: "ref", branchName: null, ref: "refs/tags/v1", headPath: "/r/.git/HEAD" }, { kind: "detached", headPath: "/r/.git/HEAD" }, "throw-error"]) {
		const r = gu.resolveCurrentBranch("/x", () => { if (h === "throw-error") throw new Error("boom"); return h as never; });
		heads.push([h, r]);
	}
	// gh: 주입한 실행기로 PR 조회 결과 비교
	const ghCases: { exitCode: number; stdout: string; stderr: string; timedOut: boolean }[] = [];
	const okJson = (n: unknown, url: unknown) => JSON.stringify({ number: n, url });
	const g = (stdout: string, exitCode = 0, timedOut = false) => ghCases.push({ exitCode, stdout, stderr: "", timedOut });
	g(okJson(12, "https://github.com/o/r/pull/12"));
	g(okJson(12, "https://github.com/o/r/pull/13"));
	g(okJson(12, "http://github.example.com/o/r/pull/12"));
	g(okJson(12, "ftp://github.com/o/r/pull/12"));
	g(okJson(12, "https://user@github.com/o/r/pull/12"));
	g(okJson(12, "https://user:pw@github.com/o/r/pull/12"));
	g(okJson(12, "https://github.com/o/r/pull/12?x=1"));
	g(okJson(12, "https://github.com/o/r/pull/12#frag"));
	g(okJson(12, "https://github.com/o/r/pull/12?"));
	g(okJson(12, "https://github.com/o/r/pull/12#"));
	g(okJson(12, "https://github.com/o/pull/12"));
	g(okJson(12, "https://github.com/o/r/s/pull/12"));
	g(okJson(12, "https://github.com//r/pull/12"));
	g(okJson(12, "https://github.com/o//pull/12"));
	g(okJson(12, "https://GitHub.com:8443/O/R/pull/12"));
	g(okJson(12, "https://github.com/o/r/pull/12/"));
	g(okJson(12, "https://github.com/o/r/pull/012"));
	g(okJson(12, "https://github.com/o/r%20x/pull/12"));
	g(okJson(12, "https://github.com/한글/레포/pull/12"));
	g(okJson(12, "https://github.com/o/r/pull/12\n"));
	g(okJson(12, "https://github.com/o/r/pull/12\x7f"));
	g(okJson(12, " https://github.com/o/r/pull/12"));
	g(okJson(12, "not a url"));
	g(okJson(12, ""));
	g(okJson(12, null));
	g(okJson(12, 5));
	g(okJson(0, "https://github.com/o/r/pull/0"));
	g(okJson(-1, "https://github.com/o/r/pull/-1"));
	g(okJson(1.5, "https://github.com/o/r/pull/1.5"));
	g(okJson("12", "https://github.com/o/r/pull/12"));
	g(okJson(9007199254740991, "https://github.com/o/r/pull/9007199254740991"));
	g(okJson(9007199254740992, "https://github.com/o/r/pull/9007199254740992"));
	g(okJson(7, "https://github.com./o/r/pull/7"));
	g(okJson(7, "https://[::1]/o/r/pull/7"));
	g(okJson(7, "https://127.0.0.1/o/r/pull/7"));
	g(okJson(7, "https:///o/r/pull/7"));
	g("{}");
	g("[]");
	g("null");
	g("{");
	g("", 0);
	g(okJson(12, "https://github.com/o/r/pull/12"), 1);
	g(okJson(12, "https://github.com/o/r/pull/12"), 0, true);
	const ghResults: unknown[] = [];
	for (const c of ghCases) ghResults.push([c, await gh.lookupCurrentPr(async () => c)]);
	// 캐시: 시각 진행에 따른 적중/만료
	const cacheLog: unknown[] = [];
	gh.clearCurrentPrCache();
	let calls = 0;
	const mk = (n: number) => async () => { calls++; return { exitCode: 0, stdout: okJson(n, `https://github.com/o/r/pull/${n}`), stderr: "", timedOut: false }; };
	const steps: [string, number, number][] = [["a", 0, 1], ["a", 59_999, 2], ["a", 60_000, 3], ["b", 60_001, 4], ["a", 60_002, 5], ["a", 119_999, 6], ["b", 120_000, 7], ["a", 120_001, 8], ["a", 120_002, 9]];
	for (const [key, t, n] of steps) {
		const v = await gh.lookupCurrentPrCached(key, mk(n), () => t);
		cacheLog.push([key, t, n, v, calls]);
	}
	out2("ui_status_git", { remotes: remotes.map(r => [r, gu.parseGitHubRepo(r)]), refs: refs.map(r => [r, gu.parseDefaultBranch(r)]), reuse, heads, ghResults, cacheLog });

	// ── MiniMax·생각 라벨 ──
	const models: Record<string, unknown>[] = [];
	for (const [api, provider, baseUrl] of [["anthropic-messages", "minimax", "https://api.minimax.io/anthropic"], ["anthropic-messages", "minimax-cn", "https://api.minimaxi.com/anthropic/v1/"], ["anthropic-messages", "minimax", "https://api.minimaxi.com/anthropic"], ["anthropic-messages", "minimax", "https://api.minimax.io/v1"], ["openai-completions", "minimax-code", "https://api.minimax.io/v1"], ["openai-completions", "minimax-code-cn", "https://api.minimaxi.com/v1//"], ["openai-completions", "minimax-code", "https://api.minimax.io/anthropic"], ["openai-completions", "openai", "https://api.minimax.io/v1"], ["anthropic-messages", "minimax", "http://api.minimax.io/anthropic"], ["anthropic-messages", "minimax", "https://u:p@api.minimax.io/anthropic"], ["anthropic-messages", "minimax", "https://api.minimax.io/anthropic?x=1"], ["anthropic-messages", "minimax", "https://api.minimax.io/anthropic#h"], ["anthropic-messages", "minimax", "https://api.minimax.io:443/anthropic"], ["anthropic-messages", "minimax", "https://api.minimax.io:8443/anthropic"], ["anthropic-messages", "minimax", "bad url"], ["anthropic-messages", "minimax", ""], ["anthropic-messages", "minimax", "HTTPS://API.MINIMAX.IO/anthropic"]] as const)
		for (const id of ["MiniMax-M3", "MiniMax-M3[1m]", "MiniMax-M3x", "MiniMax-M2", "MiniMax-M2.5", "MiniMax-M2-x", "MiniMax-M2[1m]", "MiniMax-M25", "minimax-m2", "gpt-5"]) models.push({ api, provider, baseUrl, id });
	const mm = models.map(x => [x, mt.getMiniMaxThinkingMode(x as never) ?? null]);
	const labels: unknown[] = [];
	for (const x of models.slice(0, 40)) for (const level of ["inherit", "off", "minimal", "low", "medium", "high", "xhigh", "max"]) labels.push([x, level, think.getThinkingLevelMetadata(level, x as never).label]);
	for (const level of ["inherit", "off", "minimal", "low", "medium", "high", "xhigh", "max"]) labels.push([null, level, think.getThinkingLevelMetadata(level).label]);
	out2("ui_status_minimax", { mm, labels });

	await runSegments({ m, seg, pr, utils, tui, rng, pick, chance, home, tmpd });
}


// JSON은 NaN·±Infinity를 null로 잃으므로 문자열 표식으로 바꿔 적는다(읽는 쪽에서 되돌린다).
const enc = (n: number): number | string => (Number.isNaN(n) ? "NaN" : n === Infinity ? "Infinity" : n === -Infinity ? "-Infinity" : n);
const deepEnc = (v: unknown): unknown => (typeof v === "number" ? enc(v) : Array.isArray(v) ? v.map(deepEnc) : v && typeof v === "object" ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, deepEnc(x)])) : v);
const out2 = (name: string, data: unknown): void => out(name, deepEnc(data));
const dec = (v: unknown): number => (v === "NaN" ? NaN : v === "Infinity" ? Infinity : v === "-Infinity" ? -Infinity : (v as number));

async function runSegments(e: { m: any; seg: any; pr: any; utils: any; tui: any; rng: ReturnType<typeof makeRng>; pick: <T>(a: readonly T[]) => T; chance: (p: number) => boolean; home: string; tmpd: string }): Promise<void> {
	const { m, seg, pr, utils, tui, pick, chance, rng, tmpd } = e;
	const hostHome = os.homedir();
	const dirs = [`${tmpd}/a/b`, tmpd, `${hostHome}/tmp/x/y`, `${hostHome}/Projects/p/q`, `${hostHome}/Projects`, hostHome, `${hostHome}/other/deep/dir`, `${hostHome}/한글/폴더`, "/usr/lib", "/tmp", "/", `${hostHome}/Projects/${"long-name-".repeat(8)}z/${"sub".repeat(12)}`, `${tmpd}/${"very-long-segment-".repeat(6)}`, `${hostHome}/tmp`, "/var/tmp", "/usr", `${tmpd}/a b/c`];
	for (const d of dirs) mkdirSync(d, { recursive: true });

	// Date 고정(지역 시각은 실행 환경의 TZ를 따르므로 구성요소를 함께 적는다)
	const RealDate = Date;
	let fixedNow = 1_700_000_000_000;
	class FakeDate extends RealDate {
		constructor(...a: unknown[]) {
			if (a.length === 0) super(fixedNow);
			else super(...(a as [number]));
		}
		static now(): number { return fixedNow; }
	}
	(globalThis as { Date: unknown }).Date = FakeDate;

	const numPool = [0, 0, 0, 1, 2, 3, 5, 42, 100, 999, 1000, 1234, 9950, 12345, 99999, 123456, 1e6, 2.5e6, 1e9, 0.5, 0.25, 0.005, 0.015, 1.005, 12.345, 0.07, 3.14159, -1, NaN, Infinity];
	const pickNum = () => pick(numPool);
	const pct = () => pick([NaN, 0, 0.04, 0.05, 0.25, 1, 12.34, 25, 49.95, 50, 50.049, 63.35, 69.95, 70, 85.5, 89.99, 90, 99.9, 100, 105.55, -2.5, 33.333, 7.25, 0.125]);
	const words = ["", "main", "feature/한글-브랜치", "a".repeat(60), "dev", "x y", "release/1.2.3", "😀", "detached"];
	const models: unknown[] = [null, null, ...[
		["claude-sonnet-4-5-20250929", "Sonnet", "anthropic", "anthropic-messages", "https://api.anthropic.com", true],
		["gpt-5", "GPT-5", "openai", "openai-responses", "https://api.openai.com/v1", true],
		["gpt-4o-2024-05-13", "GPT-4o", "openai", "openai-completions", "https://api.openai.com/v1", false],
		[undefined, "Name Only", "x", "openai-completions", "http://localhost:1234/v1", false],
		["", "Empty Id", "x", "openai-completions", "http://localhost:1234/v1", true],
		["MiniMax-M3", "M3", "minimax", "anthropic-messages", "https://api.minimax.io/anthropic", true],
		["MiniMax-M2.5", "M2.5", "minimax-code", "openai-completions", "https://api.minimax.io/v1", true],
		["MiniMax-M3[1m]", "M3L", "minimax-cn", "anthropic-messages", "https://api.minimaxi.com/anthropic", false],
		["gemini-2.5-pro-preview-06-05", "Gemini", "google", "google-generative-ai", "https://x", true],
		["claude-3-5-haiku-latest", "Haiku", "anthropic", "anthropic-messages", "https://api.anthropic.com", false],
	].map(([id, name, provider, api, baseUrl, thinking]) => ({ id: id ?? null, name, provider, api, baseUrl, thinking }))];
	const levels = [null, "off", "minimal", "low", "medium", "high", "xhigh", "max", "inherit", "bogus", ""];
	const modeCombos = [null, { enabled: false, paused: false }, { enabled: true, paused: false }, { enabled: false, paused: true }, { enabled: true, paused: true }];
	const specs: Record<string, unknown>[] = [];
	for (let i = 0; i < 360; i++) {
		const hasGit = chance(0.7);
		specs.push({
			model: pick(models), thinkingLevel: pick(levels), unavailable: chance(0.15) ? pick(["fast-x", "\x1b[31mbad\x1b[0m name", "  "]) : null, fast: chance(0.25),
			goal: chance(0.5) ? { status: pick([null, "active", "paused", "complete", "dropped", "weird"]), tokensUsed: pickNum() } : null, goalFooter: chance(0.5),
			oauth: chance(0.3), sessionId: pick([null, "", "abcdef0123456789", "short", "한글세션아이디입니다"]), sessionName: pick([null, "", "my session", "한글 세션\x1b[31m!", "x".repeat(50), "a\tb"]),
			options: {
				model: chance(0.5) ? pick([{}, { showThinkingLevel: false }, { showContextPercent: false }, { showThinkingLevel: true, showContextPercent: true }]) : undefined,
				path: chance(0.5) ? pick([{}, { abbreviate: false }, { maxLength: 10 }, { maxLength: 1 }, { maxLength: 0 }, { maxLength: 25.7 }, { stripWorkPrefix: false }, { maxLength: 200, abbreviate: true }]) : undefined,
				git: chance(0.5) ? pick([{}, { showBranch: false }, { showStaged: false }, { showUnstaged: false }, { showUntracked: false }, { showBranch: false, showStaged: false, showUnstaged: false, showUntracked: false }]) : undefined,
				time: chance(0.5) ? pick([{}, { format: "12h" }, { format: "24h", showSeconds: true }, { format: "12h", showSeconds: true }, { showSeconds: false }]) : undefined,
				usage: chance(0.5) ? pick([{}, { mode: "used" }, { mode: "remaining" }]) : undefined,
				command: chance(0.4) ? pick([{}, { maxLength: 10 }, { maxLength: 500 }, { maxLength: 1 }, { command: "x" }]) : undefined,
			},
			plan: pick(modeCombos), goalMode: pick(modeCombos),
			usageStats: { input: pickNum(), output: pickNum(), cacheRead: pickNum(), cacheWrite: pickNum(), premiumRequests: pick([0, 0, 1, 2.5, 0.005, 0.015, 1.005, 3.333, 12, NaN]), cost: pick([0, 0, 0.0004, 0.005, 0.015, 0.125, 1.005, 1.5, 12.345, 99.995, 1234.5678, NaN]), tokensPerSecond: chance(0.5) ? null : pick([0, 0.05, 0.25, 1, 12.35, 99.95, 1234.5, NaN]) },
			contextPercent: chance(0.15) ? null : pct(), contextWindow: pick([0, 0, 1000, 8192, 128000, 200000, 272000, 1_000_000, 1.5e6, -5, NaN]), contextPctSegmentActive: pick([null, true, false]),
			autoCompact: chance(0.5), subagentCount: pick([0, 0, 1, 3, 12, 0.5]),
			jobs: { activeMonitorCount: pick([0, 0, 1, 4]), activeCronCount: pick([0, 0, 2]), foldedJobs: pick([null, [], [true], [false], [true, true, false]]), worstState: pick(["none", "running", "failed"]) },
			sessionStartDelta: pick([0, 500, 999, 1000, 1049, 1050, 59_949, 61_000, 3_700_000, 90_000_000, 200_000_000, -1000, 123_456_789]),
			git: { branch: hasGit ? pick(words) : null, status: chance(0.6) ? { staged: pick([0, 0, 1, 12]), unstaged: pick([0, 0, 3, 120]), untracked: pick([0, 0, 2, 5]) } : null, pr: chance(0.4) ? { number: pick([1, 42, 12345]), url: pick(["https://github.com/o/r/pull/42", "https://x/y"]) } : null },
			usage: chance(0.4) ? Array.from({ length: pick([0, 1, 2, 3]) }, () => ({ label: pick(["5h", "week", "한글", ""]), percent: pick([0, 3.5, 19.5, 20, 20.5, 49.5, 50, 50.5, 79.5, 80, 99.6, 100, 120, -3, 66.667]), resetValue: pick([null, 0, 5, 59, 60, 61, 119, 120, 1440, 23, 24, 25, 49, 100]), resetUnit: pick([null, "m", "h"]) })) : null,
			command: pick([null, { output: null, failed: false, pending: false }, { output: "hello", failed: false, pending: false }, { output: "a\x1b[31mred\x1b[0m   b\nc", failed: false, pending: false }, { output: "", failed: true, pending: false }, { output: null, failed: true, pending: true }, { output: null, failed: false, pending: true }, { output: "한글 출력 ".repeat(30), failed: false, pending: false }, { output: "   ", failed: false, pending: false }]),
			hyperlinks: chance(0.5), dir: rng.int(dirs.length), now: fixedNow + rng.int(86_400_000) * 997 + pick([0, 1, 60_000, 3_600_000]),
			width: pick([0, 1, 10, 40, 80, 120, 200]),
		});
	}

	const mkCtx = (s: Record<string, any>) => {
		const model = s.model ? { ...s.model, id: s.model.id ?? undefined } : undefined;
		const session = {
			state: { model, thinkingLevel: s.thinkingLevel ?? undefined },
			getUnavailableModelProfile: () => s.unavailable ?? undefined,
			isFastModeActive: () => s.fast,
			getGoalModeState: () => (s.goal ? { goal: { status: s.goal.status ?? undefined, tokensUsed: dec(s.goal.tokensUsed) } } : undefined),
			settings: { get: (k: string) => (k === "goal.statusInFooter" ? s.goalFooter : undefined) },
			modelRegistry: { isUsingOAuth: () => s.oauth },
			sessionManager: { getSessionId: () => s.sessionId ?? undefined, getSessionName: () => s.sessionName ?? undefined },
		};
		const u = s.usageStats;
		return {
			session, width: s.width, options: s.options, planMode: s.plan ?? undefined, goalMode: s.goalMode ?? undefined,
			usageStats: { input: dec(u.input), output: dec(u.output), cacheRead: dec(u.cacheRead), cacheWrite: dec(u.cacheWrite), premiumRequests: dec(u.premiumRequests), cost: dec(u.cost), tokensPerSecond: u.tokensPerSecond === null ? null : dec(u.tokensPerSecond) },
			contextPercent: s.contextPercent === null ? undefined : dec(s.contextPercent), contextWindow: dec(s.contextWindow), contextPctSegmentActive: s.contextPctSegmentActive ?? undefined,
			autoCompactEnabled: s.autoCompact, subagentCount: s.subagentCount,
			jobs: { monitors: [], crons: [], foldedJobs: s.jobs.foldedJobs ? s.jobs.foldedJobs.map((b: boolean) => ({ backgrounded: b })) : undefined, activeMonitorCount: s.jobs.activeMonitorCount, activeCronCount: s.jobs.activeCronCount, worstState: s.jobs.worstState, failedUnacknowledged: false },
			sessionStartTime: s.now - s.sessionStartDelta,
			git: { branch: s.git.branch ?? undefined, status: s.git.status ?? undefined, pr: s.git.pr ?? undefined },
			usage: s.usage ? { windows: s.usage.map((w: any) => ({ ...w, resetValue: w.resetValue ?? undefined, resetUnit: w.resetUnit ?? undefined })) } : undefined, command: s.command ?? undefined,
		};
	};
	const ids = [...seg.ALL_SEGMENT_IDS, "bogus", "", "constructor", "a\x1b[31mb", "x".repeat(40), "__proto__", "toString"];
	const results: unknown[] = [];
	const rows: unknown[] = [];
	for (const preset of ["unicode", "nerd", "ascii"] as const) {
		await m.setSymbolPreset(preset);
		await m.setTheme("red-claw");
		const per: unknown[] = [];
		for (let i = 0; i < specs.length; i++) {
			const s = specs[i]! as Record<string, any>;
			fixedNow = s.now;
			utils.setProjectDir(dirs[s.dir]!);
			tui.TERMINAL.hyperlinks = s.hyperlinks;
			const ctx = mkCtx(s);
			const d = new Date();
			const env = { projectDir: utils.getProjectDir(), home: os.homedir(), tmp: os.tmpdir(), host: os.hostname(), h: d.getHours(), mi: d.getMinutes(), se: d.getSeconds() };
			if (preset === "unicode") rows.push([i, env]);
			per.push(ids.map(id => seg.renderSegment(id, ctx)));
		}
		results.push([preset, per]);
	}
	// 우선순위 줄: 사양마다 여러 폭·포함 조합
	const priority: unknown[] = [];
	await m.setSymbolPreset("unicode");
	await m.setTheme("red-claw");
	const incs = [{ context: true, goal: true, model: true }, { context: true, goal: false, model: true }, { context: false, goal: true, model: false }, { context: true, goal: false, model: false }, { context: false, goal: false, model: true }, { context: false, goal: true, model: true }];
	for (let i = 0; i < specs.length; i++) {
		const s = specs[i]! as Record<string, any>;
		const ctx = mkCtx(s);
		for (const w of [0, 2, 5, 9, 14, 20, 30, 45, 70, 120]) for (const inc of [incs[i % 6]!, incs[(i + 1) % 6]!]) priority.push([i, w, inc, pr.buildPriorityRow(ctx, w, inc)]);
	}
	(globalThis as { Date: unknown }).Date = RealDate;
	out2("ui_status_segments", { specs, ids, results, envs: rows, priority, dirs });
}
