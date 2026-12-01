// 차등 렌더 기준값 작업자: 원본 TUI에 기록용 터미널을 붙여 같은 장면(scenario)을 돌리고 단계별 출력 바이트를 기록한다.
// 실행: cd /tmp/tuiref && env -i HOME=/tmp/tuiref/home PATH=$PATH [TMUX=..] bun gen_render_worker.ts <모드> <장면.json> <결과.json>
import { readFileSync, writeFileSync } from "node:fs";

const REF = "/tmp/tuiref";
const { TUI } = await import(`${REF}/tui/src/tui.ts`);
const [mode, scenarioPath, outPath] = process.argv.slice(2);
void mode;

type Step = unknown[];
type Scenario = { cols: number; rows: number; steps: Step[]; pinned?: boolean };

class RecTerminal {
	columns: number;
	rows: number;
	log: string[] = [];
	onResize?: () => void;
	isProcessTerminal = false;
	kittyProtocolActive = true;
	available = true;
	appearance = undefined;
	constructor(c: number, r: number) { this.columns = c; this.rows = r; }
	start(_i: (d: string) => void, onResize: () => void) { this.onResize = onResize; this.log.push("\x1b[?2004h"); }
	stop() { this.log.push("\x1b[?2004l"); this.onResize = undefined; }
	async drainInput() {}
	write(d: string) { this.log.push(d); }
	moveBy(n: number) { if (n > 0) this.log.push(`\x1b[${n}B`); else if (n < 0) this.log.push(`\x1b[${-n}A`); }
	hideCursor() { this.log.push("\x1b[?25l"); }
	showCursor() { this.log.push("\x1b[?25h"); }
	clearLine() { this.log.push("\x1b[K"); }
	clearFromCursor() { this.log.push("\x1b[J"); }
	clearScreen() { this.log.push("\x1b[H\x1b[0J"); }
	setTitle(t: string) { this.log.push(`\x1b]0;${t}\x07`); }
	setProgress(a: boolean) { this.log.push(a ? "\x1b]9;4;3\x07" : "\x1b]9;4;0;\x07"); }
	onAppearanceChange() {}
	take(): string { const s = this.log.join(""); this.log = []; return s; }
}

class Lines {
	constructor(public lines: string[]) {}
	render(_w: number) { return [...this.lines]; }
	invalidate() {}
}

const sleep = (ms: number) => new Promise(r => setTimeout(r, ms));
const WAIT = 40;
const scenarios: Scenario[] = JSON.parse(readFileSync(scenarioPath!, "utf8"));
const results: string[][] = [];

for (const sc of scenarios) {
	const term = new RecTerminal(sc.cols, sc.rows);
	const tui = new TUI(term as never, false, { widthSettleMs: 0 });
	const body = new Lines([]);
	tui.addChild(body);
	// pinned 장면: 앱처럼 [대화, 상태줄(고정), 입력창] 직계 자식. 입력창이 포커스를 갖는다.
	const status = new Lines([]);
	const editor = new Lines([]);
	if (sc.pinned) {
		tui.addChild(status);
		tui.addChild(editor);
		tui.setBottomPinnedComponent(status as never);
		tui.setFocus(editor as never);
	}
	const overlays = new Map<number, { comp: Lines; handle: { hide(): void; setHidden(h: boolean): void } }>();
	const outs: string[] = [];
	for (const step of sc.steps) {
		const [kind, ...a] = step as [string, ...any[]];
		switch (kind) {
			case "start": tui.start(); break;
			case "stop": tui.stop(); break;
			case "suspend": tui.suspend(); break;
			case "set": body.lines = a[0]; tui.requestRender(); break;
			case "resize": term.columns = a[0]; term.rows = a[1]; term.onResize?.(); break;
			case "force": tui.requestRender(true); break;
			case "set_status": status.lines = a[0]; tui.requestRender(); break;
			case "set_editor": editor.lines = a[0]; tui.requestRender(); break;
			case "show": {
				const comp = new Lines(a[2]);
				const handle = tui.showOverlay(comp as never, a[1] ?? undefined);
				overlays.set(a[0], { comp, handle });
				break;
			}
			case "overlay_lines": { const o = overlays.get(a[0]); if (o) { o.comp.lines = a[1]; tui.requestRender(); } break; }
			case "hide": { overlays.get(a[0])?.handle.hide(); overlays.delete(a[0]); break; }
			case "hidden": overlays.get(a[0])?.handle.setHidden(a[1]); break;
			case "clear_on_shrink": tui.setClearOnShrink(a[0]); break;
			default: throw new Error(`알 수 없는 단계 ${kind}`);
		}
		await sleep(WAIT);
		outs.push(term.take());
	}
	tui.stop();
	outs.push(term.take());
	tui.dispose();
	results.push(outs);
}
writeFileSync(outPath!, JSON.stringify(results));
process.exit(0);
