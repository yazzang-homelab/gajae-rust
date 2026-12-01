// 원본 packages/tui의 함수·클래스에 같은 입력을 넣어 기대값 JSON을 만든다(Rust 시험 gjcn/crates/gjc-tui/tests가 읽는다).
// 준비: sh parity/tui/setup_ref.sh   (원본 복사본 + 의존 패키지 + 네이티브 애드온을 /tmp/tuiref에 잇는다)
// 실행: cd /tmp/tuiref && HOME=/tmp/tuiref/home bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts [구역 ...]
// 단 editor 구역은 HOME이 자동완성 대상 홈 트리여야 해서 환경이 다르다(gen_editor.ts 머리 주석의 실행 명령).
import { mkdirSync, writeFileSync } from "node:fs";

const REF = "/tmp/tuiref";
const OUT = "/root/tmp/gjc-native/parity/tui/fixtures";
mkdirSync(OUT, { recursive: true });

export function out(name: string, data: unknown): void {
	writeFileSync(`${OUT}/${name}.json`, JSON.stringify(data));
	console.log(`${name}: ${Array.isArray(data) ? data.length : "obj"}건`);
}

// 결정적 난수(xorshift32)
export function makeRng(seed: number) {
	let s = seed >>> 0 || 1;
	const next = () => {
		s ^= s << 13; s >>>= 0; s ^= s >>> 17; s ^= s << 5; s >>>= 0;
		return s / 0x100000000;
	};
	return { next, int: (n: number) => Math.floor(next() * n), pick: <T>(a: readonly T[]): T => a[Math.floor(next() * a.length)]! };
}

const E = "\x1b";
// 글 조각 모음: 한글·이모지·결합 문자·ANSI·하이퍼링크·탭 등
export const PIECES = [
	"hello", "world", " ", " ", " ", "a", "b", "foo-bar", "x_y", "long_unbroken_word_here", "12345", "일이삼", "한글", "가나다라마바사", "안녕하세요 세계",
	"漢字", "ひらがな", "カタカナ", "ＡＢＣ", "😀", "👍🏽", "👨‍👩‍👧‍👦", "🇰🇷", "🇺🇸🇯🇵", "1️⃣", "❤️", "★", "e\u0301", "a\u0308", "ก็", "\u0e33", "ㅎ", "ㅏ", "\u1112\u1161\u11ab", "한\u0301",
	"\t", "\u00a0", "\u200b", "\u200d", "\u3164", "…", "—", "é", "ñ", "\u0627\u0644", "ᄀ",
	`${E}[31m`, `${E}[0m`, `${E}[1m`, `${E}[4m`, `${E}[22m`, `${E}[38;5;208m`, `${E}[38;2;1;2;3m`, `${E}[48;2;10;20;30m`, `${E}[49m`, `${E}[7m`,
	`${E}]8;;https://example.com${E}\\`, `${E}]8;;${E}\\`, `${E}]8;id=1;http://a.b/c${E}\\`, `${E}]8;;https://x.y\x07`, `${E}]8;;\x07`, `${E}]0;title\x07`,
	"\n", "\n", "\r\n", "$x+y$", "(a)", "[b]", "https://example.com/a/b/c?d=e", "/usr/local/bin/tool",
];

export function randomText(rng: ReturnType<typeof makeRng>, maxPieces = 10): string {
	const n = 1 + rng.int(maxPieces);
	let s = "";
	for (let i = 0; i < n; i++) s += rng.pick(PIECES);
	return s;
}

export function textCorpus(seed: number, count: number): string[] {
	const rng = makeRng(seed);
	const fixed = ["", " ", "a", "abc", "한", "😀", "\t", "a\tb", "\n", "a\nb", "e\u0301", "😀😀😀", "한글한글한글", `${E}[31mred${E}[0m`, `${E}]8;;http://x${E}\\link${E}]8;;${E}\\`, "1️⃣", "🇰🇷", "\u3164", "\u0e33", "ก\u0e33"];
	const cases = [...fixed];
	while (cases.length < count) cases.push(randomText(rng));
	return cases;
}

const sections = process.argv.slice(2);
const want = (n: string) => sections.length === 0 || sections.includes(n);

if (want("utils")) await (await import("./gen_utils.ts")).run();
if (want("keys")) await (await import("./gen_keys.ts")).run();
if (want("stdin")) await (await import("./gen_stdin.ts")).run();
if (want("misc")) await (await import("./gen_misc.ts")).run();
if (want("render")) await (await import("./gen_render.ts")).run();
if (want("render_pinned")) await (await import("./gen_render_pinned.ts")).run();
if (want("components")) await (await import("./gen_components.ts")).run();
if (want("editor")) await (await import("./gen_editor.ts")).run();
// UI 층(gjc-ui): 기본 실행에서는 빼고 구역 이름을 지정할 때만 돈다. 실행 환경: FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent (setup_ref_ui.sh 필요)
for (const n of ["ui_theme", "ui_status", "ui_components", "ui_convo", "ui_tools", "ui_websearch", "ui_selectors", "ui_settings"]) if (sections.includes(n)) await (await import(`./gen_${n}.ts`)).run();
if (want("markdown")) await (await import("./gen_markdown.ts")).run();
if (want("md_widgets")) await (await import("./gen_md_widgets.ts")).run();
export { REF };
