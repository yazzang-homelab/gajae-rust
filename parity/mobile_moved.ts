#!/usr/bin/env bun
/**
 * 옮겨진 세션을 앱 중계가 어떻게 다루는지 본다: 실제 gjc + 모의 프로바이더(bench/discord_ask_mock.py) + 원본의 시험 클라이언트.
 *
 * 사용법: bun parity/mobile_moved.ts <rust|orig> <원본 gjc 바이너리> <준비된 HOME(온보딩을 마친 것)>
 *   중계를 `--tmux-session`으로 띄워 세션을 터미널 창(gjc TUI)에서 열고, 그 창에 `/move <다른 폴더>`를 친 뒤
 *   (1) 그대로 턴을 하나 돌리고 (2) 중계를 다시 띄워 그 세션을 다시 열고 턴을 하나 돌린다.
 *   rust: gjcn/target/release/gjc-mobile, orig: 원본 브리지(bun <bridge>/src/cli.ts). 둘에 같은 사례를 돌려 견준다.
 *   환경 변수 GJCM_BRIDGE_SRC: 원본 브리지의 src 디렉터리(기본 /root/gajae-mobile-deploy/bridge/src). 읽기만 한다.
 * 결과: 사례마다 PASS/FAIL 한 줄, 판정 없이 적기만 하는 것은 INFO 한 줄. 실패가 있으면 종료 코드 1.
 *
 * gjc 0.20.0은 옮겨진 세션의 턴에서 답 글을 ACP로 보내지 않는다(appclone/tui-sdk-findings.md F17). 그 답이 앱에 한 번
 * 오는지도 판정한다: 원본 브리지는 답 없이 턴을 끝내고, gjc-mobile은 세션 호스트에 물어 싣는다.
 * INFO로 적는 것은 판정 없이 본 것이다(터미널에서 친 턴이 앱에 어떻게 보이는지 등).
 * 앱 쪽은 원본 저장소의 client.ts(앱과 같은 규약의 시험용 클라이언트)다. 실제 폰 앱으로 한 검증이 아니다.
 */
import fs from "node:fs";
import path from "node:path";

const [mode, gjc, seedHome] = Bun.argv.slice(2);
if (!["rust", "orig"].includes(mode ?? "") || !gjc || !seedHome) {
	console.error("사용법: bun parity/mobile_moved.ts <rust|orig> <gjc 바이너리> <준비된 HOME>");
	process.exit(2);
}
const ROOT = path.dirname(import.meta.dir);
const SRC = process.env.GJCM_BRIDGE_SRC ?? "/root/gajae-mobile-deploy/bridge/src";
const { BridgeClient } = await import(path.join(SRC, "client.ts"));
const { parseOfferUrl } = await import(path.join(SRC, "offer.ts"));
const { generateKeyPair } = await import(path.join(SRC, "crypto.ts"));

const HOME = `/tmp/gm-moved-${mode}`;
const TMUX_SESSION = `gm-moved-${mode}`;
const WORK = `${HOME}/work`;
const MOVED = `${HOME}/moved`;
const AGENT = `${HOME}/agent`;
const MOCK_PORT = mode === "rust" ? 18812 : 18816;
const PORT = MOCK_PORT + 1;
const BRIDGE = mode === "rust" ? [`${ROOT}/gjcn/target/release/gjc-mobile`] : [process.execPath, path.join(SRC, "cli.ts")];
const ENV = { ...process.env, HOME, GJC_CODING_AGENT_DIR: AGENT, GJC_NOTIFY: "off", GJCM_HOME: `${HOME}/gjcm`, GJCM_HOST_NAME: "moved-host" };
const TURN_END = "x_gjcm_turn_end";

