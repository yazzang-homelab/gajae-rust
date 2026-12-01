// 마크다운 대조용 문서 모음. 실제 모델 답변 모양(제목·중첩 목록·표·여러 언어 코드 블록·한글·이모지·링크·잘린 중간 상태)을 결정적 난수로 만든다.
import { makeRng } from "./gen_fixtures.ts";

type Rng = ReturnType<typeof makeRng>;

const WORDS = ["hello", "world", "함수", "구현", "테스트", "파서", "렌더러", "the", "quick", "brown", "fox", "async", "await", "Result", "Option<T>", "이 변경은", "원본과", "바이트까지", "같아야", "합니다", "😀", "👍🏽", "🇰🇷", "漢字", "ひらがな", "foo_bar", "snake_case_name", "2*3*4", "a_b_c", "(괄호)", "\"따옴표\"", "it's", "50%", "$HOME", "C:\\path", "x<y", "a&b", "1.5", "—", "…", "e\u0301"];
const URLS = ["https://example.com", "https://example.com/a/b?c=d&e=f#g", "http://localhost:3000/api", "www.example.com/path", "mailto:me@example.com", "./relative/path.md", "../up/file.ts#L10", "/abs/path/file.rs", "~/notes.txt", "#anchor", "https://한글.도메인/경로", "https://example.com/a_(b)_c", "file.txt?x=1#y"];
const LANGS = ["rust", "ts", "typescript", "python", "bash", "sh", "json", "yaml", "diff", "toml", "", "text", "markdown", "svg", "mermaid", "c++", "js title=\"x\""];
const CODE_LINES: Record<string, string[]> = {
	rust: ["fn main() {", "    let x: Vec<u32> = (0..10).collect();", "    println!(\"{x:?}\");", "}", "// 한글 주석", "impl<T: Clone> Foo<T> { pub fn new() -> Self { todo!() } }"],
	ts: ["export async function run(opts: Options): Promise<void> {", "\tconst r = await fetch(url, { method: \"POST\" });", "\tif (!r.ok) throw new Error(`bad ${r.status}`);", "}", "type A = { a: string; b?: number };"],
	python: ["def f(x):", "    return [i * 2 for i in range(x)]", "", "class A: pass", "print(\"안녕하세요 세계 😀\")"],
	bash: ["$ cargo test -p gjc-tui", "export FOO=\"bar baz\"", "for f in *.rs; do echo \"$f\"; done", "# 주석"],
	json: ["{", "  \"name\": \"gjc\",", "  \"list\": [1, 2, 3],", "  \"nested\": { \"k\": null }", "}"],
	yaml: ["key: value", "list:", "  - a", "  - b: 한글"],
	diff: ["--- a/x.rs", "+++ b/x.rs", "@@ -1,3 +1,4 @@", "-old line", "+new line", " context"],
	"": ["plain text without language", "second line", "   indented line", "very long line that goes on and on and on and on and on and on and on and on and on and on and on and on"],
};

function words(rng: Rng, n: number): string {
	const out: string[] = [];
	for (let i = 0; i < n; i++) out.push(rng.pick(WORDS));
	return out.join(" ");
}

function inline(rng: Rng, n = 6): string {
	const parts: string[] = [];
	for (let i = 0; i < n; i++) {
		const k = rng.int(30);
		const w = words(rng, 1 + rng.int(3));
		switch (k) {
			case 0: parts.push(`**${w}**`); break;
			case 1: parts.push(`*${w}*`); break;
			case 2: parts.push(`_${w}_`); break;
			case 3: parts.push(`__${w}__`); break;
			case 4: parts.push(`***${w}***`); break;
			case 5: parts.push(`\`${w}\``); break;
			case 6: parts.push(`[${w}](${rng.pick(URLS)})`); break;
			case 7: parts.push(`[${w}](${rng.pick(URLS)} "제목 ${i}")`); break;
			case 8: parts.push(`<${rng.pick(["https://auto.link/x", "me@example.com"])}>`); break;
			case 9: parts.push(rng.pick(URLS)); break;
			case 10: parts.push(`~~${w}~~`); break;
			case 11: parts.push(`~${w}~`); break;
			case 12: parts.push(`\\*${w}\\*`); break;
			case 13: parts.push(`<b>${w}</b>`); break;
			case 14: parts.push("<!-- 숨김 -->"); break;
			case 15: parts.push(`${w}  \n${words(rng, 2)}`); break;
			case 16: parts.push(`${w}\\\n${words(rng, 2)}`); break;
			case 17: parts.push(`![${w}](img.png)`); break;
			case 18: parts.push(`[${w}][r1]`); break;
			case 19: parts.push(`[${w}]`); break;
			case 20: parts.push(`한글**강조**뒤 ${w}`); break;
			case 21: parts.push(`\`\`a \` b\`\``); break;
			case 22: parts.push(`**${w} \`code\` *nested* [l](${rng.pick(URLS)})**`); break;
			case 23: parts.push(`*${w} **strong** inside*`); break;
			case 24: parts.push(`~~**${w}**~~`); break;
			case 25: parts.push(`\`${w}\`와 \`${w}\``); break;
			default: parts.push(w);
		}
	}
	return parts.join(" ");
}

