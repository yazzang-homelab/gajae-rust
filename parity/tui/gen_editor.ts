// 편집기(components/editor.ts)·자동완성(autocomplete.ts) 기대값. 키 입력열 → 단계별 값·커서·렌더·이벤트.
// 자동완성은 임시 폴더(ROOT)·홈(HOME)의 파일 목록과 슬래시 명령 목록을 쓴다. 경로는 {ROOT}·{HOME} 자리표시자로 저장한다.
// 두 트리의 경로·내용은 fixtures/trees.json이 정의하고(Rust 시험도 같은 목록을 읽는다), 실행 때마다 비우고 새로 만든다.
// 자동완성의 `~`는 시작 때 정해지는 os.homedir()이라 이 구역은 HOME을 대상 홈 트리로 놓고 돌린다. 대신 설정·크래시 로그·로그 폴더는
// GJC_CODING_AGENT_DIR·GJC_CONFIG_DIR로 트리 밖에 두고, 끝나면 대상 트리에 목록 밖 파일이 없는지 검사한다.
// 실행: cd /tmp/tuiref && HOME=/tmp/tuiref/ac/home GJC_CODING_AGENT_DIR=/tmp/tuiref/agent/agent GJC_CONFIG_DIR=/tmp/tuiref/agent BUN_RUNTIME_TRANSPILER_CACHE_PATH=/tmp/tuiref/agent/tcache bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts editor
import * as fs from "node:fs";
import { mkdirSync, rmSync, writeFileSync, symlinkSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { REF, makeRng, out, PIECES, randomText } from "./gen_fixtures.ts";

const E = "\x1b";
const AC = "/tmp/tuiref/ac";
const ROOT = `${AC}/actree`;
const HOME = `${AC}/home`;

/** trees.json: {actree, home} 각각 [경로] 폴더(끝 `/`), [경로, 내용] 파일, [경로, null, 대상] 심볼릭 링크 목록. */
const TREES: Record<"actree" | "home", [string, (string | null)?, string?][]> = JSON.parse(readFileSync(`${import.meta.dir}/fixtures/trees.json`, "utf8"));

function buildTree(): void {
	rmSync(AC, { recursive: true, force: true });
	for (const [base, list] of [[ROOT, TREES.actree], [HOME, TREES.home]] as const) {
		mkdirSync(base, { recursive: true });
		for (const [p, c, link] of list) {
			mkdirSync(dirname(`${base}/${p}`), { recursive: true });
			if (link) symlinkSync(link, `${base}/${p}`);
			else if (p.endsWith("/")) mkdirSync(`${base}/${p}`, { recursive: true });
			else writeFileSync(`${base}/${p}`, c ?? "");
		}
	}
}

/** 만든 트리가 목록과 정확히 같은지(목록 밖 파일이 섞이지 않았는지) 검사한다. */
function verifyTree(): void {
	for (const [base, list] of [[ROOT, TREES.actree], [HOME, TREES.home]] as const) {
		const want = new Set<string>();
		for (const [p] of list) for (let q = p.replace(/\/$/, ""); q && q !== "."; q = dirname(q)) want.add(q);
		const got: string[] = [];
		const walk = (rel: string): void => {
			for (const e of fs.readdirSync(`${base}/${rel}`, { withFileTypes: true })) {
				const r = rel ? `${rel}/${e.name}` : e.name;
				got.push(r);
				if (e.isDirectory()) walk(r);
			}
		};
		walk("");
		const extra = got.filter(g => !want.has(g));
		if (extra.length > 0 || got.length !== want.size) throw new Error(`${base}에 목록 밖 파일: ${extra.slice(0, 5).join(", ")}`);
	}
}

const sub = (s: string): string => s.split(ROOT).join("{ROOT}").split(HOME).join("{HOME}");
const unsub = (s: string): string => s.split("{ROOT}").join(ROOT).split("{HOME}").join(HOME);
const subDeep = (v: any): any => (typeof v === "string" ? sub(v) : Array.isArray(v) ? v.map(subDeep) : v && typeof v === "object" ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, subDeep(x)])) : v);

