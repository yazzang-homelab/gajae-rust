import { REF, makeRng, out } from "./gen_fixtures.ts";

const E = "\x1b";

export async function run(): Promise<void> {
	const k = await import(`${REF}/tui/src/keys.ts`);
	const rng = makeRng(0x5eed);

	// ── 입력 말뭉치 ──
	const data = new Set<string>();
	const add = (s: string) => data.add(s);
	// 제어·단일 문자
	for (let c = 0; c < 128; c++) add(String.fromCharCode(c));
	for (const ch of ["é", "한", "ㅎ", "ㅏ", "😀", "\u00a0", "\u3164"]) add(ch);
	// ESC + 글자(Alt 조합)
	for (let c = 32; c < 127; c++) add(E + String.fromCharCode(c));
	add(E + E); add(E + "\x7f"); add(E + "\r"); add(E + "\t"); add(E + "\x08");
	// SS3·CSI 고정 시퀀스
	const finals = "ABCDEFHPQRSabcde";
	for (const f of finals) { add(`${E}O${f}`); add(`${E}[${f}`); add(`${E}[[${f}`); }
	for (let n = 1; n <= 30; n++) for (const t of ["~", "$", "^", "@"]) add(`${E}[${n}${t}`);
	for (const n of [1, 2, 3, 4, 5, 6, 7, 8]) for (let m = 1; m <= 16; m++) { add(`${E}[${n};${m}~`); }
	for (const f of "ABCDEFHPQRS") for (let m = 1; m <= 16; m++) { add(`${E}[1;${m}${f}`); add(`${E}[1;${m}:3${f}`); add(`${E}[1;${m}:2${f}`); }
	for (let n = 11; n <= 24; n++) for (let m = 1; m <= 9; m += 4) add(`${E}[${n};${m}~`);
	// kitty CSI-u
	const cps = [97, 98, 122, 65, 49, 48, 33, 47, 32, 13, 9, 27, 127, 8, 44, 46, 61, 45, 91, 93, 92, 59, 39, 96, 12593, 12622, 12641, 12643, 57399, 57400, 57409, 57410, 57411, 57412, 57413, 57414, 57415, 57344, 63743, 1105, 0x1f600, 57358, 57441, 0xd800];
	for (const cp of cps) {
		add(`${E}[${cp}u`);
		for (const m of [1, 2, 3, 4, 5, 6, 7, 8, 9, 65, 129, 130, 133, 193, 197]) {
			add(`${E}[${cp};${m}u`);
			add(`${E}[${cp};${m}:1u`); add(`${E}[${cp};${m}:2u`); add(`${E}[${cp};${m}:3u`); add(`${E}[${cp};${m}:4u`);
		}
		add(`${E}[${cp}:${cp + 1}u`); add(`${E}[${cp}:${cp + 1};2u`); add(`${E}[${cp}::${cp + 2}u`); add(`${E}[${cp}:${cp + 1}:${cp + 2};2u`); add(`${E}[${cp};;${cp}u`); add(`${E}[${cp};1;${cp}u`); add(`${E}[${cp};1;${cp}:${cp + 1}u`); add(`${E}[${cp};2;${cp}u`);
		add(`${E}[${cp}:;5u`); add(`${E}[${cp}::;5u`); add(`${E}[${cp};u`); add(`${E}[${cp};5:u`);
	}
	add(`${E}[u`); add(`${E}[;5u`); add(`${E}[99999999999u`); add(`${E}[97;4294967297u`); add(`${E}[97;0u`);
	// modifyOtherKeys
	for (const cp of [97, 65, 13, 9, 27, 127, 32, 8, 0x1f600, 44, 12593, 0x7f, 0x90, 0xd800]) for (const m of [1, 2, 3, 5, 6, 9, 129]) add(`${E}[27;${m};${cp}~`);
	add(`${E}[27;5;~`); add(`${E}[27;;97~`); add(`${E}[27;5;97;1~`);
	// 붙여넣기 표지·기타 쓰레기
	add(`${E}[200~`); add(`${E}[201~`); add(`${E}[200~${E}[97;5:3u`); add(`${E}[?1;2c`); add(`${E}]0;t\x07`); add(`${E}[<0;1;1M`);
	for (let i = 0; i < 400; i++) {
		const n = 1 + rng.int(7);
		let s = "";
		for (let j = 0; j < n; j++) s += rng.pick([E, "[", "O", ";", ":", "~", "u", "1", "2", "3", "5", "9", "a", "A", "\r", "\t", "한", "7", "$", "^", "?", "M", "<"]);
		add(s);
	}
	// ESC [ 비표준 (meta 래핑)
	add(`${E}${E}[A`); add(`${E}${E}[1;5C`); add(`${E}${E}OA`); add(`${E}${E}[97;5u`);

	// ── 키 ID 후보 ──
	const ids = new Set<string>();
	const base = [..."abcdefghijklmnopqrstuvwxyz0123456789", "`", "-", "=", "[", "]", "\\", ";", "'", ",", ".", "/", "!", "@", "#", "$", "%", "^", "&", "*", "(", ")", "_", "+", "|", "~", "{", "}", ":", "<", ">", "?", '"',
		"escape", "esc", "enter", "return", "tab", "space", "backspace", "delete", "insert", "clear", "home", "end", "pageUp", "pageDown", "up", "down", "left", "right", ..."f1,f2,f3,f4,f5,f6,f7,f8,f9,f10,f11,f12".split(",")];
	for (const b of base) {
		ids.add(b);
		for (const m of ["ctrl", "shift", "alt", "super"]) ids.add(`${m}+${b}`);
	}
	for (const b of ["a", "b", "c", "e", "r", "k", "enter", "tab", "backspace", "up", "left", "f5", "space", "delete", "home", "pageUp"]) {
		for (const m of ["ctrl+alt", "ctrl+shift", "shift+alt", "alt+shift", "shift+ctrl", "ctrl+super", "ctrl+alt+shift", "alt+super"]) ids.add(`${m}+${b}`);
	}
	const idList = [...ids];

	const rows: unknown[] = [];
	for (const d of data) {
		const row: unknown[] = [d];
		for (const kitty of [false, true]) {
			k.setKittyProtocolActive(kitty);
			const matched = idList.filter(id => k.matchesKey(d, id));
			row.push(k.parseKey(d) ?? null, matched);
		}
		k.setKittyProtocolActive(false);
		row.push(k.decodePrintableKey(d) ?? null, k.extractPrintableText(d) ?? null);
		const pk = k.parseKittySequence(d);
		row.push(pk ? [pk.codepoint, pk.shiftedKey ?? null, pk.baseLayoutKey ?? null, pk.modifier, pk.eventType ?? null] : null);
		k.setKittyProtocolActive(true);
		row.push(k.isKeyRelease(d), k.isKeyRepeat(d));
		k.setKittyProtocolActive(false);
		row.push(k.isKeyRelease(d), k.isKeyRepeat(d));
		rows.push(row);
	}
	out("keys", { ids: idList, rows });

	// parseKeyId / isKeyId
	const idInputs = ["ctrl+c", "Ctrl+C", " ctrl + c ", "ctrl++", "ctrl+plus", "plus", "+", "option+x", "meta+x", "cmd+k", "command+k", "ctrl+ctrl+a", "ctrl+alt+shift+super+a", "shift+tab", "pageup", "PageDown", "ctrl+pageup", "", " ", "ctrl+", "+a", "a+b", "ctrl+\x01", "esc", "ctrl+esc", "return", "ctrl+f13", "ctrl+f12", "super+alt+ctrl+shift+enter", "SHIFT+ENTER", "ctrl +  alt+x", "foo", "ctrl+Plus", "alt+plus", "ctrl+\t+a", "ctrl+ +a", "alt++", "++", "ctrl+++", "cmd+option+a", "\u00a0ctrl+a", "ｃtrl+a", "ctrl+한"];
	out("key_ids", idInputs.map(s => {
		const p = k.parseKeyId(s);
		return [s, p ? [p.keyId, p.modifiers, p.baseKey] : null, k.isKeyId(s)];
	}));
}
