//! 사용자 메시지 행동 지표. 원본 `packages/stats/src/user-metrics.ts`(순수 함수).
//!
//! JS 정규식과 다른 점을 맞춘 곳: `\b`·`\w`·`\d`는 ASCII(`(?-u:\b)`와 명시 클래스), `\s`는 JS 공백 집합(`WS`), `i` 플래그는 ASCII 대소문자만 접는다.
//! 역참조(`</\1>`)·뒤보기(`(?<=…)`)·JS `m` 플래그의 줄 끝 문자 집합(`\n \r \u2028 \u2029`)이 필요한 식은 `fancy-regex`로 쓴다.
//! 글자 수(`chars`)는 JS `String.length`(UTF-16 코드 유닛)다.

use super::quick_lane::js_trim;
use fancy_regex::Regex as Fancy;
use regex::Regex;
use std::sync::LazyLock;

/// 메시지 하나의 지표.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct UserMessageMetrics {
    pub chars: i64,
    pub words: i64,
    pub yelling: i64,
    pub profanity: i64,
    pub anguish: i64,
    pub negation: i64,
    pub repetition: i64,
    pub blame: i64,
}

/// 원본 `PROFANITY`(욕설·공격적 어휘, 단어 경계·대소문자 무시).
const PROFANITY: &[&str] = &[
    "fuck", "fucks", "fucked", "fucking", "fuckin", "fucker", "fuckers", "fuckup", "fuckups", "fuckhead", "fuckheads", "fuckface", "fuckwit",
    "fuckwits", "fucktard", "fuckery", "fuckoff", "motherfucker", "motherfuckers", "motherfucking", "clusterfuck", "ratfuck", "unfuck", "fk", "fks",
    "fking", "fkin", "fker", "fck", "fcks", "fcking", "fckin", "fcker", "fuk", "fuking", "fukin", "eff", "effs", "effed", "effing", "frick", "fricks",
    "fricked", "fricking", "frickin", "freaking", "freakin", "freaked", "shit", "shits", "shat", "shitty", "shittier", "shittiest", "shite", "shites",
    "shited", "shitting", "shitter", "shitters", "shithead", "shitheads", "shitshow", "shitstorm", "shitstain", "shitfaced", "shitload", "shitbag",
    "shitcan", "shitcanned", "shitpost", "shitposting", "bullshit", "bullshits", "bullshitting", "bullshitter", "horseshit", "batshit", "dogshit",
    "dipshit", "jackshit", "dumbshit", "holyshit", "damn", "damns", "damned", "damning", "dammit", "goddamn", "goddamned", "goddamnit", "goddammit",
    "darn", "darns", "darned", "darnit", "dang", "danged", "dangit", "hell", "hells", "heck", "hecks", "heckin", "gosh", "blast", "blasted", "bloody",
    "bollocks", "bollox", "crap", "craps", "crappy", "crappier", "crappiest", "crapped", "crapping", "crapload", "crapshoot", "crapola", "piss",
    "pisses", "pissed", "pissing", "pisser", "pisspoor", "pisstake", "pisshead", "ass", "asses", "asshole", "assholes", "asshat", "asshats",
    "asswipe", "asswipes", "assclown", "assbag", "asskisser", "dumbass", "dumbasses", "jackass", "jackasses", "smartass", "smartasses", "badass",
    "badasses", "lazyass", "fatass", "hardass", "halfass", "halfassed", "arse", "arsed", "arsehole", "arseholes", "arsewipe", "bitch", "bitches",
    "bitched", "bitching", "bitchy", "bitchier", "bitchiest", "sonofabitch", "biatch", "biotch", "cunt", "cunts", "cunty", "cuntish", "twat", "twats",
    "twatty", "bastard", "bastards", "dick", "dicks", "dickhead", "dickheads", "dickish", "dickwad", "dickwads", "dickface", "dickbag", "prick",
    "pricks", "prickish", "cock", "cocks", "cocky", "cockier", "cockiest", "cockhead", "cockblock", "cocksucker", "cocksuckers", "knob", "knobhead",
    "knobheads", "knobend", "wanker", "wankers", "wankery", "tosser", "tossers", "jerkoff", "jerkoffs", "douche", "douches", "douchebag",
    "douchebags", "douchey", "scumbag", "scumbags", "scum", "sleazebag", "sleazeball", "slimeball", "lowlife", "lowlifes", "deadbeat", "idiot",
    "idiots", "idiotic", "idiocy", "stupid", "stupider", "stupidest", "stupidity", "moron", "morons", "moronic", "imbecile", "imbeciles", "retard",
    "retards", "retarded", "dumb", "dumber", "dumbest", "dumbo", "dummy", "dummies", "fool", "fools", "foolish", "foolery", "clown", "clowns",
    "clownish", "buffoon", "buffoons", "simpleton", "halfwit", "halfwits", "nitwit", "nitwits", "dimwit", "dimwits", "dolt", "dolts", "doltish",
    "knucklehead", "knuckleheads", "blockhead", "blockheads", "lamebrain", "airhead", "airheads", "scatterbrain", "numbnuts", "numbskull", "numpty",
    "numpties", "muppet", "muppets", "pillock", "pillocks", "plonker", "plonkers", "prat", "prats", "berk", "berks", "ninny", "ninnies", "dingbat",
    "dingbats", "putz", "putzes", "schmuck", "schmucks", "jerk", "jerks", "jerkface", "git", "gits", "sod", "sodding", "bugger", "buggered", "hate",
    "hated", "hates", "hating", "hateful", "suck", "sucks", "sucked", "sucking", "sucky", "suckage", "trash", "trashy", "trashed", "garbage", "crud",
    "crudded", "this is garbage / pointless", "useless", "pointless", "horrible", "awful", "worthless", "ridiculous", "nonsense", "jesus", "christ",
    "jeez", "jeezus", "sheesh", "godsake", "wtf", "wth", "wtaf", "stfu", "gtfo", "omfg", "omg", "ffs", "jfc", "kys", "fml", "smh", "smdh", "smfh",
    "idgaf", "idfc", "lmfao", "fubar", "snafu", "ugh", "ughh", "ughhh", "urgh", "argh", "arghh", "arghhh", "arrgh", "blah", "bleh", "meh", "yikes",
    "yeesh", "oof", "gah", "gahh", "grr", "grrr", "grrrr",
];

