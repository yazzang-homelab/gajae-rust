// bun:test의 `expect(약속).rejects`가 기다리는 동안 이벤트 루프를 돌려, 같은 읽기에 온 다음 프레임보다 뒤의 프레임이 먼저 전달되는지 본다.
// 사용법: python3 server.py 18941 &  그리고  PORT=18941 RUNS=300 MODE=rejects bun test rejects.test.ts  (MODE=await와 견준다)
// 결과: appclone/bench/mobile-test-flake.txt (bun 1.4.0: rejects는 "ACDB", await는 "ABCD")
import { expect, test } from "bun:test";

const port = Number(process.env.PORT), runs = Number(process.env.RUNS ?? 200), mode = process.env.MODE ?? "rejects";

test(`받은 순서 (${mode})`, async () => {
	const seen: Record<string, number> = {};
	for (let i = 0; i < runs; i++) {
		const ws = new WebSocket(`ws://127.0.0.1:${port}/`);
		ws.binaryType = "arraybuffer";
		await new Promise<void>(r => ws.addEventListener("open", () => r(), { once: true }));
		let got = "";
		const waiters: Array<{ resolve: () => void; reject: (e: Error) => void }> = [];
		ws.addEventListener("message", e => {
			const letter = Buffer.from(e.data as ArrayBuffer).toString()[0]!;
			got += letter;
			if (letter === "B") return; // 이벤트: 기다리는 요청이 없다
			const waiter = waiters.shift();
			if (letter === "A") waiter?.resolve();
			else waiter?.reject(new Error(letter));
		});
		const request = () =>
			new Promise<void>((resolve, reject) => {
				waiters.push({ resolve, reject });
				ws.send(new Uint8Array([1]));
			});
		await request(); // A
		if (mode === "rejects") {
			await expect(request()).rejects.toThrow("C");
			await expect(request()).rejects.toThrow("D");
		} else {
			await request().catch(() => {});
			await request().catch(() => {});
		}
		await Bun.sleep(3);
		ws.close();
		seen[got] = (seen[got] ?? 0) + 1;
	}
	console.log(`MODE=${mode} ${JSON.stringify(seen)}`);
}, 120000);