function codeBlock(rng: Rng, indent = ""): string {
	const lang = rng.pick(LANGS);
	const pool = CODE_LINES[lang] ?? CODE_LINES.rust!;
	const n = rng.int(7);
	const lines: string[] = [];
	for (let i = 0; i < n; i++) lines.push(rng.pick(pool));
	const fence = rng.int(6) === 0 ? "~~~" : rng.int(8) === 0 ? "````" : "```";
	const closed = rng.int(12) !== 0;
	return [`${indent}${fence}${lang}`, ...lines.map(l => indent + l), ...(closed ? [`${indent}${fence}`] : [])].join("\n");
}

function list(rng: Rng, depth: number, baseIndent: string): string {
	const ordered = rng.int(2) === 0;
	const start = rng.int(5) === 0 ? rng.pick([0, 3, 10]) : 1;
	const n = 1 + rng.int(4);
	const loose = rng.int(5) === 0;
	const step = rng.int(3) === 0 ? "    " : "  ";
	const lines: string[] = [];
	const bullet = rng.pick(["-", "*", "+"]);
	for (let i = 0; i < n; i++) {
		const mark = ordered ? `${start + i}${rng.int(8) === 0 ? ")" : "."}` : bullet;
		const task = !ordered && rng.int(6) === 0 ? rng.pick(["[ ] ", "[x] "]) : "";
		const cont = " ".repeat(mark.length + 1);
		lines.push(`${baseIndent}${mark} ${task}${inline(rng, 1 + rng.int(4))}`);
		if (rng.int(6) === 0) lines.push(`${baseIndent}${cont}${inline(rng, 2)}`);
		if (rng.int(7) === 0) { lines.push(""); lines.push(`${baseIndent}${cont}${inline(rng, 3)}`); }
		if (rng.int(9) === 0) { lines.push(""); lines.push(codeBlock(rng, baseIndent + cont)); }
		if (depth < 3 && rng.int(3) === 0) lines.push(list(rng, depth + 1, baseIndent + (ordered ? cont : step)));
		if (loose) lines.push("");
	}
	return lines.join("\n");
}

function table(rng: Rng): string {
	const cols = 2 + rng.int(4);
	const aligns = Array.from({ length: cols }, () => rng.pick(["---", ":---", "---:", ":---:", "-"]));
	const lead = rng.int(3) !== 0;
	const wrap = (cells: string[]) => (lead ? `| ${cells.join(" | ")} |` : cells.join(" | "));
	const cell = () => {
		const k = rng.int(8);
		if (k === 0) return `\`${words(rng, 1)}\``;
		if (k === 1) return `**${words(rng, 1)}**`;
		if (k === 2) return words(rng, 5 + rng.int(8));
		if (k === 3) return "a \\| b";
		if (k === 4) return `[${words(rng, 1)}](${rng.pick(URLS)})`;
		if (k === 5) return "";
		return words(rng, 1 + rng.int(2));
	};
	const rows: string[] = [wrap(Array.from({ length: cols }, () => words(rng, 1 + rng.int(2)))), wrap(aligns)];
	const nr = rng.int(5);
	for (let i = 0; i < nr; i++) {
		const c = Array.from({ length: cols + (rng.int(6) === 0 ? rng.pick([-1, 1]) : 0) }, cell);
		rows.push(wrap(c));
	}
	return rows.join("\n");
}

function quote(rng: Rng, depth: number): string {
	const inner: string[] = [];
	const n = 1 + rng.int(3);
	for (let i = 0; i < n; i++) {
		const k = rng.int(8);
		if (k === 0) inner.push(`# ${inline(rng, 2)}`);
		else if (k === 1) inner.push(list(rng, 2, ""));
		else if (k === 2) inner.push(codeBlock(rng));
		else if (k === 3 && depth < 2) inner.push(quote(rng, depth + 1));
		else inner.push(inline(rng, 3 + rng.int(4)));
		if (i < n - 1) inner.push("");
	}
	const lazy = rng.int(6) === 0;
	const lines = inner.join("\n").split("\n").map((l, i) => (lazy && i > 0 && l !== "" && rng.int(2) === 0 ? l : `> ${l}`.trimEnd()));
	return lines.join("\n");
}

