// 설정 화면의 정의 표와 UI 언어 문자열을 원본에서 뽑아 Rust 소스로 쓴다.
//   gjcn/crates/gjc-ui/src/settings_defs.rs  ← settings-defs.ts(getAllSettingDefs)·settings-schema.ts(탭·기본값)
//   gjcn/crates/gjc-ui/src/ui_language.rs         ← modes/ui-language.ts
// 준비: sh parity/tui/setup_ref.sh && sh parity/tui/setup_ref_ui.sh
// 실행: cd /tmp/tuiref && HOME=/tmp/tuiref/home GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent bun /root/tmp/gjc-native/parity/tui/gen_settings_defs.ts
import { writeFileSync } from "node:fs";

const REF = "/tmp/tuiref";
const ROOT = "/root/tmp/gjc-native/gjcn/crates";
if (!(process.env.GJC_CODING_AGENT_DIR ?? "").startsWith("/tmp/")) throw new Error("GJC_CODING_AGENT_DIR를 /tmp 아래로 지정하세요");

const defsMod = await import(`${REF}/ca/coding-agent/src/modes/components/settings-defs.ts`);
const schema = await import(`${REF}/ca/coding-agent/src/config/settings-schema.ts`);
const lang = await import(`${REF}/ca/coding-agent/src/modes/ui-language.ts`);

/** Rust 문자열 리터럴. */
function rs(s: string): string {
	let o = '"';
	for (const c of s) {
		const code = c.codePointAt(0)!;
		if (c === '"') o += '\\"';
		else if (c === "\\") o += "\\\\";
		else if (c === "\n") o += "\\n";
		else if (c === "\r") o += "\\r";
		else if (c === "\t") o += "\\t";
		else if (code < 0x20 || code === 0x7f) o += `\\u{${code.toString(16)}}`;
		else o += c;
	}
	return `${o}"`;
}
const opt = (s: string | undefined) => (s === undefined ? "None" : `Some(${rs(s)})`);

const defs = defsMod.getAllSettingDefs() as any[];
let out = `//! 설정 화면 정의 표. 원본 \`modes/components/settings-defs.ts\`가 \`config/settings-schema.ts\`의 \`ui\` 블록에서 만든 \`getAllSettingDefs()\` 결과와
//! 탭 목록·기본값을 \`parity/tui/gen_settings_defs.ts\`로 뽑아 옮겼다. 손으로 고치지 않는다(원본이 바뀌면 다시 생성한다).

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubOpt {
    pub value: &'static str,
    pub label: &'static str,
    pub description: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DefType {
    Boolean,
    Enum(&'static [&'static str]),
    Submenu(&'static [SubOpt]),
    Text,
    ProviderOrder,
}

/// 스키마 기본값(\`getDefault\`). 배열·객체·정의 없음은 \`None\`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DefValue {
    None,
    Bool(bool),
    Num(f64),
    Str(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingDef {
    pub path: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub tab: &'static str,
    pub ty: DefType,
    pub default: DefValue,
    /// 원본 \`CONDITIONS\`의 이름(\`hasImageProtocol\`·\`hindsightActive\`).
    pub condition: Option<&'static str>,
}

/// 원본 \`SETTING_TABS\`와 \`TAB_METADATA\`의 아이콘 키.
pub const SETTING_TABS: &[(&str, &str)] = &[
`;
for (const id of schema.SETTING_TABS) out += `    (${rs(id)}, ${rs(schema.TAB_METADATA[id].icon)}),\n`;
out += `];\n\npub const SETTING_DEFS: &[SettingDef] = &[\n`;
const CONDITION_NAMES: Record<string, string> = {};
for (const d of defs) {
	const ui = schema.getUi(d.path);
	if (ui?.condition) CONDITION_NAMES[d.path] = ui.condition;
}
for (const d of defs) {
	let ty: string;
	switch (d.type) {
		case "boolean": ty = "DefType::Boolean"; break;
		case "enum": ty = `DefType::Enum(&[${d.values.map(rs).join(", ")}])`; break;
		case "submenu":
			ty = `DefType::Submenu(&[${d.options.map((o: any) => `SubOpt { value: ${rs(o.value)}, label: ${rs(o.label)}, description: ${opt(o.description)} }`).join(", ")}])`;
			break;
		case "text": ty = "DefType::Text"; break;
		case "providerOrder": ty = "DefType::ProviderOrder"; break;
		default: throw new Error(`알 수 없는 종류 ${d.type}`);
	}
	const v = schema.getDefault(d.path);
	const dv = typeof v === "boolean" ? `DefValue::Bool(${v})` : typeof v === "number" ? `DefValue::Num(${Number.isInteger(v) ? `${v}.0` : String(v)})` : typeof v === "string" ? `DefValue::Str(${rs(v)})` : "DefValue::None";
	out += `    SettingDef { path: ${rs(d.path)}, label: ${rs(d.label)}, description: ${rs(d.description)}, tab: ${rs(d.tab)}, ty: ${ty}, default: ${dv}, condition: ${opt(CONDITION_NAMES[d.path])} },\n`;
}
out += "];\n";
writeFileSync(`${ROOT}/gjc-ui/src/settings_defs.rs`, out);
console.log(`settings_defs.rs: ${defs.length}건`);

