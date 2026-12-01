#!/usr/bin/env bun
/**
 * gjc-mobile 종단 시험: 실제 gjc(`--mode=acp`) + 모의 프로바이더(bench/discord_ask_mock.py) + 원본의 시험 클라이언트.
 *
 * 사용법: bun parity/mobile_e2e.ts <rust|orig> <원본 gjc 바이너리> <준비된 HOME(온보딩을 마친 것)> [tmux]
 *   tmux를 붙이면 `--tmux-session gm-e2e-<rust|orig>`로 띄운다: 새 세션이 그 tmux 세션의 창(gjc TUI)으로 열리고
 *   브리지는 세션 CLI(`gjc sdk …`)로 그 창과 말한다. 실사용 배치(`--tmux-session gjcm`)와 같은 길이다.
 *   rust: gjcn/target/release/gjc-mobile, orig: 원본 브리지(bun <bridge>/src/cli.ts). 둘에 같은 사례를 돌려 견준다.
 *   환경 변수 GJCM_BRIDGE_SRC: 원본 브리지의 src 디렉터리(기본 /root/gajae-mobile-deploy/bridge/src). 읽기만 한다.
 * 결과: 사례마다 PASS/FAIL 한 줄, parity/out/mobile-e2e-<rust|orig>.json. 실패가 있으면 종료 코드 1.
 *
 * 앱 쪽은 원본 저장소의 client.ts(앱과 같은 규약의 시험용 클라이언트)다. 실제 폰 앱으로 한 검증이 아니다.
 */
import fs from "node:fs";
import path from "node:path";

const [mode, gjc, seedHome, variant] = Bun.argv.slice(2);
const TMUX = variant === "tmux";
if (!["rust", "orig"].includes(mode ?? "") || !gjc || !seedHome) {
	console.error("사용법: bun parity/mobile_e2e.ts <rust|orig> <gjc 바이너리> <준비된 HOME>");
	process.exit(2);
}
const ROOT = path.dirname(import.meta.dir);
const SRC = process.env.GJCM_BRIDGE_SRC ?? "/root/gajae-mobile-deploy/bridge/src";
const { BridgeClient } = await import(path.join(SRC, "client.ts"));
const { parseOfferUrl } = await import(path.join(SRC, "offer.ts"));
const { generateKeyPair } = await import(path.join(SRC, "crypto.ts"));

const LABEL = TMUX ? `${mode}-tmux` : mode;
// E2E_TAG(예: gjcn)를 주면 작업 폴더와 결과 파일 이름에 붙어 기존 정본을 덮어쓰지 않는다.
const TAG = process.env.E2E_TAG ? `${process.env.E2E_TAG}-` : "";
const HOME = `/tmp/gm-e2e-${TAG}${LABEL}`;
const TMUX_SESSION = `gm-e2e-${mode}`;
const WORK = `${HOME}/work`;
const AGENT = `${HOME}/agent`;
const MOCK_PORT = (mode === "rust" ? 18796 : 18798) + (TMUX ? 4 : 0);
const PORT = MOCK_PORT + 1;
const BRIDGE = mode === "rust" ? [`${ROOT}/gjcn/target/release/gjc-mobile`] : [process.execPath, path.join(SRC, "cli.ts")];
const ENV = { ...process.env, HOME, GJC_CODING_AGENT_DIR: AGENT, GJC_NOTIFY: "off", GJCM_HOME: `${HOME}/gjcm`, GJCM_HOST_NAME: "e2e-host" };
const TURN_END = "x_gjcm_turn_end";

type Event = { ev: string; p: any };
const results: { name: string; ok: boolean; detail?: string }[] = [];
const timings: Record<string, number> = {};
function check(name: string, ok: unknown, detail = ""): void {
	results.push({ name, ok: Boolean(ok), ...(ok ? {} : { detail }) });
	console.log(`${ok ? "PASS" : "FAIL"} ${name}${!ok && detail ? ` — ${detail}` : ""}`);
}
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
const sh = (args: string[]) => Bun.spawnSync(args, { env: ENV, stdout: "pipe", stderr: "pipe" });
/** 이 시험의 agent 폴더로 뜬 브로커만 끝낸다. */
const stopBroker = () => Bun.spawnSync(["pkill", "-f", `sdk broker-internal --agent-dir ${AGENT}`]);
const killTmux = () => Bun.spawnSync(["tmux", "kill-session", "-t", `=${TMUX_SESSION}`], { stderr: "ignore" });

