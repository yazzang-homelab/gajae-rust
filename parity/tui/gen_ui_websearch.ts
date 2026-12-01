// web_search 렌더러(원본 web/search/render.ts)의 기대 출력(Rust 시험 gjc-ui/tests/tool_render_parity.rs `web_search_렌더러가_일치한다`).
// 실행: cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_websearch
import { out, REF } from "./gen_fixtures.ts";
import { setup } from "./gen_ui_convo.ts";
import { sweep } from "./gen_ui_tools.ts";

const T = `${REF}/ca/coding-agent/src`;
const text = (t: string) => [{ type: "text", text: t }];

export async function run(): Promise<void> {
	const { use } = await setup();
	const { Settings } = await import(`${REF}/ca/coding-agent/src/config/settings.ts`);
	await Settings.init({ inMemory: true, cwd: "/tmp/tuiref/tmpd", agentDir: "/tmp/tuiref/home/.gjc/agent" });
	const ws = (await import(`${T}/web/search/render.ts`)).webSearchToolRenderer;

	const src = (i: number, extra: object = {}) => ({
		title: i % 3 === 2 ? "" : `제목 ${i} ${"긴".repeat(i === 1 ? 70 : 0)}`,
		url: i % 4 === 3 ? "" : `https://www.example${i}.com/경로/${i}?q=1`,
		snippet: i % 2 ? `첫 줄 스니펫 ${i}\n\n둘째 줄 ${"s".repeat(140)}\n셋째 줄` : undefined,
		ageSeconds: [undefined, 30, 4000, 90000, 700000, 5000000][i % 6],
		publishedDate: i % 6 === 0 ? "2026-01-02" : undefined,
		author: i % 5 === 1 ? `  저자 ${"a".repeat(50)} ` : undefined,
		...extra,
	});
	const sources = (n: number) => Array.from({ length: n }, (_, i) => src(i));
	const resp = (o: object = {}) => ({ provider: "brave", answer: "답 첫 줄\n\n  둘째 줄  \n셋째\n넷째 줄\n다섯째", sources: sources(3), ...o });
	const longAnswer = Array.from({ length: 20 }, (_, i) => `답 ${i} ${"w".repeat(i === 2 ? 150 : 10)}`).join("\n");

	const rows: unknown[] = [];
	rows.push(...await sweep("web_search", ws, [
		{ args: { query: "  한글 질의\t탭 " } },
		{ args: { query: "x".repeat(200) } },
		{ args: {} },
		{ result: { content: text("x"), details: { response: { provider: "brave", sources: [] }, error: "All web search providers failed" } } },
		{ result: { content: text("줄1\n\n줄2\n줄3\n줄4\n줄5\n줄6\n줄7\n" + "긴".repeat(80)) } },
		{ result: { content: text("줄1\n줄2\n줄3\n줄4\n줄5\n줄6\n줄7\n줄8") }, opts: { expanded: true } },
		{ result: { content: text("한 줄") } },
		{ result: { content: [] } },
		{ result: { content: text("모델 글"), details: { response: resp() } }, args: { query: "검색어" } },
		{ result: { content: text("모델 글"), details: { response: resp() } }, args: { query: "검색어" }, opts: { expanded: true } },
		{ result: { content: text("원문 답\n둘째"), details: { response: resp({ answer: "   ", sources: [] }) } } },
		{ result: { content: text(""), details: { response: resp({ answer: undefined, sources: [] }) } } },
		{ result: { content: text(""), details: { response: resp({ sources: sources(11) }) } }, args: { query: "많은 출처" } },
		{ result: { content: text(""), details: { response: resp({ sources: sources(11) }) } }, args: { query: "많은 출처" }, opts: { expanded: true } },
		{
			result: {
				content: text(""),
				details: {
					response: resp({
						provider: "anthropic",
						authMode: "oauth",
						model: "claude-x",
						citations: [{ url: "u", title: "t" }, { url: "u2", title: "t2" }],
						usage: { inputTokens: 10, outputTokens: 20, totalTokens: 30, searchRequests: 2, xSearchRequests: 1, imageSearchRequests: 0, imageUnderstandingRequests: 3, videoUnderstandingRequests: 4 },
						requestId: "req_" + "r".repeat(60),
						searchQueries: ["첫 질의 " + "q".repeat(100), "둘째", "셋째"],
					}),
					warning: "Brave failed: 429 " + "w".repeat(150),
				},
			},
		},
		{ result: { content: text(""), details: { response: resp({ provider: "codex", authMode: "api_key", usage: { totalTokens: 5 }, searchQueries: ["하나"] }) } } },
		{ result: { content: text(""), details: { response: resp({ provider: "xai", authMode: "bearer", usage: {} }) } } },
		{ result: { content: text(""), details: { response: resp({ provider: "none", sources: [] }) } } },
		{ result: { content: text(""), details: { response: resp({ provider: "custom-thing" }) } } },
		{ result: { content: text(""), details: { response: resp({ answer: longAnswer }) } }, args: { query: "긴 답" } },
		{ result: { content: text(""), details: { response: resp({ answer: longAnswer }) } }, args: { query: "긴 답" }, opts: { expanded: true } },
		// `gjc q`가 넘기는 인자: 긴 답 허용·접힘이면 6줄.
		{ result: { content: text(""), details: { response: resp({ answer: longAnswer }) } }, args: { query: "q 명령", allowLongAnswer: true, maxAnswerLines: 6 } },
		{ result: { content: text(""), details: { response: resp({ answer: longAnswer }) } }, args: { query: "q 명령", allowLongAnswer: true }, opts: { expanded: true } },
		{ result: { content: text(""), details: { response: resp({ sources: [], searchQueries: ["질의만"] }) } } },
	], use));
	out("ui_websearch", rows);
}