/// JS `\s` 집합(`\s`·`\S` 대신 쓴다).
const WS: &str = r"\t\n\x0b\x0c\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
/// JS `m` 플래그에서 `^`·`$`가 줄 경계로 보는 문자.
const EOL: &str = r"\n\r\u{2028}\u{2029}";
const B: &str = r"(?-u:\b)";
/// `fancy-regex`는 인라인 `(?-u:)`를 못 쓴다: ASCII `\b`를 뒤보기·앞보기로 쓴다.
const FB: &str = r"(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))";
const APOS: &str = "['\u{2019}]";

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap_or_else(|e| panic!("정규식 {p}: {e}"))
}
fn fre(p: &str) -> Fancy {
    Fancy::new(p).unwrap_or_else(|e| panic!("정규식 {p}: {e}"))
}

/// `i` 플래그. 유니코드 대소문자 접기라 `K`(U+212A)·`ſ`(U+017F)도 `k`·`s`와 맞는 점이 JS와 다르다(영향이 사실상 없다).
fn ci(p: &str) -> String {
    format!("(?i:{p})")
}

/// 단어 경계로 감싼 대소문자 무시 식.
fn word(p: &str) -> String {
    format!("{B}{}{B}", ci(p))
}

static PROFANITY_RE: LazyLock<Regex> = LazyLock::new(|| re(&word(&format!("(?:{})", PROFANITY.join("|")))));
static SENTENCE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[^.!?\n]+"));
static LETTER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\p{L}"));
static UPPER_LETTER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\p{Lu}"));
static DRAMA_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[!?][!?1]{2,}"));
static WORD_RE: LazyLock<Regex> = LazyLock::new(|| re(&format!("[^{WS}]+")));
/// 원본 `ANGUISH_PATTERNS`: 진짜 늘어짐이 있는 감탄사만.
const ANGUISH_PATTERNS: &[&str] = &["no{3,}", "a+h{2,}", "u+g+h{2,}", "a+r+g+h+", "st+o{3,}p+", "w+h+y{3,}", "f+u{3,}c*k*", "wtf{3,}", "o+m+g{2,}", "ye+s{3,}", "g+o+d{3,}", "br+u+h{2,}"];
static ANGUISH_RE: LazyLock<Regex> = LazyLock::new(|| re(&word(&format!("(?:{})", ANGUISH_PATTERNS.join("|")))));
static DUDE_RE: LazyLock<Regex> = LazyLock::new(|| re(&word("dude")));
static ELLIPSIS_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\.{2,}"));
/// 맨 앞(전체 문자열 시작, `m` 플래그 없음)의 `no|nope|nah|nvm|wrong|incorrect`.
static NEGATION_LEAD_RE: LazyLock<Regex> = LazyLock::new(|| re(&format!("^[ \\t]*{}{B}", ci("(?:no|nope|nah|nvm|wrong|incorrect)"))));
static NEGATION_PHRASE_RE: LazyLock<Regex> = LazyLock::new(|| {
    let sp = format!("[{WS}]+");
    re(&word(&format!("(?:that{APOS}?s{sp}not{sp}(?:what|right|it)|not{sp}what{sp}i{sp}(?:meant|asked|said|wanted))")))
});
static REPETITION_RECALL_RE: LazyLock<Regex> = LazyLock::new(|| {
    let sp = format!("[{WS}]+");
    re(&word(&format!("(?:(?:like|as){sp}i{sp}(?:said|told{sp}you|asked)|i{sp}(?:meant|said|told{sp}you|asked{sp}you|already{sp}(?:said|told|did|asked|wrote)))")))
});
static REPETITION_STILL_RE: LazyLock<Regex> = LazyLock::new(|| {
    let sp = format!("[{WS}]+");
    re(&word(&format!("still{sp}(?:doesn{APOS}?t|doesnt|isn{APOS}?t|isnt|not|broken|wrong|fails|failing|the{sp}same|same)")))
});
static BLAME_YOU_RE: LazyLock<Regex> = LazyLock::new(|| {
    let sp = format!("[{WS}]+");
    re(&word(&format!("you{sp}(?:didn{APOS}?t|did{sp}not|broke|missed|forgot|keep|always|never|still|ignored)")))
});
/// 문장 첫머리의 `stop <동사>ing` 명령형(JS `m` 플래그: 줄 경계는 `EOL` 문자 뒤).
static BLAME_STOP_RE: LazyLock<Fancy> = LazyLock::new(|| fre(&format!("(?:^|(?<=[{EOL}.!?]))[{WS}]*{}[{WS}]+[A-Za-z0-9_]+{}{FB}", ci("stop"), ci("ing"))));