function block(rng: Rng): string {
	const k = rng.int(20);
	if (k < 2) return `${"#".repeat(1 + rng.int(6))} ${inline(rng, 2 + rng.int(2))}`;
	if (k < 8) return Array.from({ length: 1 + rng.int(3) }, () => inline(rng, 4 + rng.int(8))).join(rng.int(5) === 0 ? "  \n" : "\n");
	if (k < 11) return list(rng, 0, "");
	if (k < 13) return table(rng);
	if (k < 16) return codeBlock(rng);
	if (k < 17) return quote(rng, 0);
	if (k < 18) return rng.pick(["---", "***", "___", "- - -"]);
	if (k < 19) return rng.pick(["Title\n=====", "Sub\n---", "<details>\n<summary>펼치기</summary>\n\n내용\n\n</details>", "<div>\nraw html\n</div>", "<!-- c -->", "[r1]: https://ref.example.com \"참조\"", "    indented code\n    second", "\ttab code"]);
	return `${"#".repeat(2 + rng.int(2))} ${words(rng, 3)}\n\n${inline(rng, 5)}`;
}

const HAND = [
	"```mermaid\ngraph TD\n  A-->B\n```\n\n끝", "> ```mermaid\n> graph LR\n> ```", "```mermaid\nflowchart\n```", "```rust\n" + Array.from({ length: 2100 }, (_, i) => `let v${i} = ${i};`).join("\n") + "\n```\n\n뒤", "- 항목\n\n  ```rust\n  let x = 1;\n  ```", "- ```ts\n  a\n  ```",
	"", " ", "\n", "hello", "# 제목", "# H1\n## H2\n### H3\n#### H4\n##### H5\n###### H6", "**bold**", "*a* **b** `c`", "- a\n- b\n  - c\n    - d\n- e", "1. a\n2. b\n   1. c\n10. d",
	"| a | b |\n|---|---|\n| 1 | 2 |", "| 이름 | 설명 |\n|:--|--:|\n| `x` | 한글 설명이 길면 줄바꿈이 되어야 합니다 |\n| y | z |", "```rust\nfn main() {}\n```", "```\nno lang\n```",
	"> quote\n> more\n\nafter", "> a\n> > b\n> > > c", "---\n", "a\n\n\n\nb", "- [ ] todo\n- [x] done", "[a](https://x.y \"t\") and https://bare.url/x.", "<https://auto.link> me@example.com", "~~strike~~ ~single~", "\\*not em\\*",
	"line one  \nline two\\\nline three", "text <!-- hidden --> after", "<div>block</div>\n\nafter", "a*b*c", "snake_case_word and _em_", "1\\. not list", "* * *", "```js\nunclosed", "| a | b |\n|---|---|", "| a |\n|---|\n| x |", "# 제목 #\n\n본문 😀🇰🇷 한글\t탭", "- a\n\n- b\n\n  para\n\n- c", "Setext\n===\n\nSub\n---",
	"[ref]: https://r.example.com\n\n[ref] and [Ref][ref] and ![img][ref]", "    code\n\n    more", "- a\n\n      code in item\n", "```\n```", "``` \n  x\n```", "```ts\n\tindented\n```", "* a\n\n  ```ts\n  code()\n  ```\n* b",
];

export function buildDocs(): string[] {
	const rng = makeRng(0x6d61726b);
	const docs: string[] = [...HAND];
	while (docs.length < 360) {
		const n = 2 + rng.int(9);
		const bs: string[] = [];
		for (let i = 0; i < n; i++) bs.push(block(rng));
		const sep = () => (rng.int(8) === 0 ? "\n\n\n" : "\n\n");
		let d = bs[0]!;
		for (let i = 1; i < bs.length; i++) d += sep() + bs[i];
		if (rng.int(4) === 0) d += "\n";
		docs.push(d);
	}
	return docs;
}

/** 스트리밍으로 잘린 중간 상태: 완성 문서의 임의 접두사. */
export function buildStreamingDocs(base: string[]): string[] {
	const rng = makeRng(0x73747265);
	const out: string[] = [];
	for (let i = 0; i < 140; i++) {
		const d = base[16 + rng.int(base.length - 16)]!;
		if (d.length < 4) continue;
		let cut = d.slice(0, 1 + rng.int(d.length - 1));
		if (/[\ud800-\udbff]$/.test(cut)) cut = cut.slice(0, -1);
		out.push(cut);
	}
	return out;
}
