import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { REF, makeRng, out } from "./gen_fixtures.ts";
import { makeLine, mutate } from "./gen_render.ts";

// 바닥 고정 컴포넌트 장면: [대화, 상태줄(고정), 입력창] 구성에서 입력창이 선택기처럼 커졌다 줄어드는 흐름과
// 대화 덧붙임·크기 변경·강제 재그리기·축소 재생(clearOnShrink)·정지/재시작을 섞는다.
const CURSOR = "\x1b_pi:c\x07";

function box(rng: ReturnType<typeof makeRng>, cols: number, count: number, cursor: boolean): string[] {
	const lines = Array.from({ length: count }, () => makeLine(rng, cols));
	if (cursor && count > 0) {
		const i = rng.int(count);
		lines[i] = lines[i]!.replace(CURSOR, "") + CURSOR;
	}
	return lines;
}

function makeScenario(seed: number) {
	const rng = makeRng(seed);
	let c = rng.pick([30, 40, 80]);
	let r = rng.pick([6, 8, 12, 24]);
	const cols = c, rows = r;
	let cur: string[] = [];
	const steps: unknown[][] = [["start"], ["set_status", box(rng, c, 1, false)], ["set_editor", box(rng, c, 3, true)]];
	let running = true;
	const n = 10 + rng.int(16);
	for (let i = 0; i < n; i++) {
		const k = rng.int(100);
		if (!running) { steps.push(["start"]); running = true; continue; }
		if (k < 30) { cur = mutate(rng, cur, c); steps.push(["set", cur]); }
		else if (k < 52) steps.push(["set_editor", box(rng, c, rng.int(2) ? 1 + rng.int(4) : 2 + rng.int(r + 6), rng.int(4) !== 0)]); // 선택기 크기 변화
		else if (k < 58) steps.push(["set_status", box(rng, c, rng.int(3), false)]);
		else if (k < 66) { c = rng.pick([20, 30, 40, 60, 80]); steps.push(["resize", c, r]); }
		else if (k < 74) { r = rng.pick([4, 6, 8, 12, 24, 30]); steps.push(["resize", c, r]); }
		else if (k < 82) steps.push(["force"]);
		else if (k < 88) steps.push(["clear_on_shrink", rng.int(2) === 1]);
		else if (k < 92) { steps.push(["suspend"]); running = false; }
		else { cur = [...cur, ...Array.from({ length: 1 + rng.int(5) }, () => makeLine(rng, c))]; steps.push(["set", cur]); }
	}
	return { cols, rows, pinned: true, steps };
}

export async function run(): Promise<void> {
	const scenarios = Array.from({ length: 160 }, (_, i) => makeScenario(0xb17 + i * 6007));
	writeFileSync("/tmp/render_pinned_scenarios.json", JSON.stringify(scenarios));
	const base = { HOME: `${REF}/home`, PATH: process.env.PATH ?? "" };
	const modes: Array<[string, Record<string, string>]> = [
		["plain", { ...base, TERM: "xterm-256color" }],
		["tmux", { ...base, TERM: "screen-256color", TMUX: "/tmp/tmux-0/default,1,0" }],
	];
	for (const [mode, env] of modes) {
		const dest = `/tmp/render_pinned_out_${mode}.json`;
		execFileSync("bun", [`/root/tmp/gjc-native/parity/tui/gen_render_worker.ts`, mode, "/tmp/render_pinned_scenarios.json", dest], { cwd: REF, env, stdio: "inherit" });
		const outs: string[][] = JSON.parse(await Bun.file(dest).text());
		out(`render_pinned_${mode}`, scenarios.map((s, i) => ({ ...s, out: outs[i] })));
	}
}