// ── 가상 시계: 편집기의 100ms 지연 갱신만 가로챈다 ──
const realSetTimeout = globalThis.setTimeout;
const realClearTimeout = globalThis.clearTimeout;
let vnow = 0;
let vseq = 0;
const vtimers = new Map<number, { at: number; fn: () => void }>();
(globalThis as any).setTimeout = (fn: any, delay?: number, ...args: any[]) => {
	if (!new Error().stack?.includes("components/editor.ts")) return realSetTimeout(fn, delay, ...args);
	const id = ++vseq;
	vtimers.set(id, { at: vnow + (delay ?? 0), fn });
	return id as any;
};
(globalThis as any).clearTimeout = (id: any) => {
	if (typeof id === "number" && vtimers.has(id)) vtimers.delete(id);
	else realClearTimeout(id);
};
let inflight = 0;
const tick = () => new Promise<void>(r => realSetTimeout(r, 0));
async function settle(): Promise<void> {
	await tick();
	while (inflight > 0) await tick();
	await tick();
}
async function advance(ms: number): Promise<void> {
	vnow += ms;
	for (;;) {
		const due = [...vtimers.entries()].filter(([, t]) => t.at <= vnow).sort((a, b) => a[1].at - b[1].at || a[0] - b[0])[0];
		if (!due) break;
		vtimers.delete(due[0]);
		due[1].fn();
		await settle();
	}
}

