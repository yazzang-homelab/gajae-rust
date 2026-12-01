import { REF, makeRng, out } from "./gen_fixtures.ts";
import { buildDocs, buildStreamingDocs } from "./md_corpus.ts";

// 토큰 덤프: Rust 쪽 `dump_token`과 같은 모양이어야 한다.
function dumpList(toks: any[] | undefined): unknown {
	return toks ? toks.map(dump) : null;
}
function dump(t: any): unknown {
	switch (t.type) {
		case "space": case "hr": case "br": return [t.type, t.raw];
		case "code": return [t.type, t.raw, t.text, t.lang ?? null];
		case "heading": return [t.type, t.raw, t.text, t.depth, dumpList(t.tokens)];
		case "blockquote": return [t.type, t.raw, t.text, dumpList(t.tokens)];
		case "list": return [t.type, t.raw, t.ordered, t.start === "" ? null : t.start, t.loose, t.items.map((i: any) => ["list_item", i.raw, i.text, i.task, i.checked ?? null, i.loose, dumpList(i.tokens)])];
		case "html": return [t.type, t.raw, !!t.block, !!t.pre, t.text];
		case "def": return [t.type, t.tag, t.raw, t.href, t.title ?? null];
		case "table": return [t.type, t.raw, t.header.map((c: any) => [c.text, dumpList(c.tokens)]), t.rows.map((r: any[]) => r.map((c: any) => [c.text, dumpList(c.tokens)]))];
		case "paragraph": case "text": return [t.type, t.raw, t.text, dumpList(t.tokens)];
		case "escape": case "codespan": return [t.type, t.raw, t.text];
		case "link": case "image": return [t.type, t.raw, t.text, t.href, dumpList(t.tokens)];
		case "strong": case "em": case "del": return [t.type, t.raw, t.text, dumpList(t.tokens)];
		case "checkbox": return [t.type, t.raw, t.checked];
		default: return ["?" + t.type, t.raw];
	}
}

const E = "\x1b";
const sgr = (a: number, b: number) => (s: string) => `${E}[${a}m${s}${E}[${b}m`;
export const symbols = {
	cursor: ">", inputCursor: "|",
	boxRound: { topLeft: "╭", topRight: "╮", bottomLeft: "╰", bottomRight: "╯", horizontal: "─", vertical: "│" },
	boxSharp: { topLeft: "┌", topRight: "┐", bottomLeft: "└", bottomRight: "┘", horizontal: "─", vertical: "│", teeDown: "┬", teeUp: "┴", teeLeft: "┤", teeRight: "├", cross: "┼" },
	table: { topLeft: "┌", topRight: "┐", bottomLeft: "└", bottomRight: "┘", horizontal: "─", vertical: "│", teeDown: "┬", teeUp: "┴", teeLeft: "┤", teeRight: "├", cross: "┼" },
	quoteBorder: "│", hrChar: "─", spinnerFrames: ["-"],
};
// 테마 A: 닫는 코드가 39/22/23 식, 테마 B: 모두 0m(인용에서 SGR 재적용 경로를 시험한다).
export function themeA(withHighlight = true, mermaid = false) {
	return {
		heading: sgr(36, 39), link: sgr(34, 39), linkUrl: sgr(90, 39), code: sgr(33, 39), codeBlock: sgr(32, 39), codeBlockBorder: sgr(90, 39),
		quote: sgr(2, 22), quoteBorder: sgr(90, 39), hr: sgr(90, 39), listBullet: sgr(36, 39),
		bold: sgr(1, 22), italic: sgr(3, 23), strikethrough: sgr(9, 29), underline: sgr(4, 24),
		highlightCode: withHighlight ? (code: string, lang?: string) => code.split("\n").map(l => (lang ? `${E}[35m${l}${E}[39m` : l)) : undefined,
		resolveMermaidAscii: mermaid ? (src: string) => (src.includes("graph") ? `${E}[31mA --> B${E}[0m\n  |\n  C` : null) : undefined,
		symbols,
	};
}
export function themeB() {
	const z = (a: number) => (s: string) => `${E}[${a}m${s}${E}[0m`;
	return {
		heading: z(35), link: z(34), linkUrl: z(90), code: z(33), codeBlock: z(32), codeBlockBorder: z(90),
		quote: z(32), quoteBorder: z(90), hr: z(90), listBullet: z(36),
		bold: z(1), italic: z(3), strikethrough: z(9), underline: z(4),
		highlightCode: (code: string, lang?: string) => (lang === "rust" ? code.split("\n").map(l => `${E}[1m${l}${E}[0m`) : code.split("\n")),
		symbols,
	};
}

