// 재구현의 eval JS 보조 프로세스 진입점. 원본 `eval/js/worker-entry.ts`(워커 스레드 + MessagePort) 대신 표준 입출력의 줄 단위 JSON(NDJSON)으로
// 호스트와 말한다. 워커 본체(`WorkerCore`)·런타임·도우미는 원본 그대로다.
import { WorkerCore } from "./worker-core";
import type { Transport, WorkerInbound, WorkerOutbound } from "./worker-protocol";

// 프로토콜 출력용 쓰기 함수는 사용자 셀이 닿기 전에 묶어 둔다.
const writeOut = process.stdout.write.bind(process.stdout);
// 사용자 코드의 `process.stdout.write`가 프로토콜을 깨뜨리지 않게 버린다(원본 워커에서는 호스트 터미널로 새어 나갈 뿐 도구 출력이 아니다).
process.stdout.write = (() => true) as typeof process.stdout.write;
process.stderr.write = (() => true) as typeof process.stderr.write;

const pendingDiff = new Map<string, (value: unknown) => void>();
let diffSeq = 0;
(globalThis as Record<string, unknown>).__gjc_host_diff__ = (a: string, b: string, context?: number): Promise<unknown> => {
	const id = `d${++diffSeq}`;
	return new Promise(resolve => {
		pendingDiff.set(id, resolve);
		writeOut(`${JSON.stringify({ type: "host-diff", id, a, b, context })}\n`);
	});
};

const handlers = new Set<(msg: WorkerInbound) => void>();
const transport: Transport = {
	send: (msg: WorkerOutbound) => {
		writeOut(`${JSON.stringify(msg)}\n`);
	},
	onMessage: handler => {
		handlers.add(handler);
		return () => handlers.delete(handler);
	},
	close: () => {
		setTimeout(() => process.exit(0), 0);
	},
};

new WorkerCore(transport);

let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk: string) => {
	buffer += chunk;
	for (;;) {
		const nl = buffer.indexOf("\n");
		if (nl < 0) return;
		const line = buffer.slice(0, nl);
		buffer = buffer.slice(nl + 1);
		if (!line.trim()) continue;
		const msg = JSON.parse(line) as WorkerInbound | { type: "host-diff-reply"; id: string; hunks: unknown };
		if (msg.type === "host-diff-reply") {
			pendingDiff.get(msg.id)?.(msg.hunks);
			pendingDiff.delete(msg.id);
			continue;
		}
		for (const handler of handlers) handler(msg);
	}
});
process.stdin.on("end", () => process.exit(0));
