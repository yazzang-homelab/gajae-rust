"""`/model` 프리셋 첫 화면(원본 viewMode `presets`) 원본 대 gjcn 화면 대조.

사례마다 같은 키를 두 실행 파일에 보내고, 단계마다 화면 끝부분(프리셋 첫 화면이 열려 있으면 `Model presets` 줄부터)을
색 포함으로 잡아 비교한다. 원본 화면은 그리기 경쟁으로 흔들릴 수 있어 다른 사례는 한 번 더 돌려 두 번 다 다를 때만 실패로 친다.

실행(작업 slice·tmux 격리 안에서):
  timeout 3000 systemd-run --scope --quiet --collect --slice=gjcn-work.slice --unit=gjc-probe-preset-$$ -- \
      gjcn/tools/slice/tmux-sandbox python3 -B parity/preset_landing_probe.py [--only 사례,사례]
TUI_PROBE_SOCK·TUI_PROBE_PORT로 다른 탐침과 소켓·포트를 나눈다(기본 preset·18841).
원격 프리셋 레지스트리(원본은 시작할 때 받아 온다, gjcn은 받기 미이식)는 끈다: GJC_MODEL_PRESET_REGISTRY_DISABLED=1.
"""
import os
import re
import subprocess
import sys
import time

os.environ.setdefault("TUI_PROBE_SOCK", "preset")
os.environ.setdefault("TUI_PROBE_PORT", "18841")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tui_screen_probe as P  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXES = (("orig", f"{ROOT}/.orig/gjc-0.20.0"), ("rust", f"{ROOT}/gjcn/target/debug/gjcn"))
BASE_MODELS = P.SEED_MODELS
MINE = "profiles:\n  mine:\n    display_name: My Mock\n    required_providers: [mock]\n    model_mapping:\n      default: mock/m\n      executor: mock/m\n"
MIXED = (
    "profiles:\n  mine:\n    display_name: My Mock\n    required_providers: [mock]\n    model_mapping:\n"
    "      default: mock/m\n      executor: anthropic/claude-sonnet-5-5\n      planner: anthropic/claude-opus-5-5:medium\n"
)
ANTH = {"ANTHROPIC_API_KEY": "sk-probe"}