// ── 준비 ──────────────────────────────────────────────────────────────────────
stopBroker();
if (TMUX) killTmux();
fs.rmSync(HOME, { recursive: true, force: true });
fs.cpSync(seedHome, HOME, { recursive: true, verbatimSymlinks: true });
fs.rmSync(`${AGENT}/sessions`, { recursive: true, force: true });
fs.rmSync(WORK, { recursive: true, force: true });
fs.mkdirSync(WORK, { recursive: true });
const models = `${AGENT}/models.yml`;
fs.writeFileSync(models, fs.readFileSync(models, "utf8").replace(/127\.0\.0\.1:\d+/g, `127.0.0.1:${MOCK_PORT}`));
// 기본 모델은 설정으로 준다: 브리지는 --gjc 명령 뒤에 `sdk session raw …`를 붙여 세션 CLI로도 쓰므로 명령에 `--model`을 두면 안 된다.
fs.appendFileSync(`${AGENT}/config.yml`, "\nmodelRoles:\n  default: mock/m\n");
const mock = Bun.spawn(["python3", `${ROOT}/bench/discord_ask_mock.py`, String(MOCK_PORT), `${HOME}/mock.jsonl`], { stdout: "ignore", stderr: "ignore" });
const bridgeLog = fs.openSync(`${HOME}/bridge.log`, "w");
const started = performance.now();
// tmux 창은 tmux 서버의 환경을 받으므로 HOME·알림 끔을 실행 명령에 넣는다(에이전트 디렉터리는 브리지가 창에 넘긴다).
const launch = TMUX ? `env HOME=${HOME} GJC_NOTIFY=off ${gjc} --mode=acp` : `${gjc} --mode=acp`;
const bridge = Bun.spawn([...BRIDGE, "serve", "--host", "127.0.0.1", "--port", String(PORT), "--cwd", WORK, "--gjc", launch, ...(TMUX ? ["--tmux-session", TMUX_SESSION] : [])], {
	env: ENV,
	stdout: bridgeLog,
	stderr: bridgeLog,
});
const endpoint = `ws://127.0.0.1:${PORT}/ws`;

async function rpc<T = any>(client: any, name: string, m: string, p?: unknown): Promise<T> {
	const at = performance.now();
	try {
		return await client.request(m, p);
	} finally {
		timings[name] = Math.round(performance.now() - at);
	}
}

