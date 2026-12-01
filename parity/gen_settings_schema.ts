// 원본 `config/settings-schema.ts`의 SETTINGS_SCHEMA에서 `config.patch` 검증에 쓰는 칸(종류·열거값·숫자 범위·배열 원소 열거·레코드 값 종류)만 뽑아
// `gjcn/crates/gjc-cli/data/settings-schema.json`으로 쓴다. 실행: `bun parity/gen_settings_schema.ts`.
import { SETTINGS_SCHEMA } from "../upstream/packages/coding-agent/src/config/settings-schema.ts";

const out: Record<string, Record<string, unknown>> = {};
for (const [path, def] of Object.entries<any>(SETTINGS_SCHEMA)) {
	const row: Record<string, unknown> = { t: def.type };
	if (def.type === "enum") row.v = [...def.values];
	if (def.type === "array" && def.items?.enum) row.ie = [...def.items.enum];
	if (def.type === "record" && def.valueSchema) {
		row.vs = def.valueSchema.type;
		if (def.valueSchema.values) row.vv = [...def.valueSchema.values];
	}
	if (def.type === "number" && def.validate) {
		const src = String(def.validate);
		const n: Record<string, unknown> = { int: /Number\.is(Safe)?Integer/.test(src) };
		const bound = (m: RegExpMatchArray | null): number | undefined => {
			if (!m) return undefined;
			return m[1].includes("MAX_SAFE_INTEGER") ? Number.MAX_SAFE_INTEGER / 1048576 : Number(m[1]);
		};
		const num = "(Number\\.MAX_SAFE_INTEGER / 1048576|[0-9]+)";
		const ge = bound(src.match(new RegExp(`value >= ${num}`)));
		const gt = bound(src.match(new RegExp(`value > ${num}`)));
		const le = bound(src.match(new RegExp(`value <= ${num}`)));
		if (ge !== undefined) n.min = ge;
		if (gt !== undefined) n.gt = gt;
		if (le !== undefined) n.max = le;
		// 검증식이 위 꼴로 다 풀렸는지 확인한다(풀리지 않은 식이 있으면 여기서 멈춘다).
		const probes = [-1, 0, 0.5, 1, 2, 20, 21, 100, 101, 60000, 86400000, 86400001, 3600000, 3600001, 1e12, 1e15, 8589934591, 8589934592, Number.NaN, Infinity];
		for (const x of probes) {
			const expected = def.validate(x);
			const lo = (n.min === undefined || x >= (n.min as number)) && (n.gt === undefined || x > (n.gt as number));
			const hi = n.max === undefined || x <= (n.max as number);
			const integer = !n.int || Number.isInteger(x);
			const got = Number.isFinite(x) && lo && hi && integer;
			if (got !== expected) throw new Error(`${path}: 검증식을 풀지 못했다(${x}: 원본 ${expected} / 추출 ${got}) ${src}`);
		}
		row.n = n;
	}
	out[path] = row;
}
await Bun.write(new URL("../gjcn/crates/gjc-cli/data/settings-schema.json", import.meta.url), `${JSON.stringify(out)}\n`);
console.log(`${Object.keys(out).length}개`);
