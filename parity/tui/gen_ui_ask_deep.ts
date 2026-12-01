// ask 도구의 심화 면접(Target / Why now / Question 구획) 호출·결과 렌더 기대 출력(Rust 시험 gjc-ui/tests/tool_render_parity.rs ask_심화_면접).
// 실행(구역 이름 인자는 gen_fixtures.ts의 전체 실행을 막으려는 더미): cd /tmp/tuiref && FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_ui_ask_deep.ts ui_ask_deep
import { out, REF } from "./gen_fixtures.ts";
import { setup } from "./gen_ui_convo.ts";
import { sweep } from "./gen_ui_tools.ts";

const text = (t: string) => [{ type: "text", text: t }];
const opts = (...l: string[]) => l.map(label => ({ label }));

const R_COMP = "Round 3 | Component: api | Targeting: 인증 방식 | Why now: 가장 큰 공백 | Ambiguity: 35%\n어떤 **로그인** 방식을 쓸까요?\n\n- 보조 줄";
const R_TARGET = "Round 2 | Targeting: auth | Why now: gap | Ambiguity: 41.5\nWhich login?";
const R_MODE = "Round 4 | Contrarian | Ambiguity: 12%\n반대로 생각하면?";
const TOPO = "Round 0 | Topology confirmation | Ambiguity: not scored yet\n저장소 하나로 읽었습니다.\n1. api: 요청을 처리\n2. ui: 화면을 그림\n이 구성이 맞나요?";
const TOPO_NOCOMP = "Round 0 | Topology confirmation | Ambiguity: not scored yet\n이 구성이 맞나요?";
const LEGACY = "Round 3 | whatever Ambiguity high\nbody";
const PLACEHOLDER = "Round 1 | Targeting: a | Why now: b | Ambiguity: 10%\nTODO";
const CRLF = "  Round 5 | Targeting: x | Why now: y | Ambiguity: 9%\r\n줄1\r\n줄2  ";

export async function run(): Promise<void> {
	const { use } = await setup();
	const { Settings } = await import(`${REF}/ca/coding-agent/src/config/settings.ts`);
	await Settings.init({ inMemory: true, cwd: "/tmp/tuiref/tmpd", agentDir: "/tmp/tuiref/home/.gjc/agent" });
	const ak = (await import(`${REF}/ca/coding-agent/src/tools/ask.ts`)).askToolRenderer;
	const qs = [R_COMP, R_TARGET, R_MODE, TOPO, TOPO_NOCOMP, LEGACY, PLACEHOLDER, CRLF];
	const cases: any[] = [];
	for (const q of qs) {
		cases.push({ args: { question: q, options: opts("예", "2) 이미 번호", "한글 `코드` 옵션") } });
		cases.push({ args: { question: q, multi: true } });
		cases.push({ result: { content: text("x"), details: { question: q, selectedOptions: ["1. 예", "**굵게**"] } } });
		cases.push({ result: { content: text("x"), details: { question: q, selectedOptions: [], customInput: "직접\n입력" } } });
		cases.push({ result: { content: text("x"), details: { question: q, selectedOptions: [], clarificationQuestion: "뭐라고?" } } });
		cases.push({ result: { content: text("x"), details: { question: q, selectedOptions: [] } } });
	}
	cases.push({ args: { questions: [{ id: "a", question: R_COMP, options: opts("x", "y"), multi: true }, { id: "b", question: "일반 질문", options: opts("p", "q") }, { id: "c", question: TOPO, options: opts("only") }] } });
	cases.push({ result: { content: text("x"), details: { results: [
		{ id: "a", question: R_COMP, options: ["x"], multi: false, selectedOptions: ["1. x", "y"] },
		{ id: "b", question: TOPO, options: [], multi: false, selectedOptions: [], customInput: "자유\n서술" },
		{ id: "c", question: R_TARGET, options: [], multi: false, selectedOptions: [], clarificationQuestion: "왜?" },
		{ id: "d", question: R_MODE, options: [], multi: false, selectedOptions: [] },
	] } } });
	out("ui_tools_ask_deep", await sweep("ask", ak, cases, use));
}

await run();