// ── UI 언어 ──
const keys = Object.keys(await (async () => {
	const src = await Bun.file(`${REF}/ca/coding-agent/src/modes/ui-language.ts`).text();
	const m = src.match(/const ENGLISH_STRINGS = \{([\s\S]*?)\} as const/)!;
	const o: Record<string, 1> = {};
	for (const line of m[1]!.matchAll(/"([^"]+)":/g)) o[line[1]!] = 1;
	return o;
})());
let l = `//! UI 언어 문자열(원본 \`modes/ui-language.ts\`). \`parity/tui/gen_settings_defs.ts\`가 표를 생성한다. 손으로 고치지 않는다.

pub const UI_LANGUAGES: [&str; 4] = ["en", "ko", "zh", "ja"];

/// \`/language\`와 언어 하위 메뉴가 보이는 자국어 이름.
pub fn ui_language_label(code: &str) -> &'static str {
    match code {
        "ko" => "한국어",
        "zh" => "简体中文",
        "ja" => "日本語",
        _ => "English",
    }
}

/// 원본 \`resolveUiLanguage\`: 모르는 값은 영어.
pub fn resolve_ui_language(value: Option<&str>) -> &'static str {
    match value {
        Some("ko") => "ko",
        Some("zh") => "zh",
        Some("ja") => "ja",
        _ => "en",
    }
}

/// 원본 \`parseUiLanguage\`(별칭·\`ko-KR\` 같은 접두 허용).
pub fn parse_ui_language(value: &str) -> Option<&'static str> {
    let normalized = value.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let lookup = |k: &str| -> Option<&'static str> {
        Some(match k {
            "en" | "eng" | "english" => "en",
            "ko" | "kr" | "kor" | "korean" | "한국어" => "ko",
            "zh" | "中文" | "简体中文" | "chinese" => "zh",
            "ja" | "jp" | "jpn" | "japanese" | "日本語" => "ja",
            _ => return None,
        })
    };
    lookup(&normalized).or_else(|| lookup(normalized.split(['-', '_']).next().unwrap_or("")))
}

/// 원본 \`uiString\`.
pub fn ui_string(language: Option<&str>, key: &str) -> &'static str {
    let table: &[(&str, &str)] = match resolve_ui_language(language) {
`;
for (const code of ["ko", "zh", "ja"]) l += `        ${rs(code)} => ${code.toUpperCase()}_STRINGS,\n`;
l += "        _ => EN_STRINGS,\n";
l += `    };
    table.iter().find(|(k, _)| *k == key).map_or("", |(_, v)| v)
}

`;
for (const code of ["en", "ko", "zh", "ja"]) {
	l += `const ${code.toUpperCase()}_STRINGS: &[(&str, &str)] = &[\n`;
	for (const k of keys) l += `    (${rs(k)}, ${rs(lang.uiString(code, k))}),\n`;
	l += "];\n\n";
}
writeFileSync(`${ROOT}/gjc-ui/src/ui_language.rs`, l.trimEnd() + "\n");
console.log(`ui_language.rs: ${keys.length}키`);
