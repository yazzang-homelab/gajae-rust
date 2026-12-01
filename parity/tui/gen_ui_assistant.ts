// 어시스턴트 메시지 컴포넌트 기대 출력(Rust 시험 gjc-ui/tests/convo_parity.rs 의 assistant 시험).
// 하위 생성기는 gen_fixtures.ts와 정적 순환 import를 만들면 교착하므로 문맥을 인자로 받는다.
import type { ConvoCtx } from "./gen_ui_convo.ts";

const REF = "/tmp/tuiref";

const C = `${REF}/ca/coding-agent/src/modes/components`;

const usage = (o = 0, i = 0, cr = 0, cw = 0) => ({ input: i, output: o, cacheRead: cr, cacheWrite: cw, totalTokens: i + o, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } });
const msg = (content: unknown[], stopReason = "stop", extra: Record<string, unknown> = {}) => ({ role: "assistant", content, api: "anthropic-messages", provider: "anthropic", model: "m1", usage: usage(), stopReason, timestamp: 0, ...extra });
const text = (t: string) => ({ type: "text", text: t });
const think = (t: string) => ({ type: "thinking", thinking: t });
const call = (name = "read") => ({ type: "toolCall", id: "c1", name, arguments: { path: "a.ts" } });
const MD = "# 제목\n\n본문 **굵게** `코드` 와 [링크](https://example.com).\n\n- 하나\n- 둘 😀\n\n```ts\nconst a: number = 1;\n```\n\n> 인용문\n\n긴 한글 문장이 폭을 넘어 줄바꿈 되는지 확인하기 위한 문장입니다 " + "word ".repeat(12);
const loop = (n: number) => `앞 문장 ${"again ".repeat(n)}뒷 문장`;
const IMG = { type: "image", data: "iVBORw0KGgo=", mimeType: "image/png" };
const JPG = { type: "image", data: "/9j/4AAQ", mimeType: "image/jpeg" };

