import { REF, makeRng, out } from "./gen_fixtures.ts";

const E = "\x1b";

// 가짜 시계: setTimeout/Date.now를 가상 시간으로 바꿔 타이머가 결정적으로 돌게 한다.
let now = 0;
let nextId = 1;
const timers = new Map<number, { at: number; fn: () => void }>();
(globalThis as any).setTimeout = (fn: () => void, ms = 0) => {
	const id = nextId++;
	timers.set(id, { at: now + ms, fn });
	return id;
};
(globalThis as any).clearTimeout = (id: number) => { timers.delete(id); };
Date.now = () => now;
function advance(ms: number): void {
	const target = now + ms;
	for (;;) {
		let best: [number, { at: number; fn: () => void }] | undefined;
		for (const e of timers) if (!best || e[1].at < best[1].at || (e[1].at === best[1].at && e[0] < best[0])) best = e;
		if (!best || best[1].at > target) break;
		timers.delete(best[0]);
		now = Math.max(now, best[1].at);
		best[1].fn();
	}
	now = target;
}

type Step = ["s", string] | ["b", number[]] | ["t", number] | ["probe", number | null] | ["flush"] | ["clear"];

export async function run(): Promise<void> {
	const { StdinBuffer } = await import(`${REF}/tui/src/stdin-buffer.ts`);
	const rng = makeRng(0xbadc0de);

	const atoms = [
		"a", "b", "한", "😀", "é", " ", "\r", "\t", "\x7f", "\x03",
		`${E}[A`, `${E}[1;5C`, `${E}OA`, `${E}[3~`, `${E}[15~`, `${E}[200~`, `${E}[201~`, `${E}`, `${E}${E}`, `${E}${E}${E}`, `${E}${E}[A`, `${E}a`, `${E}한`, `${E}😀`,
		`${E}[<0;10;5M`, `${E}[<35;20;5m`, `${E}[<0;1;1`, `${E}[<`, `${E}[<12`, `${E}[<1;2;`, `${E}[<64;3;4Mx`, `${E}[M abc`, `${E}[M`,
		`${E}]11;rgb:0000/0000/0000\x07`, `${E}]11;rgb:ffff/ffff/ffff${E}\\`, `${E}]0;title`, `${E}[?62;4c`, `${E}[?1;2c`, `${E}[?u`, `${E}[?997;1n`, `${E}P>|kitty(0.1)${E}\\`, `${E}P>|`, `${E}_Gi=1;OK${E}\\`, `${E}_G`,
		`${E}[97u`, `${E}[97;1u`, `${E}[97;5u`, `${E}[97:65u`, `${E}[12593u`, `${E}[8;5u`, `${E}[27u`, `${E}[97;1:3u`, `${E}[27;5;97~`,
		"hello", "paste body\nline2", `${E}[200~pasted ${E}[201~`, `${E}[200~multi\nline\ttext${E}[201~`, `${E}[200~한글😀${E}[201~after`,
	];

	const scenarios: { steps: Step[]; events: unknown[] }[] = [];
	for (let n = 0; n < 1800; n++) {
		const parts = 1 + rng.int(5);
		let stream = "";
		for (let i = 0; i < parts; i++) stream += rng.pick(atoms);
		const mode = rng.int(4); // 0: 문자열 조각, 1: 바이트 조각, 2: 문자열 통째, 3: 혼합
		const steps: Step[] = [];
		if (rng.int(6) === 0) steps.push(["probe", rng.int(2) === 0 ? null : 50 + rng.int(300)]);
		const chars = Array.from(stream);
		const bytesAll = Buffer.from(stream, "utf8");
		if (mode === 2) steps.push(["s", stream]);
		else if (mode === 1 || (mode === 3 && rng.int(2) === 0)) {
			let i = 0;
			while (i < bytesAll.length) {
				const len = 1 + rng.int(Math.min(6, bytesAll.length - i));
				steps.push(["b", [...bytesAll.subarray(i, i + len)]]);
				i += len;
				const r = rng.int(8);
				if (r === 0) steps.push(["t", rng.int(30)]);
				else if (r === 1) steps.push(["t", rng.pick([1, 5, 10, 11, 50, 99, 100, 101, 160, 600])]);
			}
		} else {
			let i = 0;
			while (i < chars.length) {
				const len = 1 + rng.int(Math.min(5, chars.length - i));
				steps.push(["s", chars.slice(i, i + len).join("")]);
				i += len;
				const r = rng.int(8);
				if (r === 0) steps.push(["t", rng.int(30)]);
				else if (r === 1) steps.push(["t", rng.pick([1, 5, 10, 11, 50, 99, 100, 101, 160, 600])]);
			}
		}
		const tail = rng.int(5);
		if (tail === 0) steps.push(["t", 700]);
		else if (tail === 1) steps.push(["flush"]);
		else if (tail === 2) { steps.push(["t", 5]); steps.push(["clear"]); }
		else if (tail === 3) steps.push(["t", 11]);
		// 바이트 특수 사례: 단독 선행 바이트·이어짐·무효 바이트
		if (n % 40 === 0) steps.push(["b", [0xe2]], ["t", 20], ["b", [0x82]], ["b", [0xac]], ["b", [0xe2]], ["b", [0x41]], ["b", [0xc3]], ["b", [0xa9]], ["b", [0xff]], ["b", [0x80, 0x80]], ["b", [0xf0, 0x9f]], ["b", [0x98, 0x80]], ["b", [0xf0, 0x9f, 0x98]], ["t", 30]);

		// 원본 실행
		now = 0; timers.clear();
		const sb = new StdinBuffer({ timeout: 10 });
		const events: unknown[] = [];
		sb.on("data", (d: string) => events.push(["d", d]));
		sb.on("paste", (d: string) => events.push(["p", d]));
		const per: unknown[] = [];
		for (const st of steps) {
			if (st[0] === "s") sb.process(st[1]);
			else if (st[0] === "b") sb.process(Buffer.from(st[1]));
			else if (st[0] === "t") advance(st[1]);
			else if (st[0] === "probe") sb.noteProbeIssued(st[1] ?? undefined);
			else if (st[0] === "flush") { for (const q of sb.flush()) events.push(["f", q]); }
			else if (st[0] === "clear") sb.clear();
			per.push([events.length, sb.getBuffer()]);
		}
		advance(0);
		sb.destroy();
		scenarios.push({ steps, events: [events, per] });
	}
	out("stdin", scenarios);
}
