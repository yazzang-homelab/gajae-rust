// 도구 결과 글 정리(원본 `sanitizeText`, packages/utils/src/sanitize-text.ts)의 기대값 픽스처를 만든다.
// 원본의 식을 그대로 옮겨 적고 Bun 내장 `Bun.stripANSI`·`toWellFormed`를 부른다(원본 소스를 import하지 않는다).
// 실행: bun parity/sanitize_fixture.gen.ts > gjcn/crates/gjc-core/tests/fixtures/sanitize-text.json
const CONTROL_RE = /[\x00-\x08\x0B-\x1F\x7F-\x9F]/g;
function sanitize(text: string): string {
	const wf = text.toWellFormed();
	const t = wf !== text ? wf.replaceAll("\ufffd", "") : text;
	CONTROL_RE.lastIndex = 0;
	if (CONTROL_RE.exec(t) === null) return t;
	const stripped = t.indexOf("\x1b") === -1 ? t : Bun.stripANSI(t);
	CONTROL_RE.lastIndex = 0;
	return stripped.replace(CONTROL_RE, "");
}
const E = "\x1b";
const fixed = [
	"plain", "a\r\nb", `a${E}[31mred${E}[0mb`, `a${E}[?25lb`, `a${E}]0;title\x07b`, `a${E}]8;;http://x${E}\\link${E}]8;;${E}\\b`,
	`a${E}b`, `a${E}\nb`, `a${E}한b`, `a${E}(Bb`, `a${E}[`, `a${E}`, `a${E}[31`, `a${E}]not-terminated`, `a${E}]0;t${E}b`,
	`a${E}P1$r0m${E}\\b`, `a\x9b31mb`, `a\x00b\x08c\x0bd\x0ce\x7ff\x85g\x9fh`, "tab\tkeep\nnl", `a${E}[31m\u{1f600}${E}[0m`, "a\u200eb\u202ec", "\ufffd 그대로",
];
const alphabet = [E, E, E, "[", "[", "]", "\\", "\x07", "\n", "\r", ";", "?", "0", "1", "m", "a", "P", "(", " ", "한", "\x9b", "\x9c", "\x18", "\x1a", "#", ":", "<", "~", "@", "\t", "\x7f", "X", "^", "_", "\u{1f600}", "!", "$", "-", "/", "9", "=", ">", "H", "`", "{", "\x90", "\x9d", "\x00"];
let seed = 0x9e3779b9;
const rnd = () => {
	seed ^= seed << 13; seed >>>= 0; seed ^= seed >>> 17; seed ^= seed << 5; seed >>>= 0;
	return seed / 0x100000000;
};
const cases: string[] = [...fixed];
for (let i = 0; i < 6000; i++) {
	const len = 1 + Math.floor(rnd() * 9);
	let s = "";
	for (let k = 0; k < len; k++) s += alphabet[Math.floor(rnd() * alphabet.length)];
	cases.push(s);
}
// `Bun.stripANSI`는 UTF-16 단위로 지워서 대리 문자 쌍의 앞쪽만 삼킬 수 있다(예: `ESC # 😀`).
// 그런 결과는 Rust 문자열로 나타낼 수 없어 픽스처에서 뺀다.
const rows = cases.map(s => [s, sanitize(s)]).filter(([, out]) => out.isWellFormed());
console.log(JSON.stringify(rows));
