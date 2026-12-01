#!/usr/bin/env bun
/**
 * 브리지 교체 시험: 한 구현으로 폰을 페어링하고 tmux 창에 세션을 연 뒤, 그 브리지를 끄고 다른 구현을 같은 상태 디렉터리·포트로
 * 띄운다. 폰은 다시 페어링하지 않고 붙어 같은 세션을 이어 쓴다.
 *
 * 사용법: bun parity/mobile_takeover.ts <orig-rust|rust-orig> <원본 gjc 바이너리> <준비된 HOME>
 *   orig-rust: 원본 → Rust(옮겨 가기), rust-orig: Rust → 원본(되돌리기).
 * 결과: 사례마다 PASS/FAIL 한 줄, parity/out/mobile-takeover-<방향>.json. 실패가 있으면 종료 코드 1.
 * 실제 gjc + 모의 프로바이더 + 원본의 시험 클라이언트다. 실제 폰 앱으로 한 검증이 아니다.
 */
import fs from "node:fs";
import path from "node:path";

const [direction, gjc, seedHome] = Bun.argv.slice(2);
if (!["orig-rust", "rust-orig"].includes(direction ?? "") || !gjc || !seedHome) {
	console.error("사용법: bun parity/mobile_takeover.ts <orig-rust|rust-orig> <gjc 바이너리> <준비된 HOME>");
	process.exit(2);
}
const ROOT = path.dirname(import.meta.dir);
const SRC = process.env.GJCM_BRIDGE_SRC ?? "/root/gajae-mobile-deploy/bridge/src";
const { BridgeClient } = await import(path.join(SRC, "client.ts"));
const { parseOfferUrl } = await import(path.join(SRC, "offer.ts"));
const { generateKeyPair } = await import(path.join(SRC, "crypto.ts"));

const HOME = `/tmp/gm-takeover-${direction}`;
const WORK = `${HOME}/work`;
const AGENT = `${HOME}/agent`;
const TMUX_SESSION = `gm-takeover-${direction}`;
const MOCK_PORT = direction === "orig-rust" ? 18806 : 18808;
const PORT = MOCK_PORT + 1;
const COMMANDS: Record<string, string[]> = {
	rust: [`${ROOT}/gjcn/target/release/gjc-mobile`],
	orig: [process.execPath, path.join(SRC, "cli.ts")],
};
const [first, second] = direction!.split("-") as [string, string];
const ENV = { ...process.env, HOME, GJC_CODING_AGENT_DIR: AGENT, GJC_NOTIFY: "off", GJCM_HOME: `${HOME}/gjcm`, GJCM_HOST_NAME: "takeover-host" };
const TURN_END = "x_gjcm_turn_end";
const endpoint = `ws://127.0.0.1:${PORT}/ws`;

type Event = { ev: string; p: any };
const results: { name: string; ok: boolean; detail?: string }[] = [];
function check(name: string, ok: unknown, detail = ""): void {
	results.push({ name, ok: Boolean(ok), ...(ok ? {} : { detail }) });
	console.log(`${ok ? "PASS" : "FAIL"} ${name}${!ok && detail ? ` — ${detail}` : ""}`);
}
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
const sh = (args: string[]) => Bun.spawnSync(args, { env: ENV, stdout: "pipe", stderr: "pipe" });
const stopBroker = () => Bun.spawnSync(["pkill", "-f", `sdk broker-internal --agent-dir ${AGENT}`]);
const killTmux = () => Bun.spawnSync(["tmux", "kill-session", "-t", `=${TMUX_SESSION}`], { stderr: "ignore" });
const panes = () => sh(["tmux", "list-panes", "-s", "-t", `=${TMUX_SESSION}`, "-F", "#{@gjcm_session} #{pane_pid}"]).stdout.toString().trim();

stopBroker();
killTmux();
fs.rmSync(HOME, { recursive: true, force: true });
fs.cpSync(seedHome, HOME, { recursive: true, verbatimSymlinks: true });
fs.rmSync(`${AGENT}/sessions`, { recursive: true, force: true });
fs.mkdirSync(WORK, { recursive: true });
const models = `${AGENT}/models.yml`;
fs.writeFileSync(models, fs.readFileSync(models, "utf8").replace(/127\.0\.0\.1:\d+/g, `127.0.0.1:${MOCK_PORT}`));
fs.appendFileSync(`${AGENT}/config.yml`, "\nmodelRoles:\n  default: mock/m\n");
const mock = Bun.spawn(["python3", `${ROOT}/bench/discord_ask_mock.py`, String(MOCK_PORT), `${HOME}/mock.jsonl`], { stdout: "ignore", stderr: "ignore" });

async function serve(which: string) {
	const log = fs.openSync(`${HOME}/bridge-${which}.log`, "w");
	const launch = `env HOME=${HOME} GJC_NOTIFY=off ${gjc} --mode=acp`;
	const proc = Bun.spawn([...COMMANDS[which]!, "serve", "--host", "127.0.0.1", "--port", String(PORT), "--cwd", WORK, "--gjc", launch, "--tmux-session", TMUX_SESSION], {
		env: ENV,
		stdout: log,
		stderr: log,
	});
	for (let i = 0; i < 100; i++) {
		const up = await fetch(`http://127.0.0.1:${PORT}/health`)
			.then(r => r.ok)
			.catch(() => false);
		if (up) return proc;
		await sleep(100);
	}
	throw new Error(`${which} 브리지가 뜨지 않았습니다`);
}