export async function run({ out, setup, VARIANTS, WIDTHS }: ConvoCtx): Promise<void> {
	const { use } = await setup();
	const { Settings, settings } = await import(`${REF}/ca/coding-agent/src/config/settings.ts`);
	await Settings.init({ inMemory: true, cwd: "/tmp/tuiref/tmpd", agentDir: "/tmp/tuiref/home/.gjc/agent" });
	const md = await import(`${REF}/tui/src/components/markdown.ts`);
	const am = await import(`${C}/assistant-message.ts`);

	type Op = unknown[];
	const scenarios: [string, boolean, Op[]][] = [
		["빈 메시지", false, [["update", msg([]), false]]],
		["본문", false, [["update", msg([text("안녕하세요")]), false]]],
		["마크다운", false, [["update", msg([text(MD)]), false]]],
		["공백 본문", false, [["update", msg([text("   \n ")]), false]]],
		["생각+본문", false, [["update", msg([think("생각 중 **굵게**\n\n둘째 단락"), text("답변입니다")]), false]]],
		["생각 숨김", true, [["update", msg([think("비밀 생각"), text("답변")]), false], ["hide", false], ["hide", true]]],
		["생각만", false, [["update", msg([think("생각만 있음")]), false]]],
		["생각 폭주", false, [["update", msg([think(loop(30))]), false], ["update", msg([think(loop(23))]), false], ["update", msg([think("A a A ".repeat(12))]), false]]],
		["도구 호출 뒤", false, [["update", msg([text("호출합니다"), call()], "toolUse"), false]]],
		["오류", false, [["update", msg([], "error", { errorMessage: "Rate limit exceeded" }), false]]],
		["오류 메시지 없음", false, [["update", msg([text("부분")], "error"), false]]],
		["오류+도구 호출", false, [["update", msg([call()], "error", { errorMessage: "x" }), false]]],
		["중단", false, [["update", msg([text("부분")], "aborted"), false]]],
		["중단 메시지", false, [["update", msg([], "aborted", { errorMessage: "사용자가 멈춤" }), false]]],
		["중단 기본문구", false, [["update", msg([], "aborted", { errorMessage: "Request was aborted" }), false]]],
		["조용한 중단", false, [["update", msg([text("부분")], "aborted", { errorMessage: "__gjc.silent_abort__" }), false]]],
		["중단+도구", false, [["update", msg([call()], "aborted"), false]]],
		["정지 사유 외 오류", false, [["update", msg([text("끝")], "stop", { errorMessage: "경고 메시지" }), false]]],
		["안전 중단 형식", false, [["update", msg([], "error", { errorMessage: "Refusal", errorKind: "provider_safety_stop" }), false]]],
		["안전 중단 예전 문구", false, [["update", msg([], "error", { errorMessage: "Refusal (policy): bad thing" }), false], ["update", msg([], "error", { errorMessage: "content flagged by safety filters" }), false], ["update", msg([], "error", { errorMessage: "refusal: x\ny" }), false]]],
		["안전 중단+도구", false, [["update", msg([call()], "error", { errorMessage: "Refusal", errorKind: "provider_safety_stop" }), false]]],
		["토큰 사용량", false, [["update", msg([text("답")]), false], ["tokenUsage", true], ["usage", usage(1500, 1200, 0, 300)], ["usage", usage(20, 5, 123456, 0)], ["usage", usage(1_234_567, 98_765_432, 2_000_000_000, 7)], ["tokenUsage", false]]],
		["스트리밍", false, (() => {
			const full = "# 진행\n\n첫 문단입니다.\n\n```ts\nlet x = 1;\nlet y = 2;\n```\n\n마지막 문단 한글 😀";
			const ops: Op[] = [];
			const cuts = [0, 3, 9, 20, 33, 47, full.length];
			for (const c of cuts) { ops.push(["update", msg([text(full.slice(0, c))]), true]); ops.push(["tick", 40]); }
			ops.push(["tick", 1000]);
			ops.push(["update", msg([text(full.slice(0, 20))]), true]); // 같은 폭 재그림에서 스로틀
			ops.push(["update", msg([text(full)]), false]);
			return ops;
		})()],
		["스트리밍 생각→본문", false, [
			["update", msg([think("추론")]), true], ["tick", 500],
			["update", msg([think("추론 계속 중")]), true], ["tick", 500],
			["update", msg([think("추론 계속 중 끝"), text("답")]), true], ["tick", 500],
			["update", msg([think("추론 계속 중 끝"), text("답변 일부")]), true], ["tick", 500],
			["update", msg([think("추론 계속 중 끝"), text("답변 일부 완성")]), false],
		]],
		["스트리밍 오류", false, [["update", msg([text("부분")], "stop"), true], ["update", msg([text("부분")], "error", { errorMessage: "연결 끊김" }), true], ["update", msg([text("부분")], "error", { errorMessage: "연결 끊김" }), false]]],
		["무효화", false, [["update", msg([text(MD)]), false], ["invalidate"], ["update", msg([text(MD + "\n추가")]), true], ["invalidate"]]],
		["도구 이미지", false, [["update", msg([text("본문"), call()], "toolUse"), false], ["img", "c1", [IMG, JPG]], ["img", "c2", [IMG]], ["img", "c1", []], ["img", "c2", [{ type: "image", data: "", mimeType: "image/png" }]]]],
	];

	const rows: unknown[] = [];
	let now = 1_000_000;
	md.__setMarkdownNowForTest(() => now);
	for (const v of VARIANTS) {
		await use(v);
		for (const [name, hide, ops] of scenarios) {
			now = 1_000_000;
			settings.override("display.showTokenUsage", false);
			const comp = new am.AssistantMessageComponent(undefined, hide);
			const steps: unknown[] = [];
			let mutations = 0;
			for (const op of ops) {
				const kind = op[0] as string;
				if (kind === "update") comp.updateContent(op[1], { streaming: op[2] });
				else if (kind === "hide") comp.setHideThinkingBlock(op[1]);
				else if (kind === "usage") { settings.override("display.showTokenUsage", true); comp.setUsageInfo(op[1]); }
				else if (kind === "tokenUsage") { settings.override("display.showTokenUsage", op[1]); comp.invalidate(); }
				else if (kind === "img") comp.setToolResultImages(op[1], op[2]);
				else if (kind === "invalidate") comp.invalidate();
				else if (kind === "tick") { now += op[1] as number; continue; }
				steps.push([op, WIDTHS.map(w => comp.render(w))]);
			}
			rows.push([v, name, hide, ops, steps, mutations]);
		}
	}
	md.__setMarkdownNowForTest(undefined);
	out("ui_convo_assistant", rows);
}
