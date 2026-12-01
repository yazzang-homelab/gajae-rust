"""파일 기반 슬래시 명령(`commands/*.md`)·프롬프트 템플릿(`prompts/*.md`) 대조(원본 gjc 0.20.0 ↔ gjcn).

원본 `extensibility/slash-commands.ts`의 `loadSlashCommands`·`expandSlashCommand`, `config/prompt-templates.ts`의
`loadPromptTemplates`·`expandPromptTemplate`, 내장 `/init`(`prompts/agents/init.md`). 격리된 HOME에 명령 파일을 두고
TUI에 입력한 뒤 ① 자동완성 화면 ② 모의 서버가 받은 사용자 글(펼친 결과)을 견준다.

실행: `tmux-sandbox python3 -B parity/file_command_probe.py [--only a,b]`(gjcn-work.slice 안에서).
"""
import json, os, re, sys

sys.path.insert(0, os.path.dirname(__file__))
import tui_screen_probe as P
import tui_slash_probe as T

ORIG = "/root/tmp/gjc-native/.orig/gjc-0.20.0"
RUST = "/root/tmp/gjc-native/gjcn/target/debug/gjcn"
LOG = "/tmp/file-command-probe-mock.jsonl"
# 스킬 경로(`Skill: …/SKILL.md`)에 든 탐침 폴더 이름(orig·rust)을 지운다.
PROBE_DIR = re.compile(r"/tmp/tui-probe-[a-z0-9]+-(orig|rust)")

P.SEED_FILES = {
    "home/agent/commands/greet.md": "---\ndescription: 인사하는 명령\n---\nHello $1, all=[$ARGUMENTS] tail=[$@[2]] one=[$@[2:1]]\n",
    "home/agent/commands/plain.md": "Plain body without placeholders\nsecond line\n",
    "work/.gjc/commands/sub/deep.md": "Deep second={{arg 2}} all={{arguments}}\n",
    "work/.gjc/commands/plain.md": "Project plain wins\n",
    "work/.agents/commands/agentcmd.md": "---\ndescription: agents 디렉터리 명령\n---\nFrom agents $1\n",
    "work/.opencode/commands/oc.md": "---\nname: ocrenamed\ndescription: opencode 명령\n---\nOpencode $ARGUMENTS\n",
    "home/agent/prompts/tpl.md": "---\ndescription: 사용자 템플릿\n---\nTemplate one=$1\n",
    "work/.gjc/prompts/x/ptpl.md": "Project template {{ARGUMENTS}}\n",
    "work/.gjc/skills/demo/SKILL.md": "---\nname: demo\ndescription: 시험용 스킬 하나\n---\nDemo skill body line\n",
    "work/.gjc/skills/demo2/SKILL.md": "---\nname: demo2\ndescription: 시험용 스킬 둘\n---\nSecond skill body\n",
}

SCENARIOS = [
    ("list-greet", ["TS:/gre", "W:1", "S:"]),
    ("list-plain", ["TS:/pla", "W:1", "S:"]),
    ("list-deep", ["TS:/sub", "W:1", "S:"]),
    ("list-agents", ["TS:/agentc", "W:1", "S:"]),
    ("list-oc", ["TS:/ocr", "W:1", "S:"]),
    ("list-tpl", ["TS:/tpl", "W:1", "S:"]),
    ("list-init", ["TS:/ini", "W:1", "S:"]),
    ("greet", ['/greet Bob "Big X" c', "W:3", "S:"]),
    ("plain", ["/plain a b", "W:3", "S:"]),
    ("deep", ["/sub:deep one two", "W:3", "S:"]),
    ("agentcmd", ["/agentcmd zz", "W:3", "S:"]),
    ("oc", ["/ocrenamed q r", "W:3", "S:"]),
    ("tpl", ["/tpl t1 t2", "W:3", "S:"]),
    ("ptpl", ["/ptpl p q", "W:3", "S:"]),
    ("init", ["/init", "W:3"]),
    ("unknown", ["/nosuchcmd x", "W:3", "S:"]),
    # 스킬 명령(`/skill:이름`): 자동완성·호출·연쇄·문장 속 호출·모르는 스킬
    ("list-skill", ["TS:/skill:de", "W:1", "S:"]),
    ("skill", ["/skill:demo hello world 천천히", "W:4", "S:"]),
    ("skill-chain", ["/skill:demo a /skill:demo2 b 천천히", "W:5", "S:"]),
    ("skill-inline", ["please /skill:demo now 천천히", "W:4", "S:"]),
    ("skill-expand", ["/skill:demo hello 천천히", "W:4", "K:C-o", "W:1", "S:"]),
    ("skill-unknown", ["/skill:nope x", "W:3", "S:"]),
]


def said(log):
    out = []
    for line in open(log) if os.path.exists(log) else []:
        r = json.loads(line)
        if r.get("kind") == "title":
            continue
        out.append(PROBE_DIR.sub("<probe>", r.get("said_head", "")))
    return out


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    total = ok = 0
    report = {}
    for name, steps in SCENARIOS:
        if only and name not in only:
            continue
        res = {}
        for label, exe in (("orig", ORIG), ("rust", RUST)):
            caps, eff = T.run(label, exe, steps, LOG)
            res[label] = ([json.loads(PROBE_DIR.sub("<probe>", json.dumps(T.norm(c), ensure_ascii=False))) for c in caps], said(LOG) + [PROBE_DIR.sub("<probe>", json.dumps(eff.get("entries"), ensure_ascii=False))])
        report[name] = res
        for i, (a, b) in enumerate(zip(res["orig"][0], res["rust"][0])):
            total += 1
            ok += a == b
        total += 1
        ok += res["orig"][1] == res["rust"][1]
        same_caps = res["orig"][0] == res["rust"][0]
        print(f"{name}: 화면 {'같음' if same_caps else '다름'} 요청 {'같음' if res['orig'][1] == res['rust'][1] else '다름'}")
    json.dump(report, open("/tmp/file-command-probe.json", "w"), ensure_ascii=False, indent=1)
    print(f"합계 일치 {ok}/{total}")


if __name__ == "__main__":
    main()
