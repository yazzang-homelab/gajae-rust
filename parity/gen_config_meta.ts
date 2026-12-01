// 원본 `config/settings-schema.ts`의 SETTINGS_SCHEMA에서 `gjc config`가 쓰는 칸(기본값 `d`·UI 탭 `tab`·설명 `desc`)을 뽑아
// `gjcn/crates/gjc-cli/data/config-meta.json`으로 쓴다(키 순서는 SETTINGS_SCHEMA 순서). 실행: `bun parity/gen_config_meta.ts`.
// 종류·열거값·숫자 범위는 `gen_settings_schema.ts`가 만드는 `settings-schema.json`에 있다.
import { SETTINGS_SCHEMA } from "../upstream/packages/coding-agent/src/config/settings-schema.ts";

const out: Record<string, Record<string, unknown>> = {};
for (const [path, def] of Object.entries<any>(SETTINGS_SCHEMA)) {
	const row: Record<string, unknown> = {};
	if ("default" in def && def.default !== undefined) {
		if (typeof def.default === "function") throw new Error(`${path}: 함수 기본값`);
		row.d = def.default;
	}
	row.tab = def.ui?.tab ?? "internal";
	if (def.ui?.description !== undefined) row.desc = def.ui.description;
	out[path] = row;
}
await Bun.write(new URL("../gjcn/crates/gjc-cli/data/config-meta.json", import.meta.url), `${JSON.stringify(out)}\n`);
console.log(`${Object.keys(out).length}개`);