type Event = { ev: string; p: any };
const results: { name: string; ok: boolean }[] = [];
function check(name: string, ok: unknown, detail = ""): void {
	results.push({ name, ok: Boolean(ok) });
	console.log(`${ok ? "PASS" : "FAIL"} ${name}${!ok && detail ? ` — ${plain(detail)}` : ""}`);
}
const plain = (text: string) => text.replaceAll(HOME, "<HOME>").replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g, "<uuid>");
const info = (text: string) => console.log(`INFO ${plain(text)}`);
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
const sh = (args: string[]) => Bun.spawnSync(args, { env: ENV, stdout: "pipe", stderr: "pipe" });
/** 이 시험의 agent 폴더로 뜬 브로커만 끝낸다. */
const stopBroker = () => Bun.spawnSync(["pkill", "-f", `sdk broker-internal --agent-dir ${AGENT}`]);
const killTmux = () => Bun.spawnSync(["tmux", "kill-session", "-t", `=${TMUX_SESSION}`], { stderr: "ignore" });

// ── 준비 ──────────────────────────────────────────────────────────────────────
stopBroker();
killTmux();
fs.rmSync(HOME, { recursive: true, force: true });
fs.cpSync(seedHome, HOME, { recursive: true, verbatimSymlinks: true });
fs.rmSync(`${AGENT}/sessions`, { recursive: true, force: true });
for (const dir of [WORK, MOVED]) fs.mkdirSync(dir, { recursive: true });
const models = `${AGENT}/models.yml`;
fs.writeFileSync(models, fs.readFileSync(models, "utf8").replace(/127\.0\.0\.1:\d+/g, `127.0.0.1:${MOCK_PORT}`));
fs.appendFileSync(`${AGENT}/config.yml`, "\nmodelRoles:\n  default: mock/m\n");
const mock = Bun.spawn(["python3", `${ROOT}/bench/discord_ask_mock.py`, String(MOCK_PORT), `${HOME}/mock.jsonl`], { stdout: "ignore", stderr: "ignore" });
const endpoint = `ws://127.0.0.1:${PORT}/ws`;
const launch = `env HOME=${HOME} GJC_NOTIFY=off ${gjc} --mode=acp`;

function startBridge() {
	const log = fs.openSync(`${HOME}/bridge.log`, "a");
	return Bun.spawn([...BRIDGE, "serve", "--host", "127.0.0.1", "--port", String(PORT), "--cwd", WORK, "--gjc", launch, "--tmux-session", TMUX_SESSION], { env: ENV, stdout: log, stderr: log });
}

async function listening(): Promise<boolean> {
	for (let i = 0; i < 150; i++) {
		const health = await fetch(`http://127.0.0.1:${PORT}/health`)
			.then(r => r.json())
			.catch(() => undefined);
		if (health?.ok) return true;
		await sleep(100);
	}
	return false;
}

/** 세션의 창(표시가 달린 것)의 id와 tmux가 보는 현재 폴더. */
function pane(sid: string): { id: string; cwd: string } | undefined {
	const rows = sh(["tmux", "list-panes", "-s", "-t", `=${TMUX_SESSION}`, "-F", "#{pane_id}\t#{pane_current_path}\t#{@gjcm_session}"]).stdout.toString().split("\n");
	const row = rows.map(line => line.split("\t")).find(cols => cols[2] === sid);
	return row ? { id: row[0]!, cwd: row[1]! } : undefined;
}
const screen = (id: string) => sh(["tmux", "capture-pane", "-p", "-t", id]).stdout.toString();
/** 살아 있는 endpoint가 있는 폴더들. */
function endpoints(sid: string): string[] {
	return [WORK, MOVED].filter(dir => {
		try {
			return fs.existsSync(`/proc/${JSON.parse(fs.readFileSync(`${dir}/.gjc/state/sdk/${sid}.json`, "utf8")).pid}`);
		} catch {
			return false;
		}
	});
}

let bridge = startBridge();