async function main(): Promise<void> {
	// 문이 열릴 때까지.
	let health: any;
	for (let i = 0; i < 100 && !health; i++) {
		health = await fetch(`http://127.0.0.1:${PORT}/health`)
			.then(r => r.json())
			.catch(() => undefined);
		if (!health) await sleep(100);
	}
	timings.listening = Math.round(performance.now() - started);
	check("GET /health가 호스트 id를 준다", health?.ok === true && typeof health.hostId === "string", JSON.stringify(health));
	check("모르는 경로는 404, /ws의 일반 요청은 426", (await fetch(`http://127.0.0.1:${PORT}/nope`)).status === 404 && (await fetch(`http://127.0.0.1:${PORT}/ws`)).status === 426);

	// pair 명령의 링크를 원본 파서로 읽어 붙는다.
	const png = `${HOME}/pair.png`;
	const paired = sh([...BRIDGE, "pair", "--port", String(PORT), "--endpoint", endpoint, "--png", png]);
	const url = paired.stdout.toString().split("\n").find(line => line.startsWith("gjcm://"));
	check("pair가 링크와 PNG를 낸다", paired.exitCode === 0 && url && fs.statSync(png).size > 1000, paired.stderr.toString().slice(0, 200));
	const offer = parseOfferUrl(url!);
	check("링크의 호스트 id·이름·엔드포인트", offer.hostId === health.hostId && offer.name === "e2e-host" && offer.endpoints[0] === endpoint, JSON.stringify(offer));
	const identity = BridgeClient.identityFromOffer(offer, generateKeyPair());
	const client = await BridgeClient.connect(endpoint, identity, { pairing: { id: offer.pairingId, secret: offer.secret }, name: "e2e-phone" });
	const again = await BridgeClient.connect(endpoint, BridgeClient.identityFromOffer(offer, generateKeyPair()), { pairing: { id: offer.pairingId, secret: offer.secret } }).then(
		() => "accepted",
		(error: any) => error.code,
	);
	check("쓴 페어링 코드는 다시 못 쓴다", again === "pairing_invalid", String(again));

	const info = await rpc(client, "host.info", "host.info");
	check("host.info", info.hostName === "e2e-host" && info.defaultCwd === WORK && typeof info.bridgeVersion === "string" && info.agentInfo, JSON.stringify(info));
	const devices = sh([...BRIDGE, "devices"]).stdout.toString();
	check("devices에 폰이 보인다", devices.includes("e2e-phone") && devices.includes("lastSeen=20"), devices);

	const opened = await rpc(client, "session.new", "session.new", { cwd: WORK });
	const sid: string = opened.sessionId;
	check("session.new", typeof sid === "string" && opened.cwd === WORK && opened.reset === true && opened.permissionMode === "prompt", JSON.stringify(opened).slice(0, 300));
	if (TMUX) {
		const panes = sh(["tmux", "list-panes", "-s", "-t", `=${TMUX_SESSION}`, "-F", "#{@gjcm_session} #{pane_current_command}"]).stdout.toString();
		check("tmux: 세션이 표시가 달린 창으로 열린다", panes.includes(sid), panes);
	}
	const update = (kind: string) => (e: Event) => e.ev === "session.update" && e.p.sessionId === sid && e.p.update.sessionUpdate === kind;
	const after = (from: number, match: (e: Event) => boolean) => (e: Event) => client.events.indexOf(e) >= from && match(e);
	const textSince = (from: number) =>
		client.events
			.slice(from)
			.filter(update("agent_message_chunk"))
			.map((e: Event) => e.p.update.content?.text ?? "")
			.join("");

	// 한 턴.
	let from = client.events.length;
	let at = performance.now();
	const accepted = await rpc(client, "session.prompt", "session.prompt", { sessionId: sid, prompt: [{ type: "text", text: "안녕하세요" }] });
	const end = await client.waitFor(after(from, update(TURN_END)), 60_000);
	timings.turn = Math.round(performance.now() - at);
	check("턴: 받아들이고 글이 오고 end_turn으로 끝난다", accepted.accepted === true && end.p.update.stopReason === "end_turn" && end.p.update.turnId === accepted.turnId && textSince(from).length > 0, JSON.stringify(end.p.update));
	const isStatus = (running: boolean) => (e: Event) => e.ev === "session.status" && e.p.sessionId === sid && e.p.running === running;
	const working = client.events.findIndex(after(from, isStatus(true)));
	const rested = await client.waitFor(after(Math.max(working, from), isStatus(false)), 10_000).catch(() => undefined);
	check("턴 동안 session.status가 일하는 중→쉼을 알린다", working >= 0 && rested, `working=${working}`);
	const listed = await rpc(client, "session.list", "session.list", { cwd: WORK });
	check("session.list에 세션이 있다", listed.sessions.some((s: any) => s.sessionId === sid && s.cwd === WORK), JSON.stringify(listed).slice(0, 300));

	// 승인이 필요한 도구.
	from = client.events.length;
	await client.request("session.prompt", { sessionId: sid, prompt: [{ type: "text", text: "실행: echo gjcm-e2e-허락" }] });
	const asked = await Promise.race([
		client.waitFor(after(from, (e: Event) => e.ev === "permission.request" && e.p.sessionId === sid), 60_000),
		client.waitFor(after(from, update(TURN_END)), 60_000),
	]);
	check("prompt 모드: bash가 승인 카드를 낸다", asked.ev === "permission.request", JSON.stringify(asked.p).slice(0, 300));
	if (asked.ev === "permission.request") {
		const pending = await client.request("permission.list");
		check("permission.list에 그 카드가 있다", pending.requests.some((r: any) => r.requestId === asked.p.requestId));
		const allow = asked.p.options.find((o: any) => o.kind === "allow_once");
		const bad = await client.request("permission.respond", { requestId: asked.p.requestId, optionId: "없는-옵션" }).then(
			() => "accepted",
			(error: any) => error.code,
		);
		check("없는 옵션으로는 답할 수 없다", bad === -32602, String(bad));
		const answered = await rpc(client, "permission.respond", "permission.respond", { requestId: asked.p.requestId, optionId: allow.optionId });
		const resolved = await client.waitFor(after(from, (e: Event) => e.ev === "permission.resolved" && e.p.requestId === asked.p.requestId), 10_000);
		const toolEnd = await client.waitFor(after(from, (e: Event) => update("tool_call_update")(e) && e.p.update.status === "completed"), 60_000);
		const turnEnd = await client.waitFor(after(from, update(TURN_END)), 60_000);
		check("허락하면 도구가 돌고 턴이 끝난다", answered.ok === true && resolved && toolEnd && turnEnd.p.update.stopReason === "end_turn", JSON.stringify(turnEnd.p.update));
	}

	// SDK 통로.
	const context = await rpc(client, "sdk.query context.get", "sdk.query", { sessionId: sid, op: "context.get" });
	check("context.get은 시스템 프롬프트 대신 크기를 준다", context.items[0] && !("systemPrompt" in context.items[0]) && context.items[0].systemPromptChars > 1000, JSON.stringify(context).slice(0, 200));
	const refused = await client.request("sdk.control", { sessionId: sid, op: "permission.channel.set", input: { enabled: true } }).then(
		() => "accepted",
		(error: any) => error.code,
	);
	check("허용 목록에 없는 SDK 연산은 거절한다", refused === -32601, String(refused));
	const roles = await rpc(client, "model.roles", "model.roles");
	check("model.roles가 역할 다섯을 준다", roles.roles.length === 5 && roles.roles[0].id === "default", JSON.stringify(roles));
	const btw = await rpc(client, "turn.btw", "sdk.control", { sessionId: sid, op: "turn.btw", input: { question: "곁말입니다" } }).then(
		(r: any) => r,
		(error: any) => ({ error: `${error.code} ${error.message}` }),
	);
	check("turn.btw가 답 글을 준다", typeof btw.result?.replyText === "string" && btw.result.replyText.length > 0, JSON.stringify(btw).slice(0, 300));

	// 다시 붙기: 같은 기기가 페어링 없이 붙어 이어 받는다.
	const lastSeq = Math.max(...client.events.filter((e: Event) => e.ev === "session.update" && e.p.sessionId === sid).map((e: Event) => e.p.seq));
	const second = await BridgeClient.connect(endpoint, identity);
	const resumed = await rpc(second, "session.open afterSeq", "session.open", { sessionId: sid, afterSeq: lastSeq });
	check("이어 받기: 본 것까지 주면 새 업데이트가 없다", resumed.reset === false && resumed.updates.length === 0 && resumed.seq === lastSeq, JSON.stringify({ reset: resumed.reset, n: resumed.updates.length, seq: resumed.seq, lastSeq }));
	const whole = await rpc(second, "session.open 전체", "session.open", { sessionId: sid, afterSeq: 0 });
	check("처음부터 열면 버퍼 전체를 준다", whole.reset === true && whole.updates.length === lastSeq && whole.updates[0].seq === 1, JSON.stringify({ reset: whole.reset, n: whole.updates.length }));

	// 멈춤: allow 모드에서 오래 도는 도구를 멈춘다.
	const allowed = await rpc(client, "session.setPermissionMode", "session.setPermissionMode", { sessionId: sid, mode: "allow" });
	const modeSeen = await second.waitFor((e: Event) => e.ev === "session.update" && e.p.update.sessionUpdate === "x_gjcm_permission_mode" && e.p.update.mode === "allow", 10_000);
	check("승인 모드 전환이 두 연결에 간다", allowed.mode === "allow" && modeSeen);
	from = client.events.length;
	await client.request("session.prompt", { sessionId: sid, prompt: [{ type: "text", text: "실행: sleep 30" }] });
	await client.waitFor(after(from, update("tool_call")), 60_000);
	const busy = await client.request("session.prompt", { sessionId: sid, prompt: [{ type: "text", text: "끼어든 글" }] }).then(
		() => "accepted",
		(error: any) => error.code,
	);
	check("턴 중의 프롬프트는 -32003", busy === -32003, String(busy));
	at = performance.now();
	await rpc(client, "session.cancel", "session.cancel", { sessionId: sid });
	const cancelled = await client.waitFor(after(from, update(TURN_END)), 30_000);
	timings.cancel_to_end = Math.round(performance.now() - at);
	check("멈춤: 턴이 cancelled로 끝난다", cancelled.p.update.stopReason === "cancelled", JSON.stringify(cancelled.p.update));

	// 업로드.
	const bytes = Buffer.from("gjcm 업로드 시험\n".repeat(1000));
	const sha256 = new Bun.CryptoHasher("sha256").update(bytes).digest("hex");
	const begun = await client.request("upload.begin", { sessionId: sid, name: "메모.txt", size: bytes.length, sha256 });
	for (let offset = 0; offset < bytes.length; offset += begun.chunkBytes)
		await client.request("upload.chunk", { uploadId: begun.uploadId, offset, data: bytes.subarray(offset, offset + begun.chunkBytes).toString("base64") });
	const committed = await rpc(client, "upload.commit", "upload.commit", { uploadId: begun.uploadId });
	const stored = committed.path ?? (committed.uri as string | undefined)?.replace("file://", "");
	check("업로드: 조각을 올리고 커밋하면 파일이 선다", stored && fs.existsSync(decodeURIComponent(stored)) && fs.readFileSync(decodeURIComponent(stored)).equals(bytes), JSON.stringify(committed));

	// ping 왕복(브리지 자체의 응답 시간).
	const pings: number[] = [];
	for (let i = 0; i < 200; i++) {
		const t = performance.now();
		await client.request("ping");
		pings.push(performance.now() - t);
	}
	pings.sort((a, b) => a - b);
	timings.ping_p50_us = Math.round(pings[100]! * 1000);
	timings.ping_p99_us = Math.round(pings[198]! * 1000);
	const rss = sh(["ps", "-o", "rss=", "-p", String(bridge.pid)]).stdout.toString().trim();
	timings.bridge_rss_kb = Number(rss);

	// 해제: 다음 프레임에서 4403으로 닫힌다.
	const revoked = sh([...BRIDGE, "revoke", "e2e-phone"]).stdout.toString().trim();
	second.request("ping").catch(() => {});
	const closed = await Promise.race([second.closed, sleep(5000).then(() => undefined)]);
	check("revoke 뒤 다음 프레임에서 4403 device_revoked", revoked === "revoked e2e-phone" && closed?.code === 4403 && closed.reason === "device_revoked", `${revoked} ${JSON.stringify(closed)}`);
	client.close();
}

