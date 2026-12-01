// 원본 `packages/stats/src/user-metrics.ts`의 computeUserMessageMetrics를 손으로 쓴 문장과 무작위 조합에 돌려
// `fixtures/user_metrics_cases.json`([{text, expected}])로 쓴다. Rust `subcmd::stats_metrics` 시험이 읽는다. 실행: `bun parity/gen_user_metrics_cases.ts`.
import { computeUserMessageMetrics } from "../upstream/packages/stats/src/user-metrics.ts";

const fixed = [
	"", "   ", "hello world", "WHAT THE HELL IS THIS?!!!", "noooo why is this broken", "no, that's not what I meant",
	"That’s not right. you didn’t read it", "I said it already... still doesn't work", "like i said, still not working",
	"stop breaking things. Stop doing that!", "\nstop making it worse", "text\n> quoted fuck\nreal line", "```\nfuck fuck\n```\nok shit",
	"<think>damn it</think> hmm", "<a>x</a><b>stupid", "see https://example.com/fuck and @src/shit.ts please", "[Image #1] wtf is this",
	"\u001b[31mdamn\u001b[0m this", "one\ntwo\nthree\nfour", "a\nb\ndude", "DUDE!!! WHYYYY?!?!?!111", "Ok.", "OK THIS IS FINE. ok fine.",
	"ÄÖÜ ÄÖÜ ÄÖÜ", "한글 욕설 없음 damn", "stop\u2028stopping now", "line\r\n> quote\r\nstop yelling", "wrong", "Nope.", "nobody", "NOW", "incorrect answer",
	"ahhhh, uuugh, argh, stooop, fuuuck, omggg, yessss, goddd, bruhh", "x\u00a0still\u00a0broken", "\ufeffno way", "dude\u2029dude", "I asked you twice. i asked bob.",
	"you always, you never, you keep, you did not", "  leading space no", "hell hello shell", "ass class assume", "Heck! jesus christ",
];
const vocab = ["no", "nope", "dude", "fuck", "SHIT", "damn it", "...", "!!!", "?!?", "stop it", "stopping", "you didn't", "i said", "still broken", "that's not what i meant",
	"WHY", "noooo", "argh", "\n", "\n> q", "`code`", "```x```", "<t>y</t>", "@a/b.c", "https://x.y", "[Image #2]", "ok", "hello", "the", "wrong", "OMG", "ÉCOLE", "ß", "\t", "\r\n"];
let seed = 12345;
const rnd = () => ((seed = (seed * 1103515245 + 12345) & 0x7fffffff) / 0x7fffffff);
const cases: string[] = [...fixed];
for (let i = 0; i < 600; i++) {
	const n = 1 + Math.floor(rnd() * 9);
	let s = "";
	for (let j = 0; j < n; j++) s += vocab[Math.floor(rnd() * vocab.length)] + (rnd() < 0.8 ? " " : "");
	cases.push(s);
}
const out = cases.map(text => ({ text, expected: computeUserMessageMetrics(text) }));
await Bun.write(new URL("./fixtures/user_metrics_cases.json", import.meta.url), `${JSON.stringify(out)}\n`);
console.log(out.length);
