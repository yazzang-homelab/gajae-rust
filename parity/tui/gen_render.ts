import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { PIECES, REF, makeRng, out } from "./gen_fixtures.ts";

// 장면 생성: 컴포넌트 줄 집합을 바꿔 가며 크기 변경·강제 재그리기·오버레이·정지/재시작을 섞는다.
const CURSOR = "\x1b_pi:c\x07";
const NOISE = ["\x1b[2K", "\x1b[J", "\x1b[K", "\x1b[12", "\x1b_AGJC_COPY:a:b:c\x1b\\"];
const SIMPLE = PIECES.filter(p => !p.includes("\n") && !p.includes("\r"));

export function makeLine(rng: ReturnType<typeof makeRng>, cols: number): string {
	const r = rng.int(10);
	if (r === 0) return "";
	if (r === 1) return "x".repeat(cols + 1 + rng.int(20)); // 폭 초과
	let s = "";
	const n = 1 + rng.int(6);
	for (let i = 0; i < n; i++) s += rng.pick(SIMPLE);
	if (rng.int(12) === 0) s += rng.pick(NOISE);
	if (rng.int(10) === 0) { const cps = Array.from(s); const k = rng.int(cps.length + 1); s = cps.slice(0, k).join("") + CURSOR + cps.slice(k).join(""); }
	return s;
}

export function mutate(rng: ReturnType<typeof makeRng>, cur: string[], cols: number): string[] {
	const next = [...cur];
	switch (rng.int(7)) {
		case 0: return Array.from({ length: rng.int(45) }, () => makeLine(rng, cols)); // 새로
		case 1: for (let i = 0, k = 1 + rng.int(8); i < k; i++) next.push(makeLine(rng, cols)); return next; // 덧붙임
		case 2: next.length = Math.max(0, next.length - (1 + rng.int(12))); return next; // 줄임
		case 3: for (let i = 0, k = 1 + rng.int(3); i < k && next.length; i++) next[rng.int(next.length)] = makeLine(rng, cols); return next; // 일부 수정
		case 4: next.splice(rng.int(next.length + 1), 0, makeLine(rng, cols)); return next; // 중간 삽입
		case 5: if (next.length) next.splice(rng.int(next.length), 1); return next; // 중간 삭제
		default: return next; // 변화 없음
	}
}

const ANCHORS = ["center", "top-left", "top-right", "bottom-left", "bottom-right", "top-center", "bottom-center", "left-center", "right-center"];
function overlayOptions(rng: ReturnType<typeof makeRng>): Record<string, unknown> | null {
	if (rng.int(4) === 0) return null;
	const o: Record<string, unknown> = {};
	if (rng.int(2)) o.width = rng.int(2) ? 10 + rng.int(40) : `${10 + rng.int(80)}%`;
	if (rng.int(3) === 0) o.minWidth = 5 + rng.int(20);
	if (rng.int(3) === 0) o.maxHeight = rng.int(2) ? 1 + rng.int(8) : `${10 + rng.int(60)}%`;
	if (rng.int(2)) o.anchor = rng.pick(ANCHORS);
	if (rng.int(4) === 0) o.offsetX = rng.int(11) - 5;
	if (rng.int(4) === 0) o.offsetY = rng.int(11) - 5;
	if (rng.int(5) === 0) o.row = rng.int(2) ? rng.int(20) : `${rng.int(101)}%`;
	if (rng.int(5) === 0) o.col = rng.int(2) ? rng.int(60) : `${rng.int(101)}%`;
	if (rng.int(4) === 0) o.margin = rng.int(2) ? rng.int(4) : { top: rng.int(3), left: rng.int(5), right: rng.int(3), bottom: rng.int(3) };
	return o;
}

function makeScenario(seed: number) {
	const rng = makeRng(seed);
	const cols = rng.pick([20, 30, 40, 80]);
	const rows = rng.pick([4, 6, 8, 12, 24]);
	let c = cols, r = rows;
	let cur: string[] = [];
	const steps: unknown[][] = [["start"]];
	let overlayId = 0;
	const live: number[] = [];
	let running = true;
	const n = 8 + rng.int(14);
	for (let i = 0; i < n; i++) {
		const k = rng.int(100);
		if (!running) { steps.push(["start"]); running = true; continue; }
		if (k < 55) { cur = mutate(rng, cur, c); steps.push(["set", cur]); }
		else if (k < 63) { c = rng.pick([20, 30, 40, 60, 80, 100]); steps.push(["resize", c, r]); }
		else if (k < 70) { r = rng.pick([4, 6, 8, 12, 24, 30]); steps.push(["resize", c, r]); }
		else if (k < 75) steps.push(["resize", (c = rng.pick([20, 40, 80])), (r = rng.pick([6, 12, 24]))]);
		else if (k < 80) steps.push(["force"]);
		else if (k < 86) {
			const id = ++overlayId; live.push(id);
			steps.push(["show", id, overlayOptions(rng), Array.from({ length: 1 + rng.int(6) }, () => makeLine(rng, 30))]);
		} else if (k < 90 && live.length) steps.push(["hide", live.splice(rng.int(live.length), 1)[0]]);
		else if (k < 92 && live.length) steps.push(["hidden", rng.pick(live), rng.int(2) === 1]);
		else if (k < 94) steps.push(["clear_on_shrink", rng.int(2) === 1]);
		else if (k < 97) { steps.push(["suspend"]); running = false; }
		else { cur = mutate(rng, cur, c); steps.push(["set", cur]); }
	}
	return { cols, rows, steps };
}

export async function run(): Promise<void> {
	const scenarios = Array.from({ length: 120 }, (_, i) => makeScenario(0x5eed + i * 7919));
	writeFileSync("/tmp/render_scenarios.json", JSON.stringify(scenarios));
	const base = { HOME: `${REF}/home`, PATH: process.env.PATH ?? "" };
	const modes: Array<[string, Record<string, string>]> = [
		["plain", { ...base, TERM: "xterm-256color" }],
		["tmux", { ...base, TERM: "screen-256color", TMUX: "/tmp/tmux-0/default,1,0" }],
	];
	for (const [mode, env] of modes) {
		const dest = `/tmp/render_out_${mode}.json`;
		execFileSync("bun", [`/root/tmp/gjc-native/parity/tui/gen_render_worker.ts`, mode, "/tmp/render_scenarios.json", dest], { cwd: REF, env, stdio: "inherit" });
		const outs: string[][] = JSON.parse(await Bun.file(dest).text());
		out(`render_${mode}`, scenarios.map((s, i) => ({ ...s, out: outs[i] })));
	}
}