static FENCED_CODE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)```.*?```"));
static XML_TAG_PAIR_RE: LazyLock<Fancy> = LazyLock::new(|| fre(&format!("(?s)<([A-Za-z][A-Za-z0-9_-]*){FB}[^>]*>.*?</\\1>")));
static XML_TAG_BARE_RE: LazyLock<Regex> = LazyLock::new(|| re(&format!("</?[A-Za-z][A-Za-z0-9_-]*{B}[^>]*/?>")));
static INLINE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"`[^`\n]*`"));
static URL_RE: LazyLock<Regex> = LazyLock::new(|| re(&format!("{B}{}://[^{WS}]+", ci("https?"))));
static FILE_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| re(&format!("(^|[{WS}])@[A-Za-z0-9_./-]+")));
static QUOTE_LINE_RE: LazyLock<Fancy> = LazyLock::new(|| fre(&format!("(?:^|(?<=[{EOL}]))[ \\t]*>[^{EOL}]*")));
static IMAGE_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\[Image #[0-9]+\]"));
static ANSI_ESCAPE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\x1b\[[0-9;]*[A-Za-z]"));

const YELLING_MIN_LETTERS: i64 = 4;
const YELLING_THRESHOLD: f64 = 0.5;
/// 이만큼 이상의 산문 줄이면 0점(잘 짜인 프롬프트는 분노가 아니다).
const MAX_PROSE_LINES: usize = 3;

fn count(text: &str, re: &Regex) -> i64 {
    re.find_iter(text).count() as i64
}

fn fcount(text: &str, re: &Fancy) -> i64 {
    re.find_iter(text).filter(|m| m.is_ok()).count() as i64
}

/// 대문자 글자가 절반을 넘는 문장 수(글자가 4개 미만인 문장은 센다 않는다).
fn count_yelling_sentences(text: &str) -> i64 {
    let mut total = 0;
    for m in SENTENCE_RE.find_iter(text) {
        let sentence = m.as_str();
        let letters = count(sentence, &LETTER_RE);
        if letters >= YELLING_MIN_LETTERS {
            let upper = count(sentence, &UPPER_LETTER_RE);
            if upper as f64 / letters as f64 > YELLING_THRESHOLD {
                total += 1;
            }
        }
    }
    total
}

/// 코드·XML·URL·파일 언급·인용 줄을 걷어낸다(걷은 자리는 줄바꿈 또는 공백이라 줄 수가 이웃과 섞이지 않는다).
fn strip_structured_content(text: &str) -> String {
    let t = FENCED_CODE_RE.replace_all(text, "\n").into_owned();
    let t = XML_TAG_PAIR_RE.replace_all(&t, "\n").into_owned();
    let t = XML_TAG_BARE_RE.replace_all(&t, " ").into_owned();
    let t = INLINE_CODE_RE.replace_all(&t, " ").into_owned();
    let t = URL_RE.replace_all(&t, " ").into_owned();
    let t = FILE_MENTION_RE.replace_all(&t, "$1 ").into_owned();
    let t = QUOTE_LINE_RE.replace_all(&t, "").into_owned();
    let t = IMAGE_MARKER_RE.replace_all(&t, " ").into_owned();
    ANSI_ESCAPE_RE.replace_all(&t, "").into_owned()
}

fn count_non_empty_lines(text: &str) -> usize {
    text.split('\n').filter(|l| !js_trim(l).is_empty()).count()
}

/// 원본 `computeUserMessageMetrics`. 빈 문자열·공백뿐이면 모두 0.
pub fn compute(text: &str) -> UserMessageMetrics {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return UserMessageMetrics::default();
    }
    let chars = trimmed.encode_utf16().count() as i64;
    let words = count(trimmed, &WORD_RE);
    let prose_full = strip_structured_content(trimmed);
    let prose = js_trim(&prose_full);
    if prose.is_empty() || count_non_empty_lines(prose) >= MAX_PROSE_LINES {
        return UserMessageMetrics { chars, words, ..Default::default() };
    }
    let anguish = count(prose, &DRAMA_RE) + count(prose, &ANGUISH_RE) + count(prose, &DUDE_RE) + count(prose, &ELLIPSIS_RE);
    let negation = count(prose, &NEGATION_LEAD_RE) + count(prose, &NEGATION_PHRASE_RE);
    let repetition = count(prose, &REPETITION_RECALL_RE) + count(prose, &REPETITION_STILL_RE);
    let blame = count(prose, &BLAME_YOU_RE) + fcount(prose, &BLAME_STOP_RE);
    UserMessageMetrics { chars, words, yelling: count_yelling_sentences(prose), profanity: count(prose, &PROFANITY_RE), anguish, negation, repetition, blame }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// 원본 `computeUserMessageMetrics`를 bun으로 돌린 결과(`parity/gen_user_metrics_cases.ts`)와 모든 사례가 같다.
    #[test]
    fn 원본_지표와_같다() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../parity/fixtures/user_metrics_cases.json");
        let Ok(text) = std::fs::read_to_string(path) else { return };
        let cases: Vec<Value> = serde_json::from_str(&text).unwrap();
        let mut bad = Vec::new();
        for case in &cases {
            let input = case["text"].as_str().unwrap();
            let e = &case["expected"];
            let got = compute(input);
            let want = UserMessageMetrics {
                chars: e["chars"].as_i64().unwrap(),
                words: e["words"].as_i64().unwrap(),
                yelling: e["yelling"].as_i64().unwrap(),
                profanity: e["profanity"].as_i64().unwrap(),
                anguish: e["anguish"].as_i64().unwrap(),
                negation: e["negation"].as_i64().unwrap(),
                repetition: e["repetition"].as_i64().unwrap(),
                blame: e["blame"].as_i64().unwrap(),
            };
            if got != want {
                bad.push(format!("{input:?}\n  got  {got:?}\n  want {want:?}"));
            }
        }
        assert!(bad.is_empty(), "{}개 불일치:\n{}", bad.len(), bad.iter().take(8).cloned().collect::<Vec<_>>().join("\n"));
    }

    #[test]
    fn 빈_문자열은_모두_0() {
        assert_eq!(compute("  \n "), UserMessageMetrics::default());
    }
}
