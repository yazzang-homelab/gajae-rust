// 설정 선택기(settings-selector.ts)의 기대 출력(Rust 시험 gjc-ui/tests/settings_parity.rs).
// 실행: cd /tmp/tuiref && TZ=UTC FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home \
//         bun /root/tmp/gjc-native/parity/tui/gen_fixtures.ts ui_settings
// 입력은 모두 이 파일에 고정한 값이다. 설정은 `Settings.isolated`(메모리)라 바깥 파일에 기대지 않는다.
// 재구현은 notifications·plugins·gjc-bundles 탭 본문과 상태줄 맞춤 편집기 행을 이식하지 않았다: 시험은 탭 막대 아래(첫 빈 줄 뒤)만 견주고,
// 외형 탭은 맞춤 편집기 행이 보이지 않게 검색으로 좁힌 목록만 쓴다.
import { out, REF } from "./gen_fixtures.ts";

const C = `${REF}/ca/coding-agent/src`;
const VARIANTS: [string, string][] = [["red-claw", "unicode"], ["blue-crab", "ascii"]];
const K = { down: "\x1b[B", up: "\x1b[A", enter: "\r", esc: "\x1b", tab: "\t", stab: "\x1b[Z", left: "\x1b[D", right: "\x1b[C", bs: "\x7f" };
const tick = () => new Promise(r => setTimeout(r, 0));
const WIDTHS = [41, 80];

const type = (s: string) => [...s];

export async function run(): Promise<void> {
	if (!(process.env.GJC_CODING_AGENT_DIR ?? "").startsWith("/tmp/")) throw new Error("GJC_CODING_AGENT_DIR를 /tmp 아래로 지정하세요");
	const m = await import(`${C}/modes/theme/theme.ts`);
	Bun.env.COLORTERM = "truecolor";
	await m.initTheme(false, undefined, false, "red-claw", "blue-crab", false);
	const { Settings } = await import(`${C}/config/settings.ts`);
	const { SettingsSelectorComponent } = await import(`${C}/modes/components/settings-selector.ts`);

	const base: Record<string, unknown> = {};
	const scenarios: [string, Record<string, unknown>, string[]][] = [
		["첫 화면", {}, []],
		["탭 순환", {}, [K.tab]],
		["탭 두 번", {}, [K.tab, K.tab]],
		["오른쪽·왼쪽", {}, [K.right, K.right, K.left]],
		["탭 8번", {}, [...Array(8).fill(K.tab)]],
		["아래로 이동", {}, [K.tab, K.down, K.down, K.down, K.up]],
		["불리언 순환", {}, [...type("Color-Blind"), K.enter, K.enter]],
		["불리언 공백", {}, [K.tab, K.tab, K.down, " ", " "]],
		["검색 지우기", {}, [...type("Language"), K.bs, K.bs, K.esc]],
		["테마 하위 메뉴", {}, [...type("Dark"), K.enter, K.down, K.enter]],
		["테마 하위 메뉴 취소", {}, [...type("Dark"), K.enter, K.down, K.esc]],
		["언어 하위 메뉴", {}, [...type("Language"), K.enter, K.down, K.enter]],
		["언어 한국어 설정", { ui: { language: "ko" } }, [K.tab]],
		["언어 일본어 설정", { ui: { language: "ja" } }, []],
		["상태줄 사용량 모드", {}, [...type("Usage Mode"), K.enter, K.enter]],
		["생각 수준 하위 메뉴", {}, [K.tab, ...type("Thinking Level"), K.enter, K.down, K.enter]],
		["숫자 하위 메뉴", {}, [K.tab, ...type("Temperature"), K.enter, K.down, K.down, K.enter]],
		["압축 기본값 임계", {}, [K.tab, K.tab, K.tab, ...type("Threshold"), K.enter]],
		["압축 임계 선택", {}, [K.tab, K.tab, K.tab, ...type("Compaction Threshold"), K.enter, K.down, K.enter]],
		["글 입력 편집", {}, [K.tab, K.tab, K.tab, ...type("Handoff Prompt"), K.enter, ..."abc", K.enter]],
		["글 입력 편집 안 함", { compaction: { handoffPromptExtension: "keep me" } }, [K.tab, K.tab, K.tab, ...type("Handoff Prompt"), K.enter, K.enter]],
		["글 입력 취소", {}, [K.tab, K.tab, K.tab, ...type("Handoff Prompt"), K.enter, ..."xy", K.esc]],
		["글 입력 중 방향키", {}, [K.tab, K.tab, K.tab, ...type("Handoff Prompt"), K.enter, K.left, K.right, K.tab]],
		["hindsight 조건", { memory: { backend: "hindsight" } }, [K.tab, K.tab, K.tab, K.tab]],
		["hindsight 꺼짐", {}, [K.tab, K.tab, K.tab, K.tab]],
		["hindsight 전환", {}, [K.tab, K.tab, K.tab, K.tab, ...type("Backend"), K.enter, K.down, K.enter, K.esc, K.bs]],
		["모든 탭 끝", {}, [...Array(8).fill(K.tab)]],
		["빈 검색", {}, [K.tab, ...type("zzzzqq")]],
		["취소", {}, [K.esc]],
	];

	const cases: unknown[] = [];
	for (const v of VARIANTS) {
		await m.setSymbolPreset(v[1]);
		await m.setTheme(v[0]);
		for (const [name, init, keys] of scenarios) {
			const settings = Settings.isolated({ ...base, ...init });
			const events: unknown[] = [];
			const comp = new SettingsSelectorComponent(
				{ settings, availableThinkingLevels: ["minimal", "low", "medium", "high"], thinkingLevel: "high", availableThemes: ["red-claw", "blue-crab", "dark"], availableModelProfiles: [], cwd: "/tmp/x" },
				{
					onChange: (id: string, value: unknown) => events.push(["change", id, value]),
					onError: (msg: string) => events.push(["error", msg]),
					onThemePreview: (t: string) => { events.push(["preview", t]); },
					onThemePreviewCancel: (t: string) => { events.push(["previewCancel", t]); },
					onThemeCommit: async (p: string, t: string, prev: string) => { events.push(["themeCommit", p, t, prev]); settings.set(p, t); return true; },
					onCancel: () => events.push(["cancel"]),
				},
			);
			const shot = () => WIDTHS.map(w => comp.render(w));
			const rows: unknown[] = [shot()];
			for (const k of keys) {
				comp.handleInput(k);
				await tick();
				rows.push([k, shot(), events.length]);
			}
			cases.push([v, name, init, keys, rows, events]);
		}
	}
	out("ui_settings", cases);
}
