// 원본이 쓰는 marked(18.0.6)의 GFM 정규식을 Rust(fancy-regex) 문법으로 바꿔 `gjc-tui/src/marked/rules_gen.rs`를 만든다.
// JS 정규식과 Rust 정규식의 의미 차이를 번역기가 메운다: \s \w \d \b 는 JS(ASCII 단어·JS 공백 목록)대로 풀어 쓰고,
// `.`는 \n \r \u2028 \u2029 를 뺀다. 문자 집합 안의 -, [, &, ~, ^ 는 이스케이프한다.
// 실행: cd /tmp/tuiref && HOME=/tmp/tuiref/home bun /root/tmp/gjc-native/parity/tui/gen_marked_rules.ts
import { writeFileSync } from "node:fs";
// 원본 복사본(/tmp/tuiref)이 쓰는 marked를 정확히 지목한다(상위 디렉터리의 다른 판을 집지 않도록).
const { Lexer } = await import("/tmp/tuiref/node_modules/marked/lib/marked.esm.js");

const WS = "\\t\\n\\x0b\\x0c\\r \\x{a0}\\x{1680}\\x{2000}-\\x{200a}\\x{2028}\\x{2029}\\x{202f}\\x{205f}\\x{3000}\\x{feff}";
const WORD = "A-Za-z0-9_";
const META = new Set("\\.+*?()|[]{}^$#&-~".split(""));

function atomEscape(src: string, i: number): { out: string; next: number; range?: string } {
	// src[i] === "\\"
	const c = src[i + 1]!;
	if (c === "p" || c === "P") {
		const end = src.indexOf("}", i);
		return { out: src.slice(i, end + 1), next: end + 1 };
	}
	if (c === "x") return { out: `\\x{${src.slice(i + 2, i + 4)}}`, next: i + 4 };
	if (c === "u") return { out: `\\x{${src.slice(i + 2, i + 6)}}`, next: i + 6 };
	if ("tnrvf".includes(c)) return { out: c === "v" ? "\\x0b" : c === "f" ? "\\x0c" : `\\${c}`, next: i + 2 };
	if (META.has(c)) return { out: `\\${c}`, next: i + 2 };
	return { out: c, next: i + 2 };
}

function translateClass(src: string, start: number): { out: string; next: number } {
	// src[start] === "["
	let i = start + 1;
	let neg = false;
	if (src[i] === "^") { neg = true; i++; }
	// [\s\S] 전체 집합
	if (src.startsWith("\\s\\S]", i) && !neg) return { out: "(?s:.)", next: i + 5 };
	const items: string[] = [];
	let prevAtom: string | null = null; // 범위 시작 후보(리터럴 한 글자 표기)
	const lit = (ch: string) => (META.has(ch) ? `\\${ch}` : ch);
	while (src[i] !== "]") {
		let atom: string;
		let isSet = false;
		if (src[i] === "\\") {
			const c = src[i + 1]!;
			if (c === "s") { atom = WS; isSet = true; i += 2; }
			else if (c === "w") { atom = WORD; isSet = true; i += 2; }
			else if (c === "d") { atom = "0-9"; isSet = true; i += 2; }
			else if (c === "S" || c === "W" || c === "D") throw new Error(`클래스 안 \\${c} 미지원: ${src}`);
			else { const r = atomEscape(src, i); atom = r.out; i = r.next; }
		} else {
			atom = lit(src[i]!);
			i++;
		}
		// 범위: atom - atom
		if (!isSet && src[i] === "-" && src[i + 1] !== "]") {
			i++;
			let hi: string;
			if (src[i] === "\\") { const r = atomEscape(src, i); hi = r.out; i = r.next; } else { hi = lit(src[i]!); i++; }
			items.push(`${atom}-${hi}`);
		} else {
			items.push(atom);
		}
		void prevAtom;
	}
	return { out: `[${neg ? "^" : ""}${items.join("")}]`, next: i + 1 };
}

export function translate(src: string, flags: string): string {
	let out = flags.includes("i") ? "(?i)" : "";
	let i = 0;
	while (i < src.length) {
		const c = src[i]!;
		if (c === "\\") {
			const n = src[i + 1]!;
			if (n === "s") { out += `[${WS}]`; i += 2; }
			else if (n === "S") { out += `[^${WS}]`; i += 2; }
			else if (n === "w") { out += `[${WORD}]`; i += 2; }
			else if (n === "W") { out += `[^${WORD}]`; i += 2; }
			else if (n === "d") { out += "[0-9]"; i += 2; }
			else if (n === "D") { out += "[^0-9]"; i += 2; }
			else if (n === "b") { out += `(?:(?<=[${WORD}])(?![${WORD}])|(?<![${WORD}])(?=[${WORD}]))`; i += 2; }
			else if (n === "B") { out += `(?:(?<=[${WORD}])(?=[${WORD}])|(?<![${WORD}])(?![${WORD}]))`; i += 2; }
			else if (n === "k") { const end = src.indexOf(">", i); out += src.slice(i, end + 1); i = end + 1; }
			else if (n >= "1" && n <= "9") { out += `\\${n}`; i += 2; }
			else { const r = atomEscape(src, i); out += r.out; i = r.next; }
		} else if (c === "[") {
			const r = translateClass(src, i);
			out += r.out;
			i = r.next;
		} else if (c === ".") {
			out += "[^\\n\\r\\x{2028}\\x{2029}]";
			i++;
		} else {
			out += c;
			i++;
		}
	}
	return out;
}

const rules = (Lexer as any).rules;
const lines: string[] = [
	"//! 자동 생성 파일 — 수정 금지. `parity/tui/gen_marked_rules.ts`가 원본이 쓰는 marked 18.0.6의 GFM 문법(정규식)을",
	"//! fancy-regex 문법으로 옮겨 쓴다(JS의 \\s \\w \\b . 의미를 그대로 풀어 쓴 형태).",
	"",
];
const emit = (prefix: string, table: Record<string, RegExp>) => {
	for (const [k, re] of Object.entries(table)) {
		if (prefix === "INLINE" && k === "del") continue; // 앱은 엄격한 취소선(strict_del)이나 delLDelim/delRDelim 쪽 규칙만 쓴다
		const name = `${prefix}_${k.replace(/^_/, "").replace(/([A-Z])/g, "_$1").toUpperCase()}`;
		const body = translate(re.source, re.flags);
		lines.push(`pub const ${name}: &str = r####"${body}"####;`);
	}
};
emit("BLOCK", rules.block.gfm);
emit("INLINE", rules.inline.gfm);
writeFileSync("/root/tmp/gjc-native/gjcn/crates/gjc-tui/src/marked/rules_gen.rs", lines.join("\n") + "\n");
console.log("marked_rules.rs 생성");