export async function run(): Promise<void> {
	if (process.env.HOME !== HOME || !process.env.GJC_CODING_AGENT_DIR?.startsWith("/tmp/") || process.env.GJC_CODING_AGENT_DIR.startsWith(AC)) {
		throw new Error(`editor 구역은 HOME=${HOME} 이고 GJC_CODING_AGENT_DIR는 ${AC} 밖의 /tmp 아래여야 한다(파일 머리 주석의 실행 명령 참고)`);
	}
	buildTree();
	// 두 트리 밖 폴더의 목록을 읽는 경우(`/` 뿌리 목록 등)는 기계마다 결과가 달라 기록해 시나리오에서 뺀다.
	// 경로 해석(#resolveDirectoryPath)이 뿌리부터 조상 폴더를 훑는 읽기는 이름 확인뿐이라 세지 않는다.
	const leaks: string[] = [];
	const inTree = (p: string) => [ROOT, HOME].some(r => p === r || p.startsWith(`${r}/`));
	const realReaddir = fs.promises.readdir;
	(fs.promises as any).readdir = (p: any, ...a: any[]) => {
		if (!inTree(resolve(String(p))) && !new Error().stack?.split("\n")[2]?.includes("#resolveDirectoryPath")) leaks.push(String(p));
		return (realReaddir as any)(p, ...a);
	};
	const { Editor } = await import(`${REF}/tui/src/components/editor.ts`);
	const ac = await import(`${REF}/tui/src/autocomplete.ts`);
	const k = await import(`${REF}/tui/src/keys.ts`);
	const natives = await import("@gajae-code/natives");
	const rng = makeRng(0xed17);

	const commands = () => [
		{ name: "help", description: "Show help" },
		{
			name: "quit", description: "Exit the app", argumentHint: "[force]",
			getArgumentCompletions: (a: string) => ["force", "now", "later"].filter(x => x.startsWith(a)).map(x => ({ value: x, label: x, description: `quit ${x}` })),
			getInlineHint: (a: string) => (a === "" ? "type an option" : a === "f" ? "orce" : null),
		},
		{ name: "skill:wiggle", description: "Wiggle skill", priority: 2 },
		{ name: "skill:plan", description: "Plan skill", priority: 2 },
		{ name: "한글", description: "한국어 명령" },
		{ name: "model", description: "Select model", priority: 5, argumentHint: "<name>" },
		{ name: "Mode", description: "Switch mode" },
		{ value: "item-one", label: "Item One", description: "pre-built item" },
		{ name: "compact", description: "Compact the conversation" },
		{ name: "copy" },
	];
	const newProvider = (base: string) => {
		const p = new ac.CombinedAutocompleteProvider(commands(), base);
		const gs = p.getSuggestions.bind(p);
		p.getSuggestions = async (...a: any[]) => { inflight++; try { return await gs(...a); } finally { inflight--; } };
		const gf = p.getForceFileSuggestions.bind(p);
		p.getForceFileSuggestions = async (...a: any[]) => { inflight++; try { return await gf(...a); } finally { inflight--; } };
		return p;
	};

	// ── fuzzyFind 직접 ──
	const profile = (query: string, path: string, over: any = {}) => ({ query, path, maxResults: 100, hidden: true, gitignore: true, cache: true, ...over });
	const ffQueries = ["", "a", "main", "MAIN", "rs", "txt", "mark", "readme", "read me", "han", "한", "ㅎㄱ", "ㅎ", "ㅎㄱㅍㅇ", "한글", "ㅎㄱㅁㅅ", "helpers", "src/", "src/ma", "src/util/", "docs/", "docs/my", "docs\\guide", "nested/deep", "deep/er", "file", "zeta", "ZETA", "test", "test_file", "testfile", "x-y", "x_y", "xyz", "emoji", "😀", "ünï", "unï", "un", "f01", "f1", "many", "git", ".git", "hidden", "env", "config", "json", "ignored", "build", "out", "node", "pkg", "index", "link", "broken", "guide md", "my file", "my dir", "  main  ", "\\", "/", "..", "./", "zzzz", "a.b", "a-b", "mn", "mkf", "pj", "pkgj", "rdm", "ts", "alpha", "ALPHA.TS", "Z", "zdir", "adir", "ad", "tx", "t.t", "a/b", "문서", "ㅁㅅ", "ㅎㄱㅁㅅ.md", "\u1112\u1161\u11ab", "\u1112\u1161\u11ab.txt"];
	const ffRows: unknown[] = [];
	for (const q of ffQueries) for (const sub0 of ["", "src", "docs", "nested"]) {
		const path = sub0 ? `${ROOT}/${sub0}` : ROOT;
		const r = await natives.fuzzyFind(profile(q, path));
		ffRows.push([q, sub0, r.matches.map((m: any) => [m.path, m.isDirectory, m.score]), r.totalMatches]);
	}
	for (const [q, over] of [["txt", { maxResults: 5 }], ["txt", { maxResults: 1 }], ["", { maxResults: 3 }], ["main", { hidden: false }], ["ignored", { gitignore: false }], ["out", { gitignore: false }], ["config", { hidden: false }], ["", { hidden: false, maxResults: 200 }], ["", { gitignore: false, maxResults: 500 }]] as [string, any][]) {
		const r = await natives.fuzzyFind(profile(q, ROOT, over));
		ffRows.push([q, JSON.stringify(over), r.matches.map((m: any) => [m.path, m.isDirectory, m.score]), r.totalMatches]);
	}
	out("ac_fuzzy_find", ffRows);

	// ── 순수 함수 ──
	const pure: unknown[] = [];
	const pureTexts = ["", "/", "/h", "/help me", "abc", "`", "`a", "`a`", "``a", "a`b`c`", "\\`a", "\\\\`a", "x /y", "x /y/z", "/skill:a", "/Skill-b", "a /skill:x", "`/h", "a `b /c", "/a`b", "  /x", "한글 /한", "/skill:", "/skill", "```x", "`a``b", "see `x` /y", "\t/h"];
	for (const t of pureTexts) pure.push([t, ac.isInsideInlineCodeSpan(t), ac.hasInlineCodeDelimiter(t), ac.isSkillSlashCommandToken(t), ac.extractSlashCommandTokenPrefix(t)]);
	out("ac_pure", pure);
	const rankRows: unknown[] = [];
	const rq = ["", "h", "help", "HELP", "he", "sk", "skill", "skill wig", "skill:w", "wig", "pl", "plan", "mod", "m", "de", "한", "ㅎ", "q ", "quit", "com", "-", "co", "skill plan", "skill:plan x", "a b c"];
	const rn = ["help", "skill:wiggle", "skill:plan", "model", "Mode", "compact", "quit", "한글", "a-b-c", "copy"];
	for (const q of rq) for (const n of rn) rankRows.push([q, n, ac.getSlashCommandMatchRank(q, n)]);
	out("ac_rank", rankRows);
	const fzRows: unknown[] = [];
	const fzq = ["", "h", "wig", "ㅎㄱ", "ㅎ", "abc", "hlp", "norm", "ㄱ", "한글", "ac", "xyz"];
	const fzt = ["help", "skill:wig", "한글", "hello world", "abc", "", "ac", "한", "Hangul 한글"];
	for (const q of fzq) for (const t of fzt) fzRows.push([q, t, ac.autocompleteFuzzyMatch(q, t), ac.autocompleteFuzzyScore(q, t), ac.normalizeFuzzyText(t)]);
	out("ac_fuzzy_text", fzRows);

	// ── 제공자 직접: 줄·커서 → 제안·완성 ──
	const prov = newProvider(ROOT);
	const lineCases: [string[], number, number][] = [];
	const add = (line: string, col?: number) => lineCases.push([[line], 0, col ?? line.length]);
	for (const s of ["/", "/h", "/he", "/help", "/help ", "/q", "/quit ", "/quit f", "/quit x", "/quit force", "/mo", "/m", "/skill", "/skill:", "/skill:w", "/한", "/한글", "/ㅎ", "/nope", "/xx yy", "/model ", "/copy", "/com", "/cmp", "/Item", "/item", "/co", "  /h", "\t/h", "/H", "/Q", "/M", "/mode", "/MODE", "/s:w", "/w", "/g", "/ ", "/-", "/!!", "/.", "/h/"]) add(s);
	for (const s of ["", " ", "a", "src", "src/", "src/m", "src/ma", "src/util/", "src/util/h", "./", "./s", "./src/", "~/hdocs/", "~/hdocs/B", "~/hdocs/sub/", "{ROOT}/", "{ROOT}/s", "{ROOT}/src/u", "{ROOT}/nope/", "docs/", "docs/my", "docs/my ", "docs/my dir/", "docs/한", "docs/Ün", "n", "nested/", "nested/d", "nested/deep/er/", "many/", "many/f00", "many/f1", ".", "./.", "./.g", ".c", ".config/", "build/", "node_modules/", "node_modules/p", "link_dir/", "link_dir/m", "broken", "br", "link", "link_f", "Z", "z", "a", "T", "t", "x_", "x-", "한", "한글", "emoji", "e", "\u1112\u1161", "\u1112\u1161\u11ab", "하", "ha", "Zdir/", "zdir/", "adir/"]) add(s);
	for (const s of ["cat src/", "cat src/ma", "cat ", "cat docs/", "x=./src/", 'say "docs/my', 'say "docs/my dir/', 'say "docs/my dir/i', "a 'src/", "a=src/m", "`src/", "`src/ma", "see `src/util/", "foo `bar` src/", "foo ./", 'cat "src/', 'cat "', 'cat "a', 'cat "docs/guide', "ls  ", "ls\t", "a  b ", "a\tb/"]) add(s);
	for (const s of ["@", "@m", "@main", "@MAIN", "@src", "@src/", "@src/m", "@src/ma", "@docs/", "@docs/my", "@nested/deep", "@han", "@한", "@ㅎㄱ", "@ㅎ", "@txt", "@rs", "@read", "@readme", "@guide", "@zeta", "@Z", "@x", "@zzz", "@./", "@./s", "@~/hdocs/", "@~/hdocs/B", "@{ROOT}/s", "@{ROOT}/", "@many/", "@many/f1", "@f12", "@f", "@\"my", "@\"docs/my", "@\"docs/my dir/", "@\"docs/my dir/i", '@"', '@"d', "cat @", "cat @m", "cat @src/", "cat @docs/gu", "see @han and", "a@b", "a @", "a @m", "x\t@m", 'x @"my', "@ignored", "@out", "@node", "@pkg", "@git", "@hidden", "@env", "@json", "@link", "@broken", "@unï", "@ünï", "@emoji", "@😀", "@x_y", "@x-z", "@xyz", "@main.rs", "@src/main.rs", "@src/mai/", "@src/nope/x", "@nope/x", "@Makefile", "@make", "@mk", "@pj", "@pkgj", "@a.b", "@.", "@.g", "@.e", "@.c", "@.config/", "@\u1112\u1161\u11ab", "@하", "@한글.t", "@t", "@te", "@test"]) add(s);
	// 커서가 줄 가운데
	for (const [l, c] of [["/he lp", 3], ["abc /h", 2], ["src/ma tail", 6], ["@ma tail", 3], ["한글 /h", 3], ["/quit f", 7], ["cat docs/gu tail", 11], ["emoji 😀 x", 8]] as [string, number][]) lineCases.push([[l], 0, c]);
	// 여러 줄
	lineCases.push([["", "/h"], 1, 2], [["x", "src/m"], 1, 5], [["", " ", "/q"], 2, 2], [["/h", "x"], 1, 1], [["  ", "src/m"], 1, 5], [["a", "@m"], 1, 2], [["a", "", "@s"], 2, 2]);
	// 열은 자리표시자 줄 기준으로 적는다(줄 끝 이상이면 끝). 실제 경로 길이는 실행 환경마다 다르다.
	const phCol = (r: any): number => sub(r.lines[r.cursorLine].slice(0, r.cursorCol)).length; // 완성 뒤 커서 열도 자리표시자 줄 기준
	const provRows: unknown[] = [];
	const items0 = (r: any) => (r ? r.items.map((i: any) => [i.value, i.label, i.description ?? null, i.hint ?? null]) : null);
	for (const [lines, cl, cc] of lineCases) {
		const L = lines.map(unsub);
		const col = cc;
		const text = L[cl]!;
		const cc2 = text === lines[cl] ? col : col + (text.length - lines[cl]!.length) * (col >= lines[cl]!.length ? 1 : 0);
		const useCol = col >= lines[cl]!.length ? text.length : col;
		const [sug, force, sync, hint, should] = await Promise.all([prov.getSuggestions(L, cl, useCol), prov.getForceFileSuggestions(L, cl, useCol), Promise.resolve(prov.trySyncSlashCompletion(text.slice(0, useCol))), Promise.resolve(prov.getInlineHint(L, cl, useCol)), Promise.resolve(prov.shouldTriggerFileCompletion(L, cl, useCol))]);
		const applies: unknown[] = [];
		const target = sug ?? force;
		if (target) for (const idx of [0, target.items.length - 1]) {
			const r = prov.applyCompletion(L, cl, useCol, target.items[idx], target.prefix);
			applies.push([idx, r.lines, r.cursorLine, phCol(r)]);
		}
		if (sync) {
			const r = prov.applyCompletion(L, cl, useCol, sync.items[0], sync.prefix);
			applies.push(["sync", r.lines, r.cursorLine, phCol(r)]);
		}
		void cc2;
		provRows.push(subDeep([lines.map(unsub), cl, col, sug ? [items0(sug), sug.prefix, sug.kind ?? null] : null, force ? [items0(force), force.prefix] : null, sync ? [items0(sync), sync.prefix] : null, hint, should, applies]));
	}
	out("ac_provider", provRows);
	if (leaks.length > 0) throw new Error(`제공자 직접 사례가 두 트리 밖을 읽음: ${leaks.slice(0, 5).join(", ")}`);
	prov.invalidateDirCache();

	// ── 편집기 시나리오 ──
	const theme = {
		selectedPrefix: (s: string) => `${E}[36m${s}${E}[39m`,
		selectedText: (s: string) => `${E}[1m${s}${E}[22m`,
		description: (s: string) => `${E}[2m${s}${E}[22m`,
		scrollInfo: (s: string) => `${E}[3m${s}${E}[23m`,
		noMatch: (s: string) => `${E}[33m${s}${E}[39m`,
		symbols: { cursor: "❯" } as any,
	};
	const symbols = {
		cursor: "❯", inputCursor: "▎",
		boxRound: { topLeft: "╭", topRight: "╮", bottomLeft: "╰", bottomRight: "╯", horizontal: "─", vertical: "│" },
		boxSharp: { topLeft: "┌", topRight: "┐", bottomLeft: "└", bottomRight: "┘", horizontal: "─", vertical: "│", teeDown: "┬", teeUp: "┴", teeLeft: "┤", teeRight: "├", cross: "┼" },
		table: {}, quoteBorder: "│", hrChar: "─", spinnerFrames: ["-"],
	};
	const baseKeys = ["a", "b", " ", "한", "글", "😀", "e\u0301", "\u1112\u1161\u11ab", "foo", "bar baz", "ㅎ", "x_y", "-", "'", "漢字", "ＡＢＣ", "👨‍👩‍👧‍👦", "🇰🇷", "ก็", "long_unbroken_word_here_and_more", "a\tb",
		"\x7f", "\x08", `${E}[3~`, `${E}[D`, `${E}[C`, `${E}[A`, `${E}[B`, `${E}[H`, `${E}[F`, `${E}[5~`, `${E}[6~`, "\x01", "\x05", "\x02", "\x06", "\x0b", "\x15", "\x17", "\x19", `${E}y`, `${E}b`, `${E}f`, `${E}d`, `${E}\x7f`, `${E}[1;5D`, `${E}[1;5C`, "\x1f", "\x1a", "\x1d", `${E}\x1d`,
		"\r", "\n", `${E}\r`, `${E}[13;2u`, `${E}[13;5u`, `${E}[13;2~`, `${E}\n`, E, "\x03", "\t", "\\", `${E}[97u`, `${E}[12593u`, `${E}[97;2u`, `${E}[32;2u`, `${E}[127;2u`, `${E}[3;2~`, `${E}[106;5u`,
		`${E}[200~붙여넣\n기 😀\r\n\t끝${E}[201~`, `${E}[200~abc${E}[201~def`, `x${E}[200~한${E}[201~`, `${E}[200~${E}[106;5u${E}[201~`, `${E}[200~\x00\x01${E}[201~`, `${E}[200~line1\nline2\nline3${E}[201~`,
		`${E}[200~${"0123456789\n".repeat(11)}${E}[201~`, `${E}[200~${"가나다라마바사 ".repeat(160)}${E}[201~`, `${E}[200~/help${E}[201~`, `${E}[200~@src/${E}[201~`];
	const insertTexts = ["inserted", "두 줄\n입니다", "😀\n", "\n\n", "tab\there", "a\r\nb", "e\u0301x", ""];
	const setTexts = ["", "hello", "첫째 줄\n둘째 줄\n셋째 줄", "a\r\nb\rc", "tab\tx", "\x01ctl\x02", "긴 줄 ".repeat(30), "line\n".repeat(8), "😀😀😀", "e\u0301\n한"];
	const histPool = ["first prompt", "두 번째\n여러 줄", "third", "한글 프롬프트 😀", "x".repeat(60)];
	const widths = [3, 4, 6, 10, 15, 20, 32, 40, 80];
	const acKeysTyped = ["/", "/h", "/q", "/qu", "/quit ", "/quit f", "/mo", "/sk", "/skill:w", "/한", "@", "@m", "@src/", "@han", "@ㅎㄱ", "src/", "./", "~/hdocs/", "docs/my", "a src/ma", "cat @s", "x /h", "`src/", "#", "#a", ":joy", "hello", "docs/", "nested/", "many/f", "\"docs/my", "@\"docs/m", "@docs/"];
	const acNav = [`${E}[A`, `${E}[B`, `${E}[5~`, `${E}[6~`, "\r", "\t", E, "\x7f", `${E}[3~`, "\x15", "\x17", `${E}[D`, `${E}[C`, "\x1f", "a", " ", "/", "\n", `${E}\r`, `${E}[200~/h${E}[201~`];

	function cfg(i: number, acMode: boolean) {
		const c: any = { kitty: rng.int(2) === 1, width: rng.pick(widths), border: rng.int(4) !== 0, style: rng.pick(["round", "sharp"]), closed: rng.int(4) === 0, paddingX: rng.pick([undefined, undefined, 0, 1, 2, 3]), themePad: rng.int(5) === 0 ? 1 : undefined };
		c.gutter = !c.border && rng.int(2) === 1 ? rng.pick(["> ", "❯ ", ">", "💬 ", ">>>>>>>>>>"]) : undefined;
		c.prefix = rng.int(5) === 0 ? rng.pick(["$ ", "한 ", ">"]) : undefined;
		c.placeholder = rng.int(4) === 0 ? rng.pick(["  type here  ", "입력하세요", "a very long placeholder text that must be truncated", ""]) : undefined;
		c.termCursor = rng.int(4) === 0;
		c.maxHeight = rng.int(4) === 0 ? 1 + rng.int(8) : undefined;
		c.rightGutter = rng.int(8) === 0 ? 1 + rng.int(3) : 0;
		c.override = rng.int(8) === 0 ? rng.pick([[`${E}[7m█${E}[0m`, 1], ["▮▮", 2], ["", 1]]) : undefined;
		c.top = c.border && rng.int(5) === 0 ? rng.pick([["STATUS", 6], ["very long status content here", 29], ["한글상태", 8]]) : undefined;
		c.disableSubmit = rng.int(10) === 0;
		c.altEnter = rng.int(4) === 0;
		c.tab = rng.pick([0, 0, 0, 1]);
		c.history = rng.int(3) === 0 ? histPool.slice(0, 1 + rng.int(histPool.length)) : [];
		c.store = rng.int(5) === 0 ? ["stored one", "stored two\nmulti", "first prompt"].slice(0, 1 + rng.int(3)) : undefined;
		c.loader = c.store && rng.int(2) === 0;
		c.maxVisible = rng.pick([undefined, 3, 5, 8, 100, 1]);
		c.ac = acMode;
		c.initial = rng.int(6) === 0 ? rng.pick(setTexts) : undefined;
		c.hintStyle = rng.int(6) === 0;
		return c;
	}

	async function runScenario(c: any, steps: unknown[][]) {
		k.setKittyProtocolActive(c.kitty);
		vtimers.clear();
		leaks.length = 0;
		const ed = new Editor({
			borderColor: (s: string) => `${E}[35m${s}${E}[39m`, selectList: theme, symbols, editorPaddingX: c.themePad,
			...(c.hintStyle ? { hintStyle: (t: string) => `${E}[90m${t}${E}[39m` } : {}),
		});
		const events: string[] = [];
		const adds: string[] = [];
		ed.onChange = (t: string) => events.push(`change:${t}`);
		ed.onSubmit = (t: string) => events.push(`submit:${t}`);
		ed.onUndo = (t: string) => events.push(`undo:${t}`);
		ed.onAutocompleteCancel = () => events.push("acCancel");
		ed.onTabDeclined = (t: string) => events.push(`tabDeclined:${t}`);
		ed.onAutocompleteUpdate = () => events.push("acUpdate");
		if (c.altEnter) ed.onAltEnter = (t: string) => events.push(`alt:${t}`);
		if (c.tab) ed.onTab = (t: string) => (t.includes("a") ? true : undefined);
		ed.disableSubmit = c.disableSubmit;
		ed.setBorderVisible(c.border);
		ed.setBorderStyle(c.style);
		ed.setClosedBorderBox(c.closed);
		if (c.paddingX !== undefined) ed.setPaddingX(c.paddingX);
		if (c.gutter) ed.setPromptGutter(c.gutter);
		if (c.prefix) ed.setInputPrefix(c.prefix);
		if (c.placeholder !== undefined) ed.setPlaceholder(c.placeholder);
		ed.setUseTerminalCursor(c.termCursor);
		if (c.maxHeight !== undefined) ed.setMaxHeight(c.maxHeight);
		if (c.rightGutter) ed.setRightGutterWidth(c.rightGutter);
		if (c.override) { ed.cursorOverride = c.override[0] || undefined; ed.cursorOverrideWidth = c.override[1]; }
		if (c.top) ed.setTopBorder({ content: `${E}[33m${c.top[0]}${E}[39m`, width: c.top[1] });
		if (c.maxVisible !== undefined) ed.setAutocompleteMaxVisible(c.maxVisible);
		for (const h of [...c.history].reverse()) ed.addToHistory(h);
		const storage = c.store ? { add: async (p: string) => { adds.push(p); }, getRecent: (_n: number) => c.store.map((prompt: string) => ({ prompt })) } : undefined;
		if (storage) {
			if (c.loader) ed.setHistoryStorageLoader(async () => storage);
			else ed.setHistoryStorage(storage);
		}
		if (c.ac) ed.setAutocompleteProvider(newProvider(ROOT));
		if (c.initial !== undefined) ed.setText(c.initial);
		await settle();
		events.length = 0;
		adds.length = 0;
		vnow = 0;
		const w = c.width;
		const rows: unknown[] = [];
		for (const st of steps) {
			const op = st[0] as string;
			events.length = 0;
			adds.length = 0;
			if (op === "key") ed.handleInput(unsub(st[1] as string));
			else if (op === "text") ed.setText(st[1] as string);
			else if (op === "insert") ed.insertText(st[1] as string);
			else if (op === "history") ed.addToHistory(st[1] as string);
			else if (op === "undoPast") ed.undoPastTransientText(st[1] as string);
			else if (op === "deleteBefore") ed.deleteTextBeforeCursor(st[1] as string);
			else if (op === "wait") await advance(st[1] as number);
			else if (op === "moveStart") ed.moveToLineStart();
			else if (op === "moveEnd") ed.moveToLineEnd();
			else if (op === "msgStart") ed.moveToMessageStart();
			else if (op === "msgEnd") ed.moveToMessageEnd();
			await settle();
			// 세로 이동이 서로게이트 쌍 가운데에 내려앉는 경우는 바이트 오프셋 구현이 표현할 수 없어 시나리오에서 뺀다.
			const { line: cl0, col: cc0 } = ed.getCursor();
			const ln0: string = ed.getLines()[cl0] ?? "";
			const cu = ln0.charCodeAt(cc0);
			const cp = ln0.charCodeAt(cc0 - 1);
			if (cc0 < 0) return null; // 퇴화한 좁은 폭에서 원본이 열을 -1로 만든다
			if (cc0 > 0 && cp >= 0xd800 && cp <= 0xdbff && cu >= 0xdc00 && cu <= 0xdfff) break;
			ed.focused = true;
			const f = ed.render(w);
			rows.push(subDeep([st, ed.getText(), [cl0, cc0], ed.getExpandedText(), ed.getLines(), f, [...events], [...adds], ed.isAutocompleteOpen()]));
		}
		ed.focused = false;
		const final = ed.render(w);
		ed.dispose();
		const res = subDeep({ cfg: c, rows, final });
		// 두 트리 밖(파일 시스템 뿌리 `/`·`@/…` 등)을 읽은 경우는 기계마다 결과가 달라 뺀다.
		if (leaks.length > 0) return null;
		if (rows.some((r: any) => /@"?\/|@"?\.\.\//.test(r[1]))) return null;
		// 폭 1 칸에 넓은 글자를 억지로 넣어 코드 유닛을 쪼개는 퇴화 경우는 바이트 구현이 표현할 수 없어 뺀다.
		if (/\\u[dD][89abAB][0-9a-fA-F]{2}(?!\\u[dD][c-fC-F])|(?<!\\u[dD][89abAB][0-9a-fA-F]{2})\\u[dD][c-fC-F][0-9a-fA-F]{2}/.test(JSON.stringify(res))) return null;
		return res;
	}

	// 일반 편집 시나리오
	const edScen: unknown[] = [];
	for (let i = 0; i < 320; i++) {
		const c = cfg(i, false);
		const steps: unknown[][] = [];
		const n = 1 + rng.int(28);
		for (let j = 0; j < n; j++) {
			const r = rng.int(20);
			if (r === 0) steps.push(["text", rng.pick(setTexts)]);
			else if (r === 1) steps.push(["insert", rng.pick(insertTexts)]);
			else if (r === 2) steps.push(["history", rng.pick(histPool)]);
			else if (r === 3) steps.push([rng.pick(["moveStart", "moveEnd", "msgStart", "msgEnd"])]);
			else if (r === 4) steps.push(["key", randomText(rng, 4).replace(/\x1b|\x00/g, "")]);
			else steps.push(["key", rng.pick(baseKeys)]);
		}
		{ const r = await runScenario(c, steps); if (r) edScen.push(r); }
	}
	out("editor_scen", edScen);

	// 긴 줄·줄바꿈 중심 시나리오(배치·커서 이동)
	const wrapScen: unknown[] = [];
	const wrapTexts = ["the quick brown fox jumps over the lazy dog and keeps running far away", "한글로 아주 긴 문장을 입력하면 줄바꿈이 어떻게 되는지 확인합니다 abc def", "supercalifragilisticexpialidocious_word another", "漢字と日本語のテキスト mixed with ascii words 😀😀😀 end", "a b c d e f g h i j k l m n o p q r s t u v w x y z", "   leading and trailing spaces    ", "x".repeat(50), "😀".repeat(20), "ab\u0301cd ".repeat(10), "\ttabbed\tline\twith\ttabs", "line one\n\nline three is a bit longer than ten\n", "emoji 👨‍👩‍👧‍👦 family 🇰🇷🇺🇸 flags 1️⃣ keycap word"];
	const navKeys = [`${E}[A`, `${E}[B`, `${E}[C`, `${E}[D`, `${E}[H`, `${E}[F`, `${E}[5~`, `${E}[6~`, `${E}[1;5D`, `${E}[1;5C`, "\x01", "\x05", `${E}b`, `${E}f`, "\x7f", `${E}[3~`, "\x0b", "\x15", "\x17", `${E}d`, "\x19", `${E}y`, "\x1f", "x", "한", "\r", " ", `${E}[13;2u`, "\x1d", "\x1d", `${E}\x1d`];
	for (let i = 0; i < 200; i++) {
		const c = cfg(i, false);
		c.width = rng.pick([3, 4, 5, 7, 9, 12, 16, 24, 30]);
		c.history = rng.int(4) === 0 ? histPool.slice(0, 3) : [];
		c.initial = undefined;
		const steps: unknown[][] = [["text", rng.pick(wrapTexts)]];
		const n = 3 + rng.int(30);
		for (let j = 0; j < n; j++) steps.push(["key", rng.pick(navKeys)]);
		{ const r = await runScenario(c, steps); if (r) wrapScen.push(r); }
	}
	out("editor_wrap", wrapScen);

	// 자동완성 시나리오
	const acScen: unknown[] = [];
	for (let i = 0; i < 275; i++) {
		const c = cfg(i, true);
		c.tab = rng.int(10) === 0 ? 1 : 0;
		const steps: unknown[][] = [];
		const phases = 1 + rng.int(4);
		for (let p = 0; p < phases; p++) {
			if (rng.int(6) === 0) steps.push(["text", rng.pick(["", "x", "/", "see src/", "hello world"])]);
			for (const ch of [...rng.pick(acKeysTyped)]) steps.push(["key", ch]);
			const m = rng.int(5);
			for (let j = 0; j < m; j++) {
				const r = rng.int(9);
				if (r === 0) steps.push(["wait", rng.pick([50, 100, 150, 300])]);
				else if (r === 1) for (const ch of [...rng.pick(acKeysTyped)]) steps.push(["key", ch]);
				else if (r === 2) steps.push(["undoPast", rng.pick(["/", "@", "/h", "ma"])]);
				else steps.push(["key", rng.pick(acNav)]);
			}
			if (rng.int(2) === 0) steps.push(["wait", 100]);
		}
		{ const r = await runScenario(c, steps); if (r) acScen.push(r); }
	}
	out("editor_ac", acScen);
	k.setKittyProtocolActive(false);
	(fs.promises as any).readdir = realReaddir;
	verifyTree();
}
