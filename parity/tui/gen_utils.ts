import { REF, makeRng, out, textCorpus } from "./gen_fixtures.ts";

export async function run(): Promise<void> {
	const u = await import(`${REF}/tui/src/utils.ts`);
	const f = await import(`${REF}/tui/src/fuzzy.ts`);
	const rng = makeRng(0xc0ffee);
	const corpus = textCorpus(1234, 700);

	// visibleWidth / visibleWidths / normalizeTerminalOutput
	out("width", corpus.map(s => [s, u.visibleWidth(s), u.normalizeTerminalOutput(s)]));

	// wrapTextWithAnsi: [text, width, lines]
	out("wrap", corpus.map(s => {
		const w = 1 + rng.int(30);
		return [s, w, u.wrapTextWithAnsi(s, w)];
	}));

	// truncateToWidth: [text, maxWidth, ellipsis(0 유니코드,1 ascii,2 없음), pad, out]
	out("truncate", corpus.map(s => {
		const w = rng.int(25);
		const e = rng.int(3);
		const pad = rng.int(2) === 1;
		return [s, w, e, pad, u.truncateToWidth(s, w, e, pad)];
	}));

	// sliceWithWidth: [text, start, len, strict, outText, outWidth]
	out("slice", corpus.map(s => {
		const start = rng.int(20);
		const len = rng.int(20);
		const strict = rng.int(2) === 1;
		const r = u.sliceWithWidth(s, start, len, strict);
		return [s, start, len, strict, r.text, r.width];
	}));

	// extractSegments: [text, beforeEnd, afterStart, afterLen, strictAfter, before, beforeWidth, after, afterWidth]
	out("segments", corpus.map(s => {
		const be = rng.int(15);
		const as = be + rng.int(10);
		const al = rng.int(20);
		const strict = rng.int(2) === 1;
		const r = u.extractSegments(s, be, as, al, strict);
		return [s, be, as, al, strict, r.before, r.beforeWidth, r.after, r.afterWidth];
	}));

	// 단어 이동: 커서는 UTF-16 인덱스(Rust 시험이 바이트 오프셋으로 바꾼다)
	const words = ["hello world", "foo-bar baz", "it's a test", "한글 단어 이동", "漢字ひらがなカタカナ", "a.b,c;d", "  leading", "trailing  ", "snake_case_name", "x😀y z", "e\u0301clair au", "foo--bar", "don’t-stop", "한글hello세계", "()[]{} text"];
	const wn: unknown[] = [];
	for (const t of words) {
		for (let c = 0; c <= t.length; c++) wn.push([t, c, u.moveWordLeft(t, c), u.moveWordRight(t, c)]);
	}
	out("wordnav", wn);

	// 글자 분류
	const kinds: unknown[] = [];
	for (const ch of ["a", "Z", "5", "_", " ", "\t", "\u00a0", "-", "'", "’", ".", "한", "漢", "あ", "ア", "😀", "$", "+", "é", "\u0301", "()", "ก", "\u3000", "€", "٣", ""]) {
		kinds.push([ch, u.getWordNavKind(ch), u.isWordNavJoiner(ch)]);
	}
	out("wordkind", kinds);

	// fuzzyMatch / fuzzyFilter
	const queries = ["", "a", "mod", "model", "mdl", "sm", "ab1", "1ab", "a1", "한글", "src/mod", "ts", "Foo", "x y", "ｍ", "😀"];
	const texts = ["src/modes/model-picker.ts", "src/mode-list.ts", "model", "a1b2", "1ab", "한글 파일.txt", "Foo Bar", "x_y z", "😀 emoji model", "readme.md", "src/main.ts", "m o d e l", "ab", "foo-bar_baz.ts", "", "MODEL.ts", "İstanbul", "model\u00a0name", "a\u0085b"];
	const fm: unknown[] = [];
	for (const q of queries) for (const t of texts) { const r = f.fuzzyMatch(q, t); fm.push([q, t, r.matches, r.score]); }
	for (let i = 0; i < 300; i++) {
		const q = rng.pick(["a", "b", "ab", "ba", "a1", "1a", "mo", "dl", "ts", "s/m"]) + (rng.int(3) === 0 ? rng.pick(["x", "e", "1"]) : "");
		const t = Array.from({ length: 4 + rng.int(25) }, () => rng.pick(["a", "b", "m", "o", "d", "e", "l", "/", ".", "-", "_", " ", "s", "t", "1", "x"])).join("");
		const r = f.fuzzyMatch(q, t);
		fm.push([q, t, r.matches, r.score]);
	}
	out("fuzzy_match", fm);
	const ff: unknown[] = [];
	const items = texts;
	for (const q of ["", "  ", "mod", "model ts", "src main", "a b", "한글", "zzz", "m d", "  mo  "]) {
		ff.push([q, f.fuzzyFilter(items, q, (x: string) => x)]);
	}
	out("fuzzy_filter", { items, cases: ff });
}