let crashed: unknown;
try {
	await main();
} catch (error) {
	crashed = error;
	check("시험이 끝까지 돈다", false, String((error as Error)?.stack ?? error).slice(0, 600));
}
bridge.kill("SIGTERM");
const code = await Promise.race([bridge.exited, sleep(5000).then(() => "timeout")]);
check("SIGTERM에 0으로 끝난다", code === 0, String(code));
mock.kill();
if (TMUX) {
	// 브리지가 끝나도 창(TUI)은 남는다. 시험이 연 것만 닫는다.
	const left = sh(["tmux", "list-panes", "-s", "-t", `=${TMUX_SESSION}`, "-F", "#{pane_id}"]).stdout.toString().trim();
	check("tmux: 브리지가 끝나도 창은 남는다", left.length > 0, left);
	killTmux();
}
stopBroker();
const failed = results.filter(r => !r.ok).length;
fs.mkdirSync(`${ROOT}/parity/out`, { recursive: true });
fs.writeFileSync(`${ROOT}/parity/out/mobile-e2e-${TAG}${LABEL}.json`, `${JSON.stringify({ mode: LABEL, gjc, passed: results.length - failed, failed, results, timings }, null, 2)}\n`);
console.log(`\n${LABEL}: ${results.length - failed}/${results.length} 통과. 시간(ms, ping은 µs, rss는 kB): ${JSON.stringify(timings)}`);
process.exit(failed || crashed ? 1 : 0);