export async function run(): Promise<void> {
	const marked = await import("/tmp/tuiref/node_modules/marked/lib/marked.esm.js");
	const { Markdown, renderInlineMarkdown } = await import(`${REF}/tui/src/components/markdown.ts`);
	const caps = await import(`${REF}/tui/src/terminal-capabilities.ts`);
	const docs = buildDocs();
	const streaming = buildStreamingDocs(docs);
	const all = [...docs, ...streaming];

	// ── 토큰화 ──
	class Strict extends marked.Tokenizer {
		override del(src: string) {
			const m = /^(~~)(?=[^\s~])((?:\\.|[^\\])*?(?:\\.|[^\s~\\]))\1(?=[^~]|$)/.exec(src);
			if (!m) return undefined;
			return { type: "del", raw: m[0], text: m[2], tokens: (this as any).lexer.inlineTokens(m[2]) };
		}
	}
	const strictParser = new marked.Marked();
	strictParser.setOptions({ tokenizer: new Strict() });
	const toks: unknown[] = [];
	for (const d of all) toks.push([d, strictParser.lexer(d).map(dump), marked.marked.lexer(d).map(dump)]);
	out("md_tokens", toks);

	// ── 렌더 ──
	const rng = makeRng(0x72656e64);
	const widths = [1, 2, 3, 5, 10, 20, 33, 40, 60, 80, 120];
	const T = (caps as any).TERMINAL;
	const cwd = process.cwd();
	const home = process.env.HOME;
	const configs = [
		{ theme: "A", px: 0, py: 0, indent: 2, dts: null as any, hl: true, links: false },
		{ theme: "A", px: 1, py: 1, indent: 2, dts: { color: "37" }, hl: true, links: true },
		{ theme: "B", px: 2, py: 0, indent: 4, dts: { color: "37", bold: true, italic: true }, hl: true, links: false },
		{ theme: "A", px: 1, py: 0, indent: 0, dts: { bg: "44", strike: true, underline: true }, hl: false, links: true },
		{ theme: "A", px: 0, py: 1, indent: 2, dts: null, hl: true, links: false, mermaid: true },
	];
	const renders: unknown[] = [];
	for (let i = 0; i < all.length; i++) {
		const text = all[i]!;
		const cn = rng.pick([0, 1, 2, 3, 4]);
		const forced = i < 6;
		const cfg0 = configs[i % 3 === 0 ? cn : rng.pick([0, 1, 2, 3, 4])]!;
		for (let k = 0; k < (forced ? 5 : 3); k++) {
			const cfg = forced ? configs[k]! : cfg0;
			const w = rng.pick(widths);
			T.hyperlinks = cfg.links;
			const th = cfg.theme === "A" ? themeA(cfg.hl, (cfg as any).mermaid) : themeB();
			const dts = cfg.dts && {
				...(cfg.dts.color ? { color: sgr(Number(cfg.dts.color), 39) } : {}),
				...(cfg.dts.bg ? { bgColor: sgr(Number(cfg.dts.bg), 49) } : {}),
				bold: cfg.dts.bold, italic: cfg.dts.italic, strikethrough: cfg.dts.strike, underline: cfg.dts.underline,
			};
			const lines = new Markdown(text, cfg.px, cfg.py, th, dts, cfg.indent).render(w);
			renders.push([text, ci(cfg), w, lines]);
		}
	}
	T.hyperlinks = false;
	out("md_render", renders);

	// ── 인라인 렌더 ──
	const inl: unknown[] = [];
	for (let i = 0; i < all.length; i += 2) {
		const th = themeA(true);
		inl.push([all[i], renderInlineMarkdown(all[i], th), renderInlineMarkdown(all[i], th, sgr(37, 39))]);
	}
	out("md_inline", inl);

	// ── 스트리밍 시나리오(가짜 시계) ──
	const md = await import(`${REF}/tui/src/components/markdown.ts`);
	const scen: unknown[] = [];
	for (let s = 0; s < 60; s++) {
		const base = docs[16 + rng.int(docs.length - 16)]!;
		let now = 1000;
		md.__setMarkdownNowForTest(() => now);
		const th = themeA(true);
		const m = new Markdown("", 1, 0, th, undefined, 2);
		m.setStreaming(true);
		const w = rng.pick([20, 40, 80]);
		const ops: unknown[] = [];
		const results: unknown[] = [];
		let pos = 0;
		let stale = 0;
		m.setOnStaleThrottle(() => { stale++; });
		const steps = 4 + rng.int(8);
		for (let j = 0; j < steps; j++) {
			const k = rng.int(5);
			if (k <= 1) {
				pos = Math.min(base.length, pos + 1 + rng.int(60));
				let cut = base.slice(0, pos);
				if (/[\ud800-\udbff]$/.test(cut)) cut = cut.slice(0, -1);
				m.setText(cut, { streaming: true });
				ops.push(["text", cut]);
				results.push(null);
			} else if (k === 2) {
				const dt = rng.pick([0, 10, 63, 64, 65, 200]);
				now += dt;
				ops.push(["tick", dt]);
				results.push(null);
			} else if (k === 3) {
				ops.push(["render", w]);
				results.push(m.render(w));
			} else {
				ops.push(["finish"]);
				m.setStreaming(false);
				results.push(null);
				streamingDone(ops, results, m, w);
				break;
			}
		}
		scen.push([ops, results, w, stale]);
	}
	md.__setMarkdownNowForTest(undefined);
	out("md_stream", scen);
	void ci;
}

function streamingDone(ops: unknown[], results: unknown[], m: any, w: number) {
	ops.push(["render", w]);
	results.push(m.render(w));
}

function ci(cfg: any) {
	return [cfg.theme, cfg.px, cfg.py, cfg.indent, cfg.dts ? { color: !!cfg.dts.color, bg: !!cfg.dts.bg, bold: !!cfg.dts.bold, italic: !!cfg.dts.italic, strike: !!cfg.dts.strike, underline: !!cfg.dts.underline } : null, cfg.hl, cfg.links, !!cfg.mermaid];
}