/** 승인 카드에 허락하며 bash 한 번을 돌리는 턴. 끝난 턴의 글을 돌려준다. */
async function approvedTurn(client: any, sid: string, word: string): Promise<{ asked: boolean; stop: string; text: string }> {
	const from = client.events.length;
	const later = (match: (e: Event) => boolean) => (e: Event) => client.events.indexOf(e) >= from && match(e);
	const turnEnd = later((e: Event) => e.ev === "session.update" && e.p.sessionId === sid && e.p.update.sessionUpdate === TURN_END);
	await client.request("session.prompt", { sessionId: sid, prompt: [{ type: "text", text: `실행: echo ${word}` }] });
	const got = await Promise.race([client.waitFor(later((e: Event) => e.ev === "permission.request" && e.p.sessionId === sid), 60_000), client.waitFor(turnEnd, 60_000)]);
	const asked = got.ev === "permission.request";
	if (asked) await client.request("permission.respond", { requestId: got.p.requestId, optionId: got.p.options.find((o: any) => o.kind === "allow_once").optionId });
	const end = await client.waitFor(turnEnd, 60_000);
	const text = client.events
		.slice(from)
		.filter((e: Event) => e.ev === "session.update" && e.p.update.sessionUpdate === "agent_message_chunk")
		.map((e: Event) => e.p.update.content?.text ?? "")
		.join("");
	return { asked, stop: end.p.update.stopReason, text };
}

let crashed: unknown;
let running: ReturnType<typeof Bun.spawn> | undefined;
try {
	running = await serve(first);
	const paired = sh([...COMMANDS[first]!, "pair", "--port", String(PORT), "--endpoint", endpoint]);
	const offer = parseOfferUrl(paired.stdout.toString().split("\n").find(line => line.startsWith("gjcm://"))!);
	const identity = BridgeClient.identityFromOffer(offer, generateKeyPair());
	const phone = await BridgeClient.connect(endpoint, identity, { pairing: { id: offer.pairingId, secret: offer.secret }, name: "takeover-phone" });
	const sid: string = (await phone.request("session.new", { cwd: WORK })).sessionId;
	const before = await approvedTurn(phone, sid, "교체전");
	check(`${first}: 승인 카드에 허락한 턴이 끝난다`, before.asked && before.stop === "end_turn" && before.text.includes("교체전"), JSON.stringify(before));
	const windowBefore = panes();
	check(`${first}: 세션이 tmux 창에 있다`, windowBefore.includes(sid), windowBefore);

	// 브리지를 끄고 다른 구현을 같은 상태 디렉터리·포트로 띄운다.
	running.kill("SIGTERM");
	const code = await Promise.race([running.exited, sleep(5000).then(() => "timeout")]);
	const closed = await Promise.race([phone.closed, sleep(5000).then(() => undefined)]);
	check(`${first}: SIGTERM에 0으로 끝나고 폰 연결이 닫힌다`, code === 0 && closed, `${code} ${JSON.stringify(closed)}`);
	check("브리지가 꺼져도 tmux 창(gjc)은 그대로다", panes() === windowBefore, panes());
	running = await serve(second);
	const health = await fetch(`http://127.0.0.1:${PORT}/health`).then(r => r.json());
	check(`${second}: 같은 호스트 id로 뜬다`, health.hostId === offer.hostId, JSON.stringify(health));

	const back = await BridgeClient.connect(endpoint, identity).catch((error: any) => error);
	check(`${second}: 폰이 다시 페어링하지 않고 붙는다`, typeof back.request === "function", String(back?.code ?? back));
	if (typeof back.request === "function") {
		const listed = await back.request("session.list", { cwd: WORK });
		const row = listed.sessions.find((s: any) => s.sessionId === sid);
		check(`${second}: session.list에 그 세션이 있다`, row, JSON.stringify(listed).slice(0, 300));
		const opened = await back.request("session.open", { sessionId: sid, afterSeq: 9999 });
		const replayed = JSON.stringify(opened.updates);
		check(`${second}: session.open이 대화를 처음부터 다시 준다`, opened.reset === true && replayed.includes("교체전"), JSON.stringify({ reset: opened.reset, n: opened.updates.length, mode: opened.permissionMode }));
		check("창을 새로 열지 않는다(같은 gjc 프로세스)", panes() === windowBefore, panes());
		const after = await approvedTurn(back, sid, "교체후");
		check(`${second}: 승인 카드가 폰으로 오고 턴이 끝난다`, after.asked && after.stop === "end_turn" && after.text.includes("교체후"), JSON.stringify(after));
		back.close();
	}
} catch (error) {
	crashed = error;
	check("시험이 끝까지 돈다", false, String((error as Error)?.stack ?? error).slice(0, 600));
}
running?.kill("SIGTERM");
await Promise.race([running?.exited, sleep(5000)]);
mock.kill();
killTmux();
stopBroker();
const failed = results.filter(r => !r.ok).length;
fs.mkdirSync(`${ROOT}/parity/out`, { recursive: true });
fs.writeFileSync(`${ROOT}/parity/out/mobile-takeover-${direction}.json`, `${JSON.stringify({ direction, gjc, passed: results.length - failed, failed, results }, null, 2)}\n`);
console.log(`\n${direction}: ${results.length - failed}/${results.length} 통과`);
process.exit(failed || crashed ? 1 : 0);