async function main(): Promise<void> {
	check("중계가 뜬다", await listening());
	const paired = sh([...BRIDGE, "pair", "--port", String(PORT), "--endpoint", endpoint]);
	const url = paired.stdout.toString().split("\n").find(line => line.startsWith("gjcm://"));
	const offer = parseOfferUrl(url!);
	const identity = BridgeClient.identityFromOffer(offer, generateKeyPair());
	let client = await BridgeClient.connect(endpoint, identity, { pairing: { id: offer.pairingId, secret: offer.secret }, name: "moved-phone" });

	const opened = await client.request("session.new", { cwd: WORK });
	const sid: string = opened.sessionId;
	const window = pane(sid);
	check("세션이 터미널 창으로 열린다", window && window.cwd === WORK, JSON.stringify(window));
	if (!window) return;
	await client.request("session.setPermissionMode", { sessionId: sid, mode: "allow" });

	const update = (kind: string) => (e: Event) => e.ev === "session.update" && e.p.sessionId === sid && e.p.update.sessionUpdate === kind;
	const after = (c: any, from: number, match: (e: Event) => boolean) => (e: Event) => c.events.indexOf(e) >= from && match(e);
	const textSince = (c: any, from: number) =>
		c.events
			.slice(from)
			.filter(update("agent_message_chunk"))
			.map((e: Event) => e.p.update.content?.text ?? "")
			.join("");
	/** 턴을 하나 돌리고 (끝 이유, 받은 답 글, 터미널 화면에 답이 보이는지)를 돌려준다. */
	async function turn(c: any, text: string) {
		const from = c.events.length;
		const accepted = await c.request("session.prompt", { sessionId: sid, prompt: [{ type: "text", text }] }).then(
			(r: any) => r,
			(error: any) => ({ error: `${error.code} ${error.message}` }),
		);
		if (accepted.error) return { stop: accepted.error as string, text: "", shown: false };
		const end = await c.waitFor(after(c, from, update(TURN_END)), 60_000).catch(() => undefined);
		await sleep(1500);
		return { stop: (end?.p.update.stopReason ?? "끝이 오지 않음") as string, text: textSince(c, from) as string, shown: screen(window!.id).includes(`받은 글: ${text}`) };
	}

	/** 터미널에 직접 친 턴: 앱에 무엇이 오는지 적기만 한다. */
	async function typed(c: any, label: string, text: string) {
		const from = c.events.length;
		sh(["tmux", "send-keys", "-t", window!.id, "-l", text]);
		await sleep(500);
		sh(["tmux", "send-keys", "-t", window!.id, "Enter"]);
		await sleep(6000);
		const kinds: Record<string, number> = {};
		for (const e of c.events.slice(from) as Event[]) {
			const kind = e.ev === "session.update" && e.p.sessionId === sid ? e.p.update.sessionUpdate : e.ev;
			kinds[kind] = (kinds[kind] ?? 0) + 1;
		}
		info(`${label}: 화면에 답이 보임=${screen(window!.id).includes(`받은 글: ${text}`)}, 앱이 받은 것 ${JSON.stringify(kinds)}, 답 글 ${JSON.stringify(textSince(c, from))}`);
	}

	const before = await turn(client, "옮기기 전");
	check("옮기기 전의 턴: 끝나고 답 글이 온다", before.stop === "end_turn" && before.text.includes("받은 글: 옮기기 전") && before.shown, JSON.stringify(before));
	await typed(client, "옮기기 전 터미널에 친 턴", "먼저 터미널에 친 글");

	// 터미널 창에 /move 를 친다.
	sh(["tmux", "send-keys", "-t", window.id, "-l", `/move ${MOVED}`]);
	await sleep(500);
	sh(["tmux", "send-keys", "-t", window.id, "Enter"]);
	await sleep(4000);
	const movedPane = pane(sid);
	check("터미널 /move: 창의 현재 폴더가 옮긴 폴더가 되고 endpoint는 띄운 폴더에 남는다", movedPane?.cwd === MOVED && endpoints(sid).join() === WORK, `${JSON.stringify(movedPane)} ${endpoints(sid)}`);

	const afterMove = await turn(client, "옮긴 뒤");
	check("옮긴 뒤의 턴(중계는 그대로): 터미널의 세션이 받아 돌린다", afterMove.stop === "end_turn" && afterMove.shown, JSON.stringify(afterMove));
	check("옮긴 뒤의 턴: 앱에 답 글이 한 번 온다", afterMove.text === "받은 글: 옮긴 뒤", JSON.stringify(afterMove.text));
	const second = await turn(client, "둘째 글");
	check("옮긴 뒤의 둘째 턴: 그 턴의 답만 한 번 온다(앞 턴의 답이 다시 오지 않는다)", second.stop === "end_turn" && second.text === "받은 글: 둘째 글", JSON.stringify(second));

	await typed(client, "옮긴 뒤 터미널에서 친 턴", "터미널에서 친 글");

	// 중계를 다시 띄운다. 창(TUI)은 남는다.
	client.close();
	bridge.kill("SIGTERM");
	await Promise.race([bridge.exited, sleep(5000)]);
	const logAt = fs.statSync(`${HOME}/bridge.log`).size;
	bridge = startBridge();
	check("중계가 다시 뜬다", await listening());
	await sleep(6000);
	const logged = () => fs.readFileSync(`${HOME}/bridge.log`, "utf8").slice(logAt);
	const reattach = logged().split("\n").filter(line => /reattach|hosted from/.test(line));
	info(`다시 뜬 중계의 로그(다시 올리기): ${JSON.stringify(reattach.map(line => line.slice(0, 260)))}`);
	check("다시 뜬 중계: 터미널의 세션을 다시 올리는 데 실패하지 않는다", !reattach.some(line => line.includes("failed")), reattach.join(" | ").slice(0, 300));

	client = await BridgeClient.connect(endpoint, identity);
	// 앱은 저장된 세션 목록에서 고른다. 그 목록의 폴더는 트랜스크립트 머리의 것(옮긴 폴더)이다.
	const listed = await client.request("session.list", { cwd: MOVED }).catch(() => ({ sessions: [] }));
	const row = (listed.sessions ?? []).find((s: any) => s.sessionId === sid);
	info(`session.list가 주는 그 세션의 폴더: ${row?.cwd}`);
	const reopened = await client.request("session.open", { sessionId: sid, cwd: row?.cwd ?? MOVED, afterSeq: 0 }).then(
		(r: any) => r,
		(error: any) => ({ error: `${error.code} ${error.message}` }),
	);
	check("다시 뜬 중계: 앱이 그 세션을 연다", !reopened.error && reopened.updates?.length > 0, JSON.stringify(reopened).slice(0, 300));
	if (!reopened.error) {
		const replayed = (reopened.updates as any[]).filter(u => u.update?.sessionUpdate === "agent_message_chunk").map(u => u.update.content?.text ?? "").join("");
		check(
			"다시 연 세션: 지난 답(옮긴 뒤의 것도)이 이력으로 한 번씩 온다",
			["받은 글: 옮기기 전", "받은 글: 옮긴 뒤", "받은 글: 둘째 글", "받은 글: 터미널에서 친 글"].every(answer => replayed.split(answer).length === 2),
			replayed.slice(0, 300),
		);
		const last = await turn(client, "다시 띄운 뒤");
		check("다시 연 세션의 턴: 터미널의 세션이 받아 돌린다(호스트는 하나)", last.stop === "end_turn" && last.shown && endpoints(sid).join() === WORK, `${JSON.stringify(last)} ${endpoints(sid)}`);
		check("다시 연 세션의 턴: 앱에 답 글이 한 번 온다", last.text === "받은 글: 다시 띄운 뒤", JSON.stringify(last.text));
	}
	client.close();
}

let crashed: unknown;
try {
	await main();
} catch (error) {
	crashed = error;
	check("시험이 끝까지 돈다", false, plain(String((error as Error)?.stack ?? error)).slice(0, 600));
}
bridge.kill("SIGTERM");
await Promise.race([bridge.exited, sleep(5000)]);
mock.kill();
killTmux();
// 창이 닫히며 끝나는 gjc가 브로커를 한 번 더 깨울 수 있다. 잠깐 기다렸다가 끝낸다.
await sleep(1500);
stopBroker();
const failed = results.filter(r => !r.ok).length;
console.log(`\n${mode}: ${results.length - failed}/${results.length} 통과`);
process.exit(failed || crashed ? 1 : 0);
