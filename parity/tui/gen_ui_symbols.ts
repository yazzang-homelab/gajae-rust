// 원본 theme.ts의 기호 표(unicode/nerd/ascii)·언어 아이콘 맵·스피너 프레임을 Rust 소스로 뽑는다.
// 실행: cd /tmp/tuiref && HOME=/tmp/tuiref/home bun /root/tmp/gjc-native/parity/tui/gen_ui_symbols.ts
// 결과: gjcn/crates/gjc-ui/src/symbol_data.rs (손으로 옮기지 않고 원본 값에서 생성)
import { readFileSync, writeFileSync } from "node:fs";

const SRC = "/tmp/tuiref/ca/coding-agent/src/modes/theme/theme.ts";
const OUT = "/root/tmp/gjc-native/gjcn/crates/gjc-ui/src/symbol_data.rs";
const text = readFileSync(SRC, "utf8");
const m = await import(SRC);

const start = text.indexOf("const UNICODE_SYMBOLS");
const end = text.indexOf("const NERD_SYMBOLS");
const keys = [...text.slice(start, end).matchAll(/^\t"([\w.]+)":/gm)].map(x => x[1]!);

const lstart = text.indexOf("const langMap");
const lend = text.indexOf("export class Theme");
const langs = [...text.slice(lstart, lend).matchAll(/^\t"?([\w+]+)"?: "(lang\.\w+)",/gm)].map(x => [x[1]!, x[2]!] as const);

function lit(s: string): string {
	let o = "";
	for (const ch of s) {
		const c = ch.codePointAt(0)!;
		if (ch === '"') o += '\\"';
		else if (ch === "\\") o += "\\\\";
		else if (c < 0x20 || c === 0x7f || (c >= 0xe000 && c <= 0xf8ff) || c >= 0xf0000 || c === 0xfe0f || c === 0x200d || (c >= 0x80 && c < 0xa0)) o += `\\u{${c.toString(16)}}`;
		else o += ch;
	}
	return `"${o}"`;
}

const presets = ["unicode", "nerd", "ascii"] as const;
const themes = Object.fromEntries(presets.map(p => [p, new m.Theme({}, {}, "truecolor", p, {})]));
let rs = "//! 자동 생성 파일: parity/tui/gen_ui_symbols.ts (원본 theme.ts의 기호 표). 직접 고치지 않는다.\n\n";
rs += `/// 기호 키 목록(원본 \`SymbolKey\` 선언 순서).\npub const SYMBOL_KEYS: [&str; ${keys.length}] = [\n`;
for (const k of keys) rs += `    ${lit(k)},\n`;
rs += "];\n\n";
for (const p of presets) {
	rs += `/// \`${p}\` 프리셋 기호 값(\`SYMBOL_KEYS\`와 같은 순서).\npub const ${p.toUpperCase()}_SYMBOLS: [&str; ${keys.length}] = [\n`;
	for (const k of keys) rs += `    ${lit(themes[p].symbol(k))},\n`;
	rs += "];\n\n";
}
rs += `/// 언어 이름 → 언어 아이콘 기호 키(원본 \`langMap\`).\npub const LANG_MAP: [(&str, &str); ${langs.length}] = [\n`;
for (const [a, b] of langs) rs += `    (${lit(a)}, ${lit(b)}),\n`;
rs += "];\n\n";
for (const p of presets) {
	for (const t of ["status", "activity"] as const) {
		const fr: string[] = themes[p].getSpinnerFrames(t);
		rs += `pub const SPINNER_${p.toUpperCase()}_${t.toUpperCase()}: [&str; ${fr.length}] = [${fr.map(lit).join(", ")}];\n`;
	}
}
writeFileSync(OUT, rs);
console.log("keys", keys.length, "lang", langs.length);


// ── 범주별 기호 접근자(원본 `get status()` 등) ──
const snake = (s: string) => s.replace(/[A-Z]/g, c => "_" + c.toLowerCase());
const pascal = (s: string) => s[0]!.toUpperCase() + s.slice(1);
let gs = "//! 자동 생성 파일: parity/tui/gen_ui_symbols.ts (원본 Theme의 범주별 기호 접근자). 직접 고치지 않는다.\n\nuse crate::theme::Theme;\n\n";
const groupRe = /get (\w+)\(\) \{\s*return \{([^}]*)\};/g;
for (const g of text.slice(text.indexOf("export class Theme")).matchAll(groupRe)) {
	const name = g[1]!;
	const fields = [...g[2]!.matchAll(/(\w+): this\.#symbols\["([\w.]+)"\]/g)].map(x => [x[1]!, x[2]!] as const);
	if (fields.length === 0) continue;
	const ty = `${pascal(name)}Symbols`;
	gs += `/// \`theme.${name}\` 범주의 기호.\n#[derive(Clone, Copy, Debug)]\npub struct ${ty}<'a> {\n`;
	for (const [f] of fields) gs += `    pub ${snake(f)}: &'a str,\n`;
	gs += `}\n\nimpl Theme {\n    pub fn ${snake(name)}(&self) -> ${ty}<'_> {\n        ${ty} {\n`;
	for (const [f, k] of fields) gs += `            ${snake(f)}: self.symbol(${lit(k)}),\n`;
	gs += `        }\n    }\n}\n\n`;
}
writeFileSync("/root/tmp/gjc-native/gjcn/crates/gjc-ui/src/symbol_groups.rs", gs);
console.log("groups", (gs.match(/pub struct/g) ?? []).length);

// ── 테마 색 키(THEME_COLOR_KEYS 순서) · ThemeColor/ThemeBg 열거 ──
const allKeys: string[] = [...m.THEME_COLOR_KEYS];
const fgKeys = allKeys.filter(k => m.isValidThemeColor(k));
const bgKeys = allKeys.filter(k => !m.isValidThemeColor(k));
let ks = "//! 자동 생성 파일: parity/tui/gen_ui_symbols.ts (원본 THEME_COLOR_KEYS·ThemeColor·ThemeBg). 직접 고치지 않는다.\n\n";
ks += `/// 테마 JSON의 색 키 전체(원본 \`THEME_COLOR_KEYS\` 순서, 배경 키 포함).\npub const THEME_COLOR_KEYS: [&str; ${allKeys.length}] = [\n${allKeys.map(k => `    "${k}",`).join("\n")}\n];\n\n`;
for (const [en, keys, doc] of [["ThemeColor", fgKeys, "전경색 키(원본 `ThemeColor`)"], ["ThemeBg", bgKeys, "배경색 키(원본 `ThemeBg`)"]] as const) {
	ks += `/// ${doc}.\n#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\npub enum ${en} {\n${keys.map(k => `    ${pascal(k)},`).join("\n")}\n}\n\n`;
	ks += `impl ${en} {\n    pub const ALL: [${en}; ${keys.length}] = [${keys.map(k => `${en}::${pascal(k)}`).join(", ")}];\n\n`;
	ks += `    pub fn as_str(self) -> &'static str {\n        match self {\n${keys.map(k => `            ${en}::${pascal(k)} => "${k}",`).join("\n")}\n        }\n    }\n\n`;
	ks += `    pub fn parse(s: &str) -> Option<Self> {\n        Self::ALL.iter().copied().find(|c| c.as_str() == s)\n    }\n\n    pub fn index(self) -> usize {\n        self as usize\n    }\n}\n\n`;
}
writeFileSync("/root/tmp/gjc-native/gjcn/crates/gjc-ui/src/theme_keys.rs", ks);
console.log("fg", fgKeys.length, "bg", bgKeys.length);
