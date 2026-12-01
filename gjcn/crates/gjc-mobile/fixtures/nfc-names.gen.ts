// 원본 `bridge/src/uploads.ts`의 `safeFileName`으로 기대값을 만든다.
// 실행: GJCM_BRIDGE_SRC=<gajae-mobile>/bridge/src bun nfc-names.gen.ts > nfc-names.json
const { safeFileName: safe } = await import(`${process.env.GJCM_BRIDGE_SRC}/uploads.ts`);
const nfd = (s: string) => s.normalize("NFD");
const names = [
	nfd("보고서 최종.pdf"), nfd("한글과 받침 값.txt"), nfd("café résumé.docx"), nfd("Ångström.md"), nfd("Việt Nam ngữ.txt"),
	nfd("ñandú.png"), nfd("Ελληνικά άέή.txt"), nfd("й ё.txt"), nfd("がぎぐ パピプ.txt"), "e\u0301\u0323x.txt", "a\u0323\u0301.txt",
	"q\u0307\u0323.txt", "\u1e9b\u0323.txt", "\u212b.txt", "\u2126.txt", "\ufb01le.txt", "\u0958.txt", "\u0f43.txt",
	"\u1100\u1161\u11a8\u1100\u1161.txt", "\uac00\u11a8.txt", "\u1100\u1161\u1161.txt", "\ud55c\u1100\u1173\u11af", "A\u030a\u0301", "\u0041\u0308\u0304",
	nfd("dir/하위/파일.txt"), "\u00e9".repeat(130), nfd("가").repeat(70), "x\u0301".repeat(125), "😀\u0301.txt", "\u0b47\u0b3e.txt", "\u09c7\u09be.txt", "\u0dd9\u0dcf.txt",
	"\u1b05\u1b35.txt", "\u110b\u1175\u11bc\u110b\u1165 English mix.TXT", "plain ascii.txt",
];
console.log(JSON.stringify(names.map(n => [n, safe(n)]), null, 1));