# (이름, 덧붙일 models.yml, 환경, 단계). 단계: `k:키,키` 키 누름, `t:글` 글 입력.
CASES = [
    # 첫 화면 → CUSTOM 펼치기 → 미리보기 → 범위 메뉴 → 기본으로 → 다시 열면 (current)·Already saved·Current 줄
    ("custom_default", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down;k:Enter;t:/model;k:Enter"),
    # 이 세션에만 켜기(`Model profile:`)
    ("custom_session", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Enter"),
    # 로그인 안내(✗ CODEX에서 Enter)·Right/Left 펼치기·Esc 단계적 물러나기
    ("login_hint_esc", MINE, {}, "t:/model;k:Enter;k:Enter;k:Right;k:Down;k:Enter;k:Escape;k:Left;k:Enter;k:Up;k:Enter;k:Escape;k:Escape"),
    # 글자를 치면 모델 보기로 넘어가 검색 씨앗이 된다
    ("printable_seed", MINE, {}, "t:/model;k:Enter;t:m;k:Escape"),
    # Image Role → 이미지 모델만, Browse all models → 모델 보기
    ("image_browse", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up;k:Enter;k:Escape;t:/model;k:Enter;k:Up;k:Enter;k:Escape"),
    # 스마트 라우팅으로 들어갔다 Esc로 첫 화면(스마트 라우팅 줄)으로 돌아오기
    ("smart_routing_back", MINE, {}, "t:/model;k:Enter;k:Up,Up;k:Enter;k:Escape;k:Escape"),
    # 내장 프리셋(Claude Opus): 적용 뒤 Current·DEFAULT 사고 단계, 위임 정책(`--model` 기본과 다른 공급자 없음)에 따른 상태줄 %
    ("builtin_claude", MINE, ANTH, "t:/model;k:Enter;k:Down,Down,Down,Down,Down;k:Enter;k:Down;k:Enter;k:Down;k:Enter;k:Enter;k:Enter;t:/model;k:Enter;k:Escape;t:/context;k:Enter"),
    # 일꾼 역할을 다른 공급자로 둔 프리셋: `task`가 활성으로 올라와 상태줄·/context의 도구 몫이 커진다(원본 syncEagerDelegation)
    ("eager_tools", MIXED, ANTH, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Enter;t:/context;k:Enter"),
    # 사용자 프리셋 만들기 마법사: 빈 id·형식 오류(입력이 비워짐)·중복 id(저장 실패, 낸 id가 남음)·Esc
    ("create_errors", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up;k:Enter;k:Enter;t:Bad Id;k:Enter;t:mine;k:Enter;k:Escape"),
    # 만들기 성공: 상태 문구, models.yml 전체 재직렬화(키 차례), 다시 열면 CUSTOM 묶음과 Already saved
    ("create_ok", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up;k:Enter;t:my-fast.coder_1;k:Enter;t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter"),
    # 이름 바꾸기: 한 줄 입력(처음 값 = 지금 표시 이름), 성공 문구, 다시 열면 새 이름
    ("rename", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down,Down;k:Enter;t: Two;k:Enter;t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter"),
    # 빈 이름 오류(Error 줄)와 Esc 취소 문구
    ("rename_empty_cancel", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down,Down;k:Enter;k:C-u;k:Enter;t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down,Down;k:Enter;k:Escape"),
    # 지우기: 확인 상자에서 No(취소 문구) 뒤 Yes(지운 문구, profiles 키가 빠진 models.yml), 다시 열면 CUSTOM이 없다
    ("delete", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down,Down,Down;k:Enter;k:Down;k:Enter;t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down,Down,Down;k:Enter;k:Enter;t:/model;k:Enter"),
    # 이 세션에 켜 둔 프리셋은 지울 수 없다(ModelProfileReplacementRequiredError)
    ("delete_active", MINE, {}, "t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Enter;t:/model;k:Enter;k:Up,Up,Up,Up,Up;k:Enter;k:Down;k:Enter;k:Enter;k:Down,Down,Down;k:Enter;k:Enter"),
]

ANSI = re.compile(r"\x1b\[[0-9;]*m")


def screen(s):
    raw = s.cap(color=True)
    lines = [l.rstrip() for l in raw.split("\n") if ANSI.sub("", l).strip()]
    plain = [ANSI.sub("", l) for l in lines]
    marks = [i for i, l in enumerate(plain) if l.startswith("Model presets")]
    start = marks[-1] if marks else max(0, len(lines) - 14)
    return [l.replace("tui-probe-preset-orig", "tui-probe-preset-X").replace("tui-probe-preset-rust", "tui-probe-preset-X") for l in lines[start:start + 45]]


def run(label, exe, extra, env, steps):
    P.SEED_MODELS = BASE_MODELS + extra
    for k in ("ANTHROPIC_API_KEY",):
        os.environ.pop(k, None)
    os.environ.update(env)
    os.environ["GJC_MODEL_PRESET_REGISTRY_DISABLED"] = "1"
    P.tm("kill-server")
    time.sleep(0.3)
    s = P.Session(label, exe, 160, 50)
    time.sleep(10)
    shots = []
    for step in steps.split(";"):
        kind, _, val = step.partition(":")
        if kind == "k":
            s.keys(*val.split(","))
        elif kind == "t":
            s.keys("-l", val)
        time.sleep(2.5)
        shots.append((step, screen(s)))
    # 끝난 뒤의 models.yml(만들기·이름 바꾸기·지우기가 파일 전체를 다시 쓴다).
    try:
        with open(f"{s.home}/agent/models.yml") as f:
            shots.append(("models.yml", f.read().split("\n")))
    except OSError as e:
        shots.append(("models.yml", [repr(e)]))
    P.tm("kill-server")
    return shots


def compare(name, extra, env, steps):
    shots = {label: run(label, exe, extra, env, steps) for label, exe in EXES}
    bad = []
    for (step, o), (_, r) in zip(shots["orig"], shots["rust"]):
        if o != r:
            bad.append((step, o, r))
    return bad


def main():
    only = None
    if "--only" in sys.argv:
        only = set(sys.argv[sys.argv.index("--only") + 1].split(","))
    out = f"{ROOT}/parity/out/preset_landing"
    os.makedirs(out, exist_ok=True)
    mock = subprocess.Popen([sys.executable, f"{ROOT}/parity/tui_mock.py", str(P.PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    passed = 0
    try:
        for name, extra, env, steps in CASES:
            if only and name not in only:
                continue
            bad = compare(name, extra, env, steps)
            if bad:
                # 원본 그리기 경쟁: 한 번 더 돌려 두 번 다 다르면 실패.
                bad = compare(name, extra, env, steps)
            if bad:
                with open(f"{out}/{name}.diff", "w") as f:
                    for step, o, r in bad:
                        f.write(f"##### {step}\n--- orig\n" + "\n".join(o) + "\n--- rust\n" + "\n".join(r) + "\n")
                print(f"FAIL {name}: {len(bad)}단계 다름 ({bad[0][0]} 부터) -> {out}/{name}.diff")
            else:
                passed += 1
                print(f"PASS {name}")
    finally:
        mock.kill()
    total = sum(1 for c in CASES if not only or c[0] in only)
    print(f"{passed}/{total}")
    sys.exit(0 if passed == total else 1)


if __name__ == "__main__":
    main()
