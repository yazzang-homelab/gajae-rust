#!/usr/bin/env python3
"""세션 호스트의 와이어를 견준다: 같은 대본(프레임 차례)을 호스트에 보내고 받은 프레임을 그대로 적는다.

    host_probe.py <결과 파일> <씨앗 HOME> <띄울 명령…>      호스트를 띄우고 대본을 돌린다
    host_probe.py --queue <결과 파일> <씨앗 HOME> <띄울 명령…>  둘째 대본(도는 중에 넣은 프롬프트, 지켜보는 연결)
    host_probe.py --controls <결과 파일> <씨앗 HOME> <띄울 명령…>  셋째 대본(브리지가 쓰는 제어·조회)
    host_probe.py --images <결과 파일> <씨앗 HOME> <띄울 명령…>    넷째 대본(이미지 업로드 제어와 이미지 프롬프트)
    host_probe.py --bridge <결과 파일> <씨앗 HOME> <띄울 명령…>    다섯째 대본(브리지가 쓰는 나머지 제어·조회)
    host_probe.py --permission <결과 파일> <씨앗 HOME> <띄울 명령…>  여섯째 대본(도구 허락: 모드·채널·요청·응답)
    host_probe.py --goal <결과 파일> <씨앗 HOME> <띄울 명령…>       일곱째 대본(목표 모드: 제어와 이어가기)
    host_probe.py --skill <결과 파일> <씨앗 HOME> <띄울 명령…>      스킬 도구 대본(skill_discovery·skill)
    host_probe.py --ask <결과 파일> <씨앗 HOME> <띄울 명령…>        질문 도구 대본(ask: 질문 조회·답·중단·연결 끊김)
    host_probe.py --bashop <결과 파일> <씨앗 HOME> <띄울 명령…>     사용자 bash 대본(bash.execute·bash.abort)
    host_probe.py --extcmd <결과 파일> <씨앗 HOME> <띄울 명령…>     확장 명령 대본(turn.prompt의 /명령은 실행하지 않고 모델로 감)
    host_probe.py --compare <원본 결과> <재구현 결과>          두 결과를 정규화해 견준다
    host_probe.py --via-broker <실행 파일> [--controls …] …    (옵션, 어느 자리든) 호스트를 띄울 명령 대신 그 실행 파일의 브로커를 띄우고
                                                              `session.create`로 호스트를 만든다. 띄울 명령의 `--model`이 modelId가 된다. 같은 대본을 그 호스트의 endpoint에 돌린다

띄울 명령은 tmux 창 안에서 작업 폴더를 cwd로 돈다. 예:
    host_probe.py out/orig.txt /tmp/tbfollow /root/.local/bin/gjc-real --model mock/m
    host_probe.py out/gjcn.txt /tmp/tbfollow <gjcn> --mode host --model mock/m
격리된 HOME과 모의 프로바이더(`bench/discord_ask_mock.py`)를 쓴다. 실제 모델을 부르지 않는다.
"""
import base64, glob, hashlib, json, os, random, re, shutil, struct, subprocess, sys, time, zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HOME, WORK, TMUX, PORT = "/tmp/host-probe", "/tmp/host-probe-work", "host-probe", 18803
# 환경변수 HOST_PROBE_TAG를 주면 경로·tmux 이름·포트를 갈라 다른 실행과 동시에 돌 수 있다(포트는 태그 바이트 합으로 정한다).
_TAG = os.environ.get("HOST_PROBE_TAG")
if _TAG:
    HOME, WORK, TMUX, PORT = f"/tmp/host-probe-{_TAG}", f"/tmp/host-probe-work-{_TAG}", f"host-probe-{_TAG}", 18803 + 1 + sum(_TAG.encode()) % 150
# `--via-broker <실행 파일>`: 호스트를 직접 띄우지 않고 그 실행 파일의 브로커(`sdk broker-internal`)에 `session.create`를 보내 만든다.
VIA_BROKER = None
if "--via-broker" in sys.argv:
    _i = sys.argv.index("--via-broker")
    VIA_BROKER = os.path.abspath(sys.argv[_i + 1])
    del sys.argv[_i:_i + 2]
# tmux는 전용 소켓 파일에 고정한다(사용자 기본 서버에 닿지 않게). `tmux-sandbox` 안에서 돌리는 것을 전제로 한다.
TMUX_SOCK = f"{HOME}-tmux.sock"
TMX = ["tmux", "-S", TMUX_SOCK]


def _descendants(roots):
    children = {}
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            try:
                ppid = int(open(f"/proc/{entry}/stat").read().rsplit(")", 1)[1].split()[1])
            except (OSError, IndexError, ValueError):
                continue
            children.setdefault(ppid, []).append(int(entry))
    seen, todo = set(), list(roots)
    while todo:
        pid = todo.pop()
        if pid not in seen:
            seen.add(pid)
            todo.extend(children.get(pid, []))
    return seen


def tmux_kill_session():
    if os.path.exists(TMUX_SOCK):
        panes = subprocess.run(TMX + ["list-panes", "-s", "-t", f"={TMUX}", "-F", "#{pane_pid}"], capture_output=True, text=True).stdout.split()
        pids = _descendants(int(p) for p in panes if p.isdigit())
        subprocess.run(TMX + ["kill-session", "-t", f"={TMUX}"], stderr=subprocess.DEVNULL)
        # SIGHUP을 받은 프로그램이 정리(런타임 사후 기록 등)를 마칠 때까지 기다린다. 기다리지 않으면 다음 실행이 새로 만든
        # 작업 폴더에 앞 실행의 늦은 기록이 섞인다.
        deadline = time.time() + 15
        while time.time() < deadline and any(os.path.exists(f"/proc/{p}") for p in pids):
            time.sleep(0.1)


RAW = os.environ.get("HOST_PROBE_RAW") or f"{ROOT}/gjcn/target/release/examples/raw"

# 대본. `wait`는 그동안 오는 프레임을 받는다. 구획마다 `# 이름` 줄을 둔다.
SCRIPT = """
# 재생(처음부터)
{"type":"event_replay","id":"r1"}
wait 700
# 모르는 제어
{"type":"control_request","id":"c0","operation":"no.such","input":{}}
wait 700
# 멈출 턴이 없는 abort
{"type":"control_request","id":"c1","operation":"turn.abort","input":{}}
wait 700
# 글 프롬프트
{"type":"control_request","id":"c2","operation":"turn.prompt","input":{"text":"안녕","clientRef":"p1"}}
wait 4000
{"type":"query_request","id":"q1","query":"turn.result","input":{"kind":"prompt","clientRef":"p1"}}
wait 700
{"type":"query_request","id":"q2","query":"session.last_assistant","input":{}}
wait 700
# 도구 프롬프트
{"type":"control_request","id":"c3","operation":"turn.prompt","input":{"text":"실행: echo hi","clientRef":"p2"}}
wait 6000
{"type":"query_request","id":"q3","query":"turn.result","input":{"kind":"prompt","clientRef":"p2"}}
wait 700
# 도는 턴을 멈춤
{"type":"control_request","id":"c4","operation":"turn.prompt","input":{"text":"실행: sleep 30","clientRef":"p3"}}
wait 3000
{"type":"query_request","id":"q4","query":"turn.result","input":{"kind":"prompt","clientRef":"p3"}}
wait 700
{"type":"control_request","id":"c5","operation":"turn.abort","input":{}}
wait 4000
{"type":"query_request","id":"q5","query":"turn.result","input":{"kind":"prompt","clientRef":"p3"}}
wait 700
# 프로바이더 오류
{"type":"control_request","id":"c6","operation":"turn.prompt","input":{"text":"오류내기","clientRef":"p4"}}
wait 9000
{"type":"query_request","id":"q6","query":"turn.result","input":{"kind":"prompt","clientRef":"p4"}}
wait 700
# 모르는 clientRef, 모르는 조회, 모르는 프레임
{"type":"query_request","id":"q7","query":"turn.result","input":{"kind":"prompt","clientRef":"none"}}
wait 700
{"type":"query_request","id":"q8","query":"no.such","input":{}}
wait 700
{"type":"bogus","id":"x1"}
wait 700
# 입력이 틀린 프롬프트
{"type":"control_request","id":"c7","operation":"turn.prompt","input":{}}
wait 700
# 재생(중간부터)
{"type":"event_replay","id":"r2","sinceSeq":3}
wait 700
"""


# 둘째 대본: 턴이 도는 중에 프롬프트를 하나 더 넣는다. 다른 연결(`turn_stream` 능력)이 같은 턴을 지켜본다.
QUEUE_SCRIPT = """
# 도는 중에 넣은 프롬프트
{"type":"control_request","id":"a1","operation":"turn.prompt","input":{"text":"실행: sleep 3","clientRef":"s1"}}
wait 1200
{"type":"control_request","id":"a2","operation":"turn.prompt","input":{"text":"안녕","clientRef":"s2"}}
wait 9000
# 두 프롬프트의 결과
{"type":"query_request","id":"aq1","query":"turn.result","input":{"kind":"prompt","clientRef":"s1"}}
wait 700
{"type":"query_request","id":"aq2","query":"turn.result","input":{"kind":"prompt","clientRef":"s2"}}
wait 700
{"type":"query_request","id":"aq3","query":"session.last_assistant","input":{}}
wait 700
{"type":"query_request","id":"aq4","query":"session.last_assistant","input":{}}
wait 700
"""
# 셋째 대본: 브리지가 쓰는 제어·조회(H2). 씨앗에 생각하는 모델 `mock/r`을 더한다.
# 모델 목록 조회(`models.list`·`models.current`)는 원본이 환경의 공급자 카탈로그 전체(1000개 넘게)를 싣기 때문에 넣지 않았다.
# "쉴 때" 구획 앞의 61초 대기는 분을 넘겨 날짜 휘발 컨텍스트의 글을 바꾼다: 원본은 steer·follow-up이 연 실행에는 싣지 않고
# 그다음 turn.prompt에만 싣는다(내용 프레임의 promptPrefix 메시지 수로 드러난다).
CONTROLS_SCRIPT = """
# 모델 바꾸기
{"type":"control_request","id":"m3","operation":"model.set","input":{"id":"mock/r"}}
wait 700
{"type":"control_request","id":"m4","operation":"model.set","input":{"id":"mock/none"}}
wait 700
{"type":"control_request","id":"m5","operation":"model.set","input":{}}
wait 700
# 생각 단계
{"type":"control_request","id":"t1","operation":"thinking.set","input":{"level":"high"}}
wait 700
{"type":"control_request","id":"t2","operation":"thinking.set","input":{"level":"bogus"}}
wait 700
# 바꾼 모델로 프롬프트
{"type":"control_request","id":"p1","operation":"turn.prompt","input":{"text":"안녕","clientRef":"k1"}}
wait 4000
# 이름 바꾸기
{"type":"control_request","id":"n1","operation":"session.rename","input":{"name":"새 이름"}}
wait 700
{"type":"control_request","id":"n2","operation":"session.rename","input":{"name":""}}
wait 700
{"type":"query_request","id":"n3","query":"session.metadata","input":{}}
wait 700
# 사용량과 통계
{"type":"query_request","id":"u1","query":"usage.get","input":{}}
wait 700
{"type":"query_request","id":"u2","query":"session.stats","input":{}}
wait 700
{"type":"query_request","id":"u3","query":"todo.list","input":{}}
wait 700
# 도는 턴에 steer
{"type":"control_request","id":"s1","operation":"turn.prompt","input":{"text":"실행: sleep 2","clientRef":"k2"}}
wait 1000
{"type":"control_request","id":"s2","operation":"turn.steer","input":{"text":"그만하고 이것","clientRef":"k3"}}
wait 7000
{"type":"query_request","id":"s3","query":"turn.result","input":{"kind":"prompt","clientRef":"k2"}}
wait 700
wait 61000
# 쉴 때 steer와 follow_up
{"type":"control_request","id":"s4","operation":"turn.steer","input":{"text":"쉴 때 steer"}}
wait 4000
{"type":"control_request","id":"s5","operation":"turn.follow_up","input":{"text":"쉴 때 follow"}}
wait 4000
{"type":"control_request","id":"s6","operation":"turn.steer","input":{}}
wait 700
# 도는 턴에 follow_up
{"type":"control_request","id":"f1","operation":"turn.prompt","input":{"text":"실행: sleep 2","clientRef":"k4"}}
wait 1000
{"type":"control_request","id":"f2","operation":"turn.follow_up","input":{"text":"이어서 할 것"}}
wait 7000
{"type":"query_request","id":"f3","query":"turn.result","input":{"kind":"prompt","clientRef":"k4"}}
wait 700
"""
# 넷째 대본: 브리지가 쓰는 나머지 제어·조회(H3). 계획·목표·권한 모드, 권한 채널, 내보내기, 폴더 옮기기, 질문 답, 작업·변경 조회.
BRIDGE_SCRIPT = """
# 조회
{"type":"query_request","id":"q1","query":"runtime.jobs.list","input":{}}
wait 700
{"type":"query_request","id":"q2","query":"diff.list_files","input":{}}
wait 700
{"type":"query_request","id":"q3","query":"ask.requests.list","input":{}}
wait 700
# 계획 모드
{"type":"control_request","id":"p1","operation":"mode.plan.set","input":{"on":true}}
wait 1500
{"type":"control_request","id":"p2","operation":"mode.plan.set","input":{"on":true}}
wait 1500
{"type":"control_request","id":"p3","operation":"mode.plan.set","input":{"on":false}}
wait 1500
{"type":"control_request","id":"p4","operation":"mode.plan.set","input":{"on":"yes"}}
wait 700
{"type":"control_request","id":"p5","operation":"mode.plan.set","input":{}}
wait 700
# 목표
{"type":"control_request","id":"g1","operation":"mode.goal.operate","input":{"op":"get"}}
wait 700
{"type":"control_request","id":"g2","operation":"mode.goal.operate","input":{"op":"create","objective":"시험 목표"}}
wait 1500
{"type":"control_request","id":"g3","operation":"mode.goal.operate","input":{"op":"get"}}
wait 700
{"type":"control_request","id":"g4","operation":"mode.goal.operate","input":{"op":"pause"}}
wait 700
{"type":"control_request","id":"g5","operation":"mode.goal.operate","input":{"op":"resume"}}
wait 700
{"type":"control_request","id":"g6","operation":"mode.goal.operate","input":{"op":"drop"}}
wait 700
{"type":"control_request","id":"g7","operation":"mode.goal.operate","input":{"op":"bogus"}}
wait 700
{"type":"control_request","id":"g8","operation":"mode.goal.operate","input":{}}
wait 700
# 권한 모드와 채널
{"type":"query_request","id":"q5","query":"turn.result","input":{"kind":"prompt","clientRef":"p3"}}
wait 700
# 프로바이더 오류
{"type":"control_request","id":"c6","operation":"turn.prompt","input":{"text":"오류내기","clientRef":"p4"}}
wait 9000
{"type":"query_request","id":"q6","query":"turn.result","input":{"kind":"prompt","clientRef":"p4"}}
wait 700
# 모르는 clientRef, 모르는 조회, 모르는 프레임
{"type":"query_request","id":"q7","query":"turn.result","input":{"kind":"prompt","clientRef":"none"}}
wait 700
{"type":"query_request","id":"q8","query":"no.such","input":{}}
wait 700
{"type":"bogus","id":"x1"}
wait 700
# 입력이 틀린 프롬프트
{"type":"control_request","id":"c7","operation":"turn.prompt","input":{}}
wait 700
# 재생(중간부터)
{"type":"event_replay","id":"r2","sinceSeq":3}
wait 700
"""


# 둘째 대본: 턴이 도는 중에 프롬프트를 하나 더 넣는다. 다른 연결(`turn_stream` 능력)이 같은 턴을 지켜본다.
QUEUE_SCRIPT = """
# 도는 중에 넣은 프롬프트
{"type":"control_request","id":"a1","operation":"turn.prompt","input":{"text":"실행: sleep 3","clientRef":"s1"}}
wait 1200
{"type":"control_request","id":"a2","operation":"turn.prompt","input":{"text":"안녕","clientRef":"s2"}}
wait 9000
# 두 프롬프트의 결과
{"type":"query_request","id":"aq1","query":"turn.result","input":{"kind":"prompt","clientRef":"s1"}}
wait 700
{"type":"query_request","id":"aq2","query":"turn.result","input":{"kind":"prompt","clientRef":"s2"}}
wait 700
{"type":"query_request","id":"aq3","query":"session.last_assistant","input":{}}
wait 700
{"type":"query_request","id":"aq4","query":"session.last_assistant","input":{}}
wait 700
"""
# 셋째 대본: 브리지가 쓰는 제어·조회(H2). 씨앗에 생각하는 모델 `mock/r`을 더한다.
# 모델 목록 조회(`models.list`·`models.current`)는 원본이 환경의 공급자 카탈로그 전체(1000개 넘게)를 싣기 때문에 넣지 않았다.
# "쉴 때" 구획 앞의 61초 대기는 분을 넘겨 날짜 휘발 컨텍스트의 글을 바꾼다: 원본은 steer·follow-up이 연 실행에는 싣지 않고
# 그다음 turn.prompt에만 싣는다(내용 프레임의 promptPrefix 메시지 수로 드러난다).
CONTROLS_SCRIPT = """
# 모델 바꾸기
{"type":"control_request","id":"m3","operation":"model.set","input":{"id":"mock/r"}}
wait 700
{"type":"control_request","id":"m4","operation":"model.set","input":{"id":"mock/none"}}
wait 700
{"type":"control_request","id":"m5","operation":"model.set","input":{}}
wait 700
# 생각 단계
{"type":"control_request","id":"t1","operation":"thinking.set","input":{"level":"high"}}
wait 700
{"type":"control_request","id":"t2","operation":"thinking.set","input":{"level":"bogus"}}
wait 700
# 바꾼 모델로 프롬프트
{"type":"control_request","id":"p1","operation":"turn.prompt","input":{"text":"안녕","clientRef":"k1"}}
wait 4000
# 이름 바꾸기
{"type":"control_request","id":"n1","operation":"session.rename","input":{"name":"새 이름"}}
wait 700
{"type":"control_request","id":"n2","operation":"session.rename","input":{"name":""}}
wait 700
{"type":"query_request","id":"n3","query":"session.metadata","input":{}}
wait 700
# 사용량과 통계
{"type":"query_request","id":"u1","query":"usage.get","input":{}}
wait 700
{"type":"query_request","id":"u2","query":"session.stats","input":{}}
wait 700
{"type":"query_request","id":"u3","query":"todo.list","input":{}}
wait 700
# 도는 턴에 steer
{"type":"control_request","id":"s1","operation":"turn.prompt","input":{"text":"실행: sleep 2","clientRef":"k2"}}
wait 1000
{"type":"control_request","id":"s2","operation":"turn.steer","input":{"text":"그만하고 이것","clientRef":"k3"}}
wait 7000
{"type":"query_request","id":"s3","query":"turn.result","input":{"kind":"prompt","clientRef":"k2"}}
wait 700
wait 61000
# 쉴 때 steer와 follow_up
{"type":"control_request","id":"s4","operation":"turn.steer","input":{"text":"쉴 때 steer"}}
wait 4000
{"type":"control_request","id":"s5","operation":"turn.follow_up","input":{"text":"쉴 때 follow"}}
wait 4000
{"type":"control_request","id":"s6","operation":"turn.steer","input":{}}
wait 700
# 도는 턴에 follow_up
{"type":"control_request","id":"f1","operation":"turn.prompt","input":{"text":"실행: sleep 2","clientRef":"k4"}}
wait 1000
{"type":"control_request","id":"f2","operation":"turn.follow_up","input":{"text":"이어서 할 것"}}
wait 7000
{"type":"query_request","id":"f3","query":"turn.result","input":{"kind":"prompt","clientRef":"k4"}}
wait 700
"""
# 넷째 대본: 브리지가 쓰는 나머지 제어·조회(H3). 계획·목표·권한 모드, 권한 채널, 내보내기, 폴더 옮기기, 질문 답, 작업·변경 조회.
BRIDGE_SCRIPT = """
# 조회
{"type":"query_request","id":"q1","query":"runtime.jobs.list","input":{}}
wait 700
{"type":"query_request","id":"q2","query":"diff.list_files","input":{}}
wait 700
{"type":"query_request","id":"q3","query":"ask.requests.list","input":{}}
wait 700
# 계획 모드
{"type":"control_request","id":"p1","operation":"mode.plan.set","input":{"on":true}}
wait 1500
{"type":"control_request","id":"p2","operation":"mode.plan.set","input":{"on":true}}
wait 1500
{"type":"control_request","id":"p3","operation":"mode.plan.set","input":{"on":false}}
wait 1500
{"type":"control_request","id":"p4","operation":"mode.plan.set","input":{"on":"yes"}}
wait 700
{"type":"control_request","id":"p5","operation":"mode.plan.set","input":{}}
wait 700
# 목표
{"type":"control_request","id":"g1","operation":"mode.goal.operate","input":{"op":"get"}}
wait 700
{"type":"control_request","id":"g2","operation":"mode.goal.operate","input":{"op":"create","objective":"시험 목표"}}
wait 1500
{"type":"control_request","id":"g3","operation":"mode.goal.operate","input":{"op":"get"}}
wait 700
{"type":"control_request","id":"g4","operation":"mode.goal.operate","input":{"op":"pause"}}
wait 700
{"type":"control_request","id":"g5","operation":"mode.goal.operate","input":{"op":"resume"}}
wait 700
{"type":"control_request","id":"g6","operation":"mode.goal.operate","input":{"op":"drop"}}
wait 700
{"type":"control_request","id":"g7","operation":"mode.goal.operate","input":{"op":"bogus"}}
wait 700
{"type":"control_request","id":"g8","operation":"mode.goal.operate","input":{}}
wait 700
# 권한 모드와 채널
{"type":"control_request","id":"m1","operation":"permission_mode.set","input":{"mode":"ask"}}
wait 700
{"type":"control_request","id":"m2","operation":"permission_mode.set","input":{"mode":"bogus"}}
wait 700
{"type":"control_request","id":"m3","operation":"permission.channel.set","input":{"enabled":true}}
wait 700
{"type":"control_request","id":"m4","operation":"permission.respond","input":{"sessionId":"s1","id":"r1","optionId":"reject_once"}}
wait 700
{"type":"control_request","id":"m5","operation":"permission.channel.set","input":{"enabled":false}}
wait 700
{"type":"control_request","id":"m6","operation":"permission_mode.set","input":{"mode":"allow"}}
wait 700
# 질문 답
{"type":"control_request","id":"a1","operation":"ask.answer","input":{"id":"x1","answer":"예"}}
wait 700
{"type":"control_request","id":"a2","operation":"ask.answer","input":{"id":"x1"}}
wait 700
# 내보내기와 폴더 옮기기
{"type":"control_request","id":"e1","operation":"session.export_html","input":{}}
wait 2000
{"type":"control_request","id":"c1","operation":"session.cwd.move","input":{"path":"/nonexistent-dir"}}
wait 1000
{"type":"control_request","id":"c2","operation":"session.cwd.move","input":{"path":"sub"}}
wait 2000
{"type":"query_request","id":"c3","query":"session.metadata","input":{}}
wait 700
"""
# 다섯째 대본의 뒷부분: 작업 폴더를 git 저장소로 만든 뒤(`prepare_git_repo`) 돌린다. 앞부분의 `diff.list_files`는 git 저장소가 아닌
# 폴더의 오류를 재므로 저장소는 앞부분이 끝난 뒤에 만든다. 호스트의 cwd는 `session.cwd.move` 뒤에도 시작 때의 작업 폴더다.
BRIDGE_DIFF_SCRIPT = """
# diff 대조(git 저장소)
{"type":"query_request","id":"d1","query":"diff.list_files","input":{}}
wait 1500
{"type":"query_request","id":"d2","query":"Q06","input":{}}
wait 1000
{"type":"query_request","id":"d3","query":"diff.list_files","input":{},"cursor":""}
wait 700
{"type":"query_request","id":"d4","query":"diff.list_files","input":{},"cursor":"bogus"}
wait 700
{"type":"query_request","id":"d5","query":"ask.requests.list","input":{"x":1}}
wait 700
{"type":"query_request","id":"d6","query":"runtime.jobs.list","input":{}}
wait 700
"""
# 일곱째 대본: 목표 모드(mode.goal.operate와 목표 이어가기). 원본 실측은 `appclone/bench/host-goal-*-original.txt`.
# 모의 프로바이더는 목표에 '바로끝'이 있으면 이어가기 턴에서 goal 도구로 목표를 끝낸다. 도구 없이 글만 답하는 목표는 끝없이
# 이어 붙으므로(원본 실측: 10초에 수십~수백 번) 여기서는 일시정지한 채로만 프롬프트를 보낸다.
# 만들고 끝내기 사이(h5→h6)는 3.2초 기다린다: 쓴 시간은 초를 내림해 쌓으므로, 원본의 제어 처리 지연(0.5초 남짓)이 초 경계를
# 넘기지 않게 한다(500ms일 때 원본 1초·재구현 0초로 갈렸다).
# 계획 모드(`mode.plan.set`). 모의 모델의 '계획쓰기:'는 계획 파일(local://PLAN.md)을 쓰고 resolve를 부른다(호스트에는 숨은 resolve 도구가 있다),
# '파일쓰기:'는 그 경로에 쓴다(계획 모드에서는 계획 파일 밖 쓰기가 막힌다).
PLAN_SCRIPT = """
# 켜기
{"type":"control_request","id":"p1","operation":"mode.plan.set","input":{"on":true}}
wait 700
{"type":"control_request","id":"p2","operation":"mode.plan.set","input":{"on":true}}
wait 500
# 계획 파일 쓰기
{"type":"control_request","id":"p3","operation":"turn.prompt","input":{"text":"계획쓰기: 시험 계획","clientRef":"q1"}}
wait 3500
# 계획 파일 밖 쓰기
{"type":"control_request","id":"p4","operation":"turn.prompt","input":{"text":"파일쓰기: other.txt","clientRef":"q2"}}
wait 3000
# 끄기
{"type":"control_request","id":"p5","operation":"mode.plan.set","input":{"on":false}}
wait 1000
{"type":"control_request","id":"p6","operation":"mode.plan.set","input":{"on":false}}
wait 500
# 끈 뒤 프롬프트
{"type":"control_request","id":"p7","operation":"turn.prompt","input":{"text":"안녕","clientRef":"q3"}}
wait 3000
# 다시 켜기
{"type":"control_request","id":"p8","operation":"mode.plan.set","input":{"on":true}}
wait 700
{"type":"control_request","id":"p9","operation":"turn.prompt","input":{"text":"안녕 둘","clientRef":"q4"}}
wait 3000
{"type":"control_request","id":"p10","operation":"mode.plan.set","input":{"on":false}}
wait 1000
# 목표 모드와 부딪힘
{"type":"control_request","id":"g1","operation":"mode.goal.operate","input":{"op":"create","objective":"계획 충돌"}}
wait 500
{"type":"control_request","id":"g2","operation":"mode.goal.operate","input":{"op":"pause"}}
wait 500
{"type":"control_request","id":"p11","operation":"mode.plan.set","input":{"on":true}}
wait 700
{"type":"control_request","id":"g3","operation":"mode.goal.operate","input":{"op":"drop"}}
wait 500
# 잘못된 입력
{"type":"control_request","id":"p12","operation":"mode.plan.set","input":{"on":"yes"}}
wait 500
{"type":"control_request","id":"p13","operation":"mode.plan.set","input":{}}
wait 500
"""

# 계획 모드 진입 때의 `modelRoles.plan` 모델 전환(원본 `plan-mode-controller.ts` `#applyModel`)과 끄기 때의 복원. 설정은 환경변수 HOST_PROBE_CFG
# (기본 `modelRoles.plan: mock/r`)가 config.yml이 된다. 모델은 요청 메시지 구획의 `모델=`과 세션 엔트리로 견준다.
PLANMODEL_SCRIPT = """
# 켜기
{"type":"control_request","id":"m1","operation":"mode.plan.set","input":{"on":true}}
wait 1500
{"type":"control_request","id":"m2","operation":"turn.prompt","input":{"text":"안녕","clientRef":"m1"}}
wait 3500
# 끄기
{"type":"control_request","id":"m3","operation":"mode.plan.set","input":{"on":false}}
wait 1500
{"type":"control_request","id":"m4","operation":"turn.prompt","input":{"text":"안녕 둘","clientRef":"m2"}}
wait 3500
# 다시 켜기 · 끄기
{"type":"control_request","id":"m5","operation":"mode.plan.set","input":{"on":true}}
wait 1500
{"type":"control_request","id":"m6","operation":"mode.plan.set","input":{"on":false}}
wait 1500
"""

GOAL_SCRIPT = """
# 목표 없이
{"type":"control_request","id":"a1","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
{"type":"control_request","id":"a2","operation":"mode.goal.operate","input":{"op":"pause"}}
wait 500
{"type":"control_request","id":"a3","operation":"mode.goal.operate","input":{"op":"resume"}}
wait 500
{"type":"control_request","id":"a4","operation":"mode.goal.operate","input":{"op":"complete"}}
wait 500
{"type":"control_request","id":"a5","operation":"mode.goal.operate","input":{"op":"drop"}}
wait 500
{"type":"control_request","id":"a6","operation":"mode.goal.operate","input":{"op":"bogus"}}
wait 500
{"type":"control_request","id":"a7","operation":"mode.goal.operate","input":{}}
wait 500
# 만들기 오류
{"type":"control_request","id":"b1","operation":"mode.goal.operate","input":{"op":"create"}}
wait 500
{"type":"control_request","id":"b2","operation":"mode.goal.operate","input":{"op":"create","objective":"   "}}
wait 500
{"type":"control_request","id":"b3","operation":"mode.goal.operate","input":{"op":"create","objective":"/goal"}}
wait 500
{"type":"control_request","id":"b4","operation":"mode.goal.operate","input":{"op":"create","objective":5}}
wait 500
{"type":"control_request","id":"b5","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
# 만들기와 조회
{"type":"control_request","id":"c1","operation":"mode.goal.operate","input":{"op":"create","objective":"  시험 목표  "}}
wait 500
{"type":"control_request","id":"c2","operation":"mode.goal.operate","input":{"op":"get"}}
wait 1500
{"type":"control_request","id":"c3","operation":"mode.goal.operate","input":{"op":"create","objective":"또 하나"}}
wait 500
# 일시정지와 재개
{"type":"control_request","id":"d1","operation":"mode.goal.operate","input":{"op":"pause"}}
wait 500
{"type":"control_request","id":"d2","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
{"type":"control_request","id":"d3","operation":"mode.goal.operate","input":{"op":"pause"}}
wait 500
{"type":"control_request","id":"d4","operation":"mode.goal.operate","input":{"op":"create","objective":"멈춘 중에 또"}}
wait 500
{"type":"control_request","id":"d5","operation":"mode.goal.operate","input":{"op":"complete"}}
wait 500
# 일시정지 중 프롬프트(이어가지 않음)
{"type":"control_request","id":"e1","operation":"turn.prompt","input":{"text":"안녕","clientRef":"g1"}}
wait 3000
{"type":"control_request","id":"e2","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
{"type":"control_request","id":"e3","operation":"mode.goal.operate","input":{"op":"resume"}}
wait 2500
{"type":"control_request","id":"e4","operation":"mode.goal.operate","input":{"op":"resume"}}
wait 500
# 버리기
{"type":"control_request","id":"f1","operation":"mode.goal.operate","input":{"op":"drop"}}
wait 500
{"type":"control_request","id":"f2","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
# 이어가기: 목표를 도구로 끝냄
{"type":"control_request","id":"h1","operation":"mode.goal.operate","input":{"op":"create","objective":"바로끝 목표"}}
wait 500
{"type":"control_request","id":"h2","operation":"turn.prompt","input":{"text":"바로끝 목표","clientRef":"g2"}}
wait 6000
{"type":"control_request","id":"h3","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
{"type":"query_request","id":"h4","query":"turn.result","input":{"kind":"prompt","clientRef":"g2"}}
wait 700
{"type":"control_request","id":"h5","operation":"mode.goal.operate","input":{"op":"create","objective":"바로끝 둘째"}}
wait 3200
{"type":"control_request","id":"h6","operation":"mode.goal.operate","input":{"op":"complete"}}
wait 500
{"type":"control_request","id":"h7","operation":"mode.goal.operate","input":{"op":"get"}}
wait 500
{"type":"control_request","id":"h8","operation":"mode.goal.operate","input":{"op":"resume"}}
wait 500
"""
SKILL_INVOKE_SCRIPT = """
# 스킬 부르기(쉴 때)
{"type":"control_request","id":"i1","operation":"skill.invoke","input":{"name":"probe-skill","args":"  인자 둘  ","clientRef":"r1"}}
wait 4000
{"type":"query_request","id":"q1","query":"turn.result","input":{"kind":"skill","clientRef":"r1"}}
wait 500
# 잘못된 입력
{"type":"control_request","id":"i2","operation":"skill.invoke","input":{"name":"probe-skill","args":5}}
{"type":"control_request","id":"i3","operation":"skill.invoke","input":{"name":"  "}}
{"type":"control_request","id":"i4","operation":"skill.invoke","input":{}}
{"type":"control_request","id":"i5","operation":"skill.invoke","input":{"name":"nope","clientRef":"r5"}}
{"type":"control_request","id":"i6","operation":"skill.invoke","input":{"name":"probe-user","clientRef":""}}
wait 3000
# 실행 중에 스킬 부르기
{"type":"control_request","id":"i7","operation":"turn.prompt","input":{"text":"실행: sleep 3","clientRef":"r7"}}
wait 300
{"type":"control_request","id":"i8","operation":"skill.invoke","input":{"name":"probe-user","clientRef":"r8"}}
wait 6000
{"type":"query_request","id":"q2","query":"turn.result","input":{"kind":"skill","clientRef":"r8"}}
wait 500
# 같은 clientRef 다시
{"type":"control_request","id":"i9","operation":"skill.invoke","input":{"name":"probe-user","clientRef":"r8"}}
wait 3000
{"type":"query_request","id":"q3","query":"turn.result","input":{"kind":"prompt","clientRef":"r1"}}
{"type":"query_request","id":"q4","query":"turn.result","input":{"kind":"skill","clientRef":"r7"}}
wait 500
"""

PROFILE_SCRIPT = """
# 프로필 목록
{"type":"query_request","id":"p0","query":"models.profiles.list","input":{}}
wait 300
# 잘못된 프로필
{"type":"control_request","id":"p1","operation":"model.profile.set","input":{"id":"nope"}}
{"type":"control_request","id":"p2","operation":"model.profile.set","input":{}}
{"type":"control_request","id":"p3","operation":"model.profile.set","input":{"id":5}}
{"type":"control_request","id":"p4","operation":"model.profile.set","input":{"id":"mq"}}
{"type":"control_request","id":"p5","operation":"model.profile.set","input":{"id":"astra-default"}}
wait 1500
# 프로필 고르기
{"type":"control_request","id":"p6","operation":"model.profile.set","input":{"id":"mp"}}
wait 1500
{"type":"query_request","id":"p7","query":"models.current","input":{}}
{"type":"query_request","id":"p8","query":"runtime.capabilities","input":{}}
wait 500
# 같은 프로필 다시와 대문자
{"type":"control_request","id":"p9","operation":"model.profile.set","input":{"id":"mp"}}
wait 800
{"type":"control_request","id":"p10","operation":"model.profile.set","input":{"id":"MP"}}
wait 800
# 프로필 뒤 프롬프트
{"type":"control_request","id":"p11","operation":"turn.prompt","input":{"text":"안녕","clientRef":"pr"}}
wait 3000
# 모델을 직접 고른 뒤 다른 프로필
{"type":"control_request","id":"p12","operation":"model.set","input":{"id":"mock/m"}}
wait 800
{"type":"control_request","id":"p13","operation":"model.profile.set","input":{"id":"mr"}}
wait 1500
{"type":"query_request","id":"p14","query":"models.current","input":{}}
wait 500
# 실행 중에 프로필
{"type":"control_request","id":"p15","operation":"turn.prompt","input":{"text":"실행: sleep 2","clientRef":"ps"}}
wait 300
{"type":"control_request","id":"p16","operation":"model.profile.set","input":{"id":"mp"}}
wait 4000
"""

# 사용자 bash(`bash.execute`·`bash.abort`) 대본: 입력 검사, 성공·실패·신호, 긴 출력(절단), 중단, 도는 실행 중의 실행, 그 뒤 프롬프트.
# 원본은 이 제어를 늘 excludeFromContext로 부른다(`modes/runtime-init.ts` 339). 결과는 세션의 `bashExecution` 엔트리로 남는다.
BASHOP_SCRIPT = r"""
# 잘못된 입력
{"type":"control_request","id":"b1","operation":"bash.execute","input":{}}
{"type":"control_request","id":"b2","operation":"bash.execute","input":{"cmd":5}}
{"type":"control_request","id":"b3","operation":"bash.execute","input":{"cmd":"   "}}
{"type":"control_request","id":"b4","operation":"bash.execute","input":{"cmd":""}}
{"type":"control_request","id":"b5","operation":"bash.execute","input":{"command":"echo x"}}
{"type":"control_request","id":"b6","operation":"bash.execute","input":5}
{"type":"control_request","id":"b7","operation":"bash.execute"}
{"type":"control_request","id":"b8","operation":"bash.abort","input":{}}
wait 800
# 짧은 명령 성공
{"type":"control_request","id":"b10","operation":"bash.execute","input":{"cmd":"echo hi; echo err 1>&2; echo bye"}}
wait 1500
{"type":"control_request","id":"b11","operation":"bash.execute","input":{"cmd":"true"}}
wait 1500
# 실패 종료코드
{"type":"control_request","id":"b12","operation":"bash.execute","input":{"cmd":"echo before; exit 3"}}
wait 1500
{"type":"control_request","id":"b13","operation":"bash.execute","input":{"cmd":"nonexistent_cmd_xyz 2>/dev/null"}}
wait 1500
# 신호로 끝남
{"type":"control_request","id":"b14","operation":"bash.execute","input":{"cmd":"kill -KILL $$"}}
wait 2500
{"type":"control_request","id":"b15","operation":"bash.execute","input":{"cmd":"kill -TERM $$"}}
wait 2500
# 환경과 작업 폴더
{"type":"control_request","id":"b16","operation":"bash.execute","input":{"cmd":"pwd; echo [$PAGER] [$TERM] [$GJC_SESSION_CWD] [$GJC_SESSION_FILE]; echo ${GJC_SESSION_ID:+id}"}}
wait 1500
# 긴 출력(가운데 절단), 한 줄이 긴 출력, 멀티바이트, 제어 문자
{"type":"control_request","id":"b20","operation":"bash.execute","input":{"cmd":"seq 1 30000"}}
wait 3000
{"type":"control_request","id":"b21","operation":"bash.execute","input":{"cmd":"head -c 3000 /dev/zero | tr '\\0' x; echo; echo tail"}}
wait 1500
{"type":"control_request","id":"b22","operation":"bash.execute","input":{"cmd":"for i in $(seq 1 40); do echo \"가나다라마바사 $i\"; done; printf 'a\\033[31mred\\033[0m\\r\\n'"}}
wait 1500
{"type":"control_request","id":"b23","operation":"bash.execute","input":{"cmd":"seq 1 9000"}}
wait 2500
# sleep 중 bash.abort
{"type":"control_request","id":"b30","operation":"bash.execute","input":{"cmd":"echo start; sleep 30; echo never"}}
wait 1000
{"type":"control_request","id":"b31","operation":"bash.abort","input":{}}
wait 2500
{"type":"control_request","id":"b32","operation":"bash.abort","input":{}}
wait 800
# 둘이 겹쳐 도는 중 bash.abort
{"type":"control_request","id":"b33","operation":"bash.execute","input":{"cmd":"echo one; sleep 30"}}
{"type":"control_request","id":"b34","operation":"bash.execute","input":{"cmd":"echo two; sleep 30"}}
wait 1500
{"type":"control_request","id":"b35","operation":"bash.abort","input":{}}
wait 3000
# 겹쳐 도는 두 명령이 차례로 끝나는가
{"type":"control_request","id":"b36","operation":"bash.execute","input":{"cmd":"sleep 1; echo slow"}}
{"type":"control_request","id":"b37","operation":"bash.execute","input":{"cmd":"echo fast"}}
wait 3500
# 에이전트 실행 중 bash.execute
{"type":"control_request","id":"b40","operation":"turn.prompt","input":{"text":"실행: sleep 5","clientRef":"ba"}}
wait 1500
{"type":"control_request","id":"b41","operation":"bash.execute","input":{"cmd":"echo during"}}
wait 800
{"type":"control_request","id":"b42","operation":"bash.execute","input":{"cmd":"echo mid; sleep 30"}}
wait 800
{"type":"control_request","id":"b43","operation":"bash.abort","input":{}}
wait 6000
{"type":"query_request","id":"q1","query":"turn.result","input":{"kind":"prompt","clientRef":"ba"}}
wait 500
# 그 뒤 프롬프트
{"type":"control_request","id":"b50","operation":"turn.prompt","input":{"text":"답글: 확인","clientRef":"bb"}}
wait 3000
{"type":"query_request","id":"q2","query":"turn.result","input":{"kind":"prompt","clientRef":"bb"}}
wait 300
{"type":"query_request","id":"q3","query":"session.stats","input":{}}
wait 300
{"type":"query_request","id":"q4","query":"session.metadata","input":{}}
wait 300
{"type":"query_request","id":"q5","query":"transcript.list","input":{}}
wait 300
{"type":"query_request","id":"q6","query":"context.get","input":{}}
wait 300
{"type":"query_request","id":"q7","query":"runtime.capabilities","input":{}}
wait 1500
"""

SKILL_SCRIPT = """
# 스킬찾기 전체
{"type":"control_request","id":"s1","operation":"turn.prompt","input":{"text":"스킬찾기:","clientRef":"k1"}}
wait 3000
# 스킬찾기 질의
{"type":"control_request","id":"s2","operation":"turn.prompt","input":{"text":"스킬찾기: ralplan","clientRef":"k2"}}
wait 3000
# 스킬찾기 일치 없음
{"type":"control_request","id":"s3","operation":"turn.prompt","input":{"text":"스킬찾기: zzqq nothing","clientRef":"k3"}}
wait 3000
# 스킬찾기 프로젝트·사용자 스킬
{"type":"control_request","id":"s4","operation":"turn.prompt","input":{"text":"스킬찾기: probe","clientRef":"k4"}}
wait 3000
# 프로젝트 스킬 부르기
{"type":"control_request","id":"s6","operation":"turn.prompt","input":{"text":"스킬부르기: probe-skill 안녕","clientRef":"k6"}}
wait 4000
# 없는 스킬
{"type":"control_request","id":"s7","operation":"turn.prompt","input":{"text":"스킬부르기: nope","clientRef":"k7"}}
wait 3000
# 글롭 이름
{"type":"control_request","id":"s8","operation":"turn.prompt","input":{"text":"스킬부르기: *","clientRef":"k8"}}
wait 3000
# 번들 스킬 부르기
{"type":"control_request","id":"s5","operation":"turn.prompt","input":{"text":"스킬부르기: deep-interview 인자 하나","clientRef":"k5"}}
wait 4000
# 진행 중인 스킬을 다시 부르기
{"type":"control_request","id":"s9","operation":"turn.prompt","input":{"text":"스킬부르기: ralplan ;; ralplan","clientRef":"k9"}}
wait 5000
# 진행 중인 스킬에서 다른 스킬로
{"type":"control_request","id":"s10","operation":"turn.prompt","input":{"text":"스킬부르기: ralplan ;; ultragoal","clientRef":"k10"}}
wait 5000
# 일반 스킬에서 다른 스킬로
{"type":"control_request","id":"s11","operation":"turn.prompt","input":{"text":"스킬부르기: probe-skill ;; ralplan","clientRef":"k11"}}
wait 5000
# 끝난 뒤 이어서
{"type":"control_request","id":"s12","operation":"turn.prompt","input":{"text":"안녕","clientRef":"k12"}}
wait 3000
"""
# 흐름 제어 대본(H-flow): 대기열 조회·편집, 모드 설정, 재시도·압축 설정, abort_and_prompt, steer_status, 압축·맥락 지우기.
# `turn.prompt`가 도는 중에 오면 steering 줄에 서는 것을 이용한다(steer는 원본에서 도는 bash를 background로 접어 재지 않는다).
FLOW_SCRIPT = """
# 쉴 때 조회
{"type":"query_request","id":"f1","query":"queue.messages.list","input":{}}
wait 400
{"type":"query_request","id":"f2","query":"context.get","input":{}}
wait 400
{"type":"query_request","id":"f3","query":"turn.steer_status","input":{"clientRef":"zz"}}
wait 400
{"type":"query_request","id":"f4","query":"turn.steer_status","input":{}}
wait 400
{"type":"query_request","id":"f5","query":"turn.steer_status","input":{"commandId":"a","turnId":"b"}}
wait 400
{"type":"query_request","id":"f6","query":"turn.steer_status","input":{"commandId":"a"}}
wait 400
{"type":"query_request","id":"f7","query":"turn.steer_status","input":{"clientRef":"a","commandId":"a","turnId":"b"}}
wait 400
{"type":"query_request","id":"f8","query":"turn.steer_status","input":{"clientRef":"  "}}
wait 400
{"type":"query_request","id":"f9","query":"turn.steer_status","input":{"other":1}}
wait 400
{"type":"query_request","id":"f10","query":"turn.steer_status","input":{"clientRef":"zz"},"cursor":"x"}
wait 400
# 모드·설정
{"type":"control_request","id":"g1","operation":"queue.steering_mode.set","input":{"mode":"all"}}
wait 400
{"type":"control_request","id":"g2","operation":"queue.steering_mode.set","input":{"mode":"bogus"}}
wait 400
{"type":"control_request","id":"g3","operation":"queue.follow_up_mode.set","input":{"mode":"one-at-a-time"}}
wait 400
{"type":"control_request","id":"g4","operation":"queue.tool_interrupt_policy.set","input":{"mode":"finish_tools"}}
wait 400
{"type":"control_request","id":"g5","operation":"queue.tool_interrupt_policy.set","input":{"mode":"bogus"}}
wait 400
{"type":"control_request","id":"g6","operation":"queue.steering_mode.set","input":{"mode":"one-at-a-time"}}
wait 400
{"type":"control_request","id":"g7","operation":"queue.tool_interrupt_policy.set","input":{"mode":"abort_tools"}}
wait 400
{"type":"control_request","id":"g8","operation":"retry.auto.set","input":{"on":false}}
wait 400
{"type":"control_request","id":"g9","operation":"retry.auto.set","input":{"on":"x"}}
wait 400
{"type":"control_request","id":"g10","operation":"retry.abort","input":{}}
wait 400
{"type":"control_request","id":"g11","operation":"retry.now","input":{}}
wait 400
{"type":"control_request","id":"g12","operation":"compaction.auto.set","input":{"on":true}}
wait 400
{"type":"control_request","id":"g13","operation":"queue.message.remove","input":{"id":"x"}}
wait 400
{"type":"control_request","id":"g14","operation":"queue.message.remove","input":{}}
wait 400
{"type":"control_request","id":"g15","operation":"queue.message.move","input":{"id":"x","before":"y"}}
wait 400
{"type":"control_request","id":"g16","operation":"queue.message.update","input":{"id":"x","patch":{"text":"t"}}}
wait 400
{"type":"control_request","id":"g17","operation":"turn.abort_and_prompt","input":{"text":"  "}}
wait 600
{"type":"control_request","id":"g18","operation":"context.clear","input":{}}
wait 600
# 쉴 때 steer·follow_up도 대기열 순번을 쓴다
{"type":"control_request","id":"h1","operation":"turn.steer","input":{"text":"S0","clientRef":"r1"}}
wait 2500
{"type":"control_request","id":"h2","operation":"turn.follow_up","input":{"text":"F0"}}
wait 2500
{"type":"query_request","id":"h3","query":"turn.steer_status","input":{"clientRef":"r1"}}
wait 400
# 도는 중의 대기열
{"type":"control_request","id":"a1","operation":"turn.prompt","input":{"text":"실행: sleep 9","clientRef":"s1"}}
wait 1500
{"type":"control_request","id":"a2","operation":"turn.prompt","input":{"text":"P2","clientRef":"s2"}}
wait 300
{"type":"control_request","id":"a3","operation":"turn.follow_up","input":{"text":"F1"}}
wait 300
{"type":"control_request","id":"a4","operation":"turn.follow_up","input":{"text":"F2"}}
wait 300
{"type":"control_request","id":"a5","operation":"turn.prompt","input":{"text":"P3"}}
wait 300
{"type":"query_request","id":"q1","query":"queue.messages.list","input":{}}
wait 300
{"type":"query_request","id":"q1b","query":"context.get","input":{}}
wait 300
{"type":"control_request","id":"m1","operation":"queue.message.move","input":{"id":"followUp:3","after":"followUp:4"}}
wait 300
{"type":"query_request","id":"q2","query":"queue.messages.list","input":{}}
wait 300
{"type":"control_request","id":"m2","operation":"queue.message.move","input":{"id":"followUp:6","after":"x"}}
wait 300
{"type":"control_request","id":"m3","operation":"queue.message.move","input":{"id":"followUp:1","before":"x"}}
wait 300
{"type":"control_request","id":"m4","operation":"queue.message.remove","input":{"id":"followUp:3"}}
wait 300
{"type":"query_request","id":"s1r","query":"turn.result","input":{"kind":"prompt","clientRef":"s2"}}
wait 300
{"type":"control_request","id":"m5","operation":"queue.message.remove","input":{"id":"steer:5"}}
wait 300
{"type":"query_request","id":"q3","query":"queue.messages.list","input":{}}
wait 300
{"type":"control_request","id":"m6","operation":"queue.message.update","input":{"id":"followUp:4","patch":{"text":"F1new"}}}
wait 300
{"type":"control_request","id":"m7","operation":"queue.message.update","input":{"id":"followUp:7","patch":{"text":5}}}
wait 300
{"type":"query_request","id":"q4","query":"queue.messages.list","input":{}}
wait 11000
{"type":"query_request","id":"q5","query":"queue.messages.list","input":{}}
wait 400
# 줄에 steer가 둘 이상일 때
{"type":"control_request","id":"u1","operation":"turn.prompt","input":{"text":"실행: sleep 9","clientRef":"t1"}}
wait 1500
{"type":"control_request","id":"u2","operation":"turn.prompt","input":{"text":"Q2","clientRef":"t2"}}
wait 300
{"type":"control_request","id":"u3","operation":"turn.prompt","input":{"text":"Q3","clientRef":"t3"}}
wait 300
{"type":"control_request","id":"u4","operation":"turn.follow_up","input":{"text":"G1"}}
wait 300
{"type":"query_request","id":"w1","query":"queue.messages.list","input":{}}
wait 300
{"type":"control_request","id":"w2","operation":"queue.message.move","input":{"id":"steer:8","after":"steer:9"}}
wait 300
{"type":"query_request","id":"w3","query":"queue.messages.list","input":{}}
wait 300
{"type":"control_request","id":"w4","operation":"queue.message.move","input":{"id":"steer:8","after":"x"}}
wait 300
{"type":"control_request","id":"w5","operation":"queue.message.remove","input":{"id":"followUp:8"}}
wait 300
{"type":"control_request","id":"w6","operation":"queue.message.remove","input":{"id":"steer:10"}}
wait 300
{"type":"query_request","id":"w7","query":"queue.messages.list","input":{}}
wait 11000
{"type":"query_request","id":"w8","query":"queue.messages.list","input":{}}
wait 400
# 주인이 abort_and_prompt
{"type":"control_request","id":"p1","operation":"turn.prompt","input":{"text":"실행: sleep 20","clientRef":"o1"}}
wait 1500
{"type":"control_request","id":"p2","operation":"turn.abort_and_prompt","input":{"text":"답글: 교체"},"idempotencyKey":"k-own"}
wait 4000
{"type":"query_request","id":"p3","query":"turn.result","input":{"kind":"prompt","clientRef":"o1"}}
wait 400
{"type":"query_request","id":"p4","query":"turn.steer_status","input":{"clientRef":"abort-and-prompt:KOWN"}}
wait 400
{"type":"control_request","id":"p5","operation":"turn.abort_and_prompt","input":{"text":"답글: 쉴때"}}
wait 3000
# 압축과 맥락 지우기
{"type":"control_request","id":"c1","operation":"turn.prompt","input":{"text":"아주긴글 1"}}
wait 2500
{"type":"control_request","id":"c2","operation":"turn.prompt","input":{"text":"아주긴글 2"}}
wait 2500
{"type":"control_request","id":"c3","operation":"turn.prompt","input":{"text":"아주긴글 3"}}
wait 2500
{"type":"control_request","id":"c4","operation":"turn.prompt","input":{"text":"아주긴글 4"}}
wait 2500
{"type":"query_request","id":"c5","query":"context.get","input":{}}
wait 400
{"type":"control_request","id":"c6","operation":"compaction.run","input":{}}
wait 6000
{"type":"query_request","id":"c7","query":"context.get","input":{}}
wait 400
{"type":"control_request","id":"c8","operation":"context.clear","input":{},"confirm":true}
wait 3000
{"type":"query_request","id":"c9","query":"context.get","input":{}}
wait 400
{"type":"control_request","id":"c10","operation":"turn.prompt","input":{"text":"답글: 지운 뒤"}}
wait 3000
{"type":"query_request","id":"c11","query":"session.last_assistant","input":{}}
wait 400
"""
FLOW_BUSY_SCRIPT = """
# 다른 연결이 도는 실행을 연다
{"type":"control_request","id":"b1","operation":"turn.prompt","input":{"text":"실행: sleep 6","clientRef":"n1"}}
wait 9000
"""
FLOW_OTHER_SCRIPT = """
# 주인이 아닌 연결의 abort_and_prompt
{"type":"control_request","id":"n2","operation":"turn.abort_and_prompt","input":{"text":"답글: 물러남"},"idempotencyKey":"k-other"}
wait 600
{"type":"control_request","id":"n3","operation":"turn.abort_and_prompt","input":{"text":"답글: 물러남"},"idempotencyKey":"k-other"}
wait 600
{"type":"query_request","id":"n4","query":"turn.steer_status","input":{"clientRef":"abort-and-prompt:KOTHER"}}
wait 600
{"type":"control_request","id":"n5","operation":"turn.steer","input":{"text":"x","clientRef":"abort-and-prompt:zz"}}
wait 600
{"type":"control_request","id":"n6","operation":"turn.abort_and_prompt","input":{"text":"답글: 키 없음"}}
wait 600
"""
FLOW_SCRIPT = FLOW_SCRIPT.replace("KOWN", hashlib.sha256(b"k-own").hexdigest())
FLOW_OTHER_SCRIPT = FLOW_OTHER_SCRIPT.replace("KOTHER", hashlib.sha256(b"k-other").hexdigest())
# 메타 대본(H-meta): 모델·사고·서비스 단계 조회와 제어, 세션 수명(브로커 소유라 거절), 도구·설정·진단 조회, 남는 연산의 미설치 응답.
META_SCRIPT = """
# 모델 조회
{"type":"query_request","id":"m1","query":"models.list","input":{}}
wait 600
{"type":"query_request","id":"m2","query":"models.current","input":{}}
wait 600
{"type":"query_request","id":"m3","query":"Q10","input":{}}
wait 600
{"type":"query_request","id":"m4","query":"models.list/current","input":{}}
wait 600
{"type":"query_request","id":"m5","query":"models.profiles.list","input":{}}
wait 600
{"type":"query_request","id":"m6","query":"models.profiles.list","input":{"x":1}}
wait 600
{"type":"query_request","id":"m7","query":"Q27","input":{}}
wait 600
{"type":"query_request","id":"m8","query":"providers.list/active","input":{}}
wait 600
{"type":"query_request","id":"m9","query":"providers.list/active","input":{"x":1}}
wait 600
# 모델 제어(추론하는 모델 r로 옮겨 사고 단계를 돌린다)
{"type":"control_request","id":"n0","operation":"model.set","input":{"id":"mock/r"}}
wait 800
{"type":"query_request","id":"n2","query":"models.current","input":{}}
wait 600
{"type":"control_request","id":"n3","operation":"model.profile.set","input":{"id":"nope"}}
wait 800
{"type":"control_request","id":"n4","operation":"model.profile.set","input":{}}
wait 800
{"type":"control_request","id":"n5","operation":"thinking.cycle","input":{}}
wait 800
{"type":"query_request","id":"n6","query":"models.current","input":{}}
wait 600
{"type":"control_request","id":"n7","operation":"thinking.cycle","input":{}}
wait 800
{"type":"control_request","id":"n7b","operation":"thinking.cycle","input":{}}
wait 800
{"type":"control_request","id":"n7c","operation":"thinking.cycle","input":{}}
wait 800
{"type":"control_request","id":"n7d","operation":"thinking.cycle","input":{}}
wait 800
{"type":"control_request","id":"n7e","operation":"thinking.cycle","input":{}}
wait 800
{"type":"control_request","id":"n8","operation":"service_tier.set","input":{"tier":"priority"}}
wait 800
{"type":"control_request","id":"n9","operation":"service_tier.set","input":{"tier":"bogus"}}
wait 800
{"type":"control_request","id":"n10","operation":"service_tier.set","input":{"tier":null}}
wait 800
{"type":"control_request","id":"n11","operation":"service_tier.set","input":{}}
wait 800
{"type":"control_request","id":"n12","operation":"model.set","input":{"id":"mock/m","thinkingLevel":"high"}}
wait 800
{"type":"query_request","id":"n13","query":"models.current","input":{}}
wait 600
{"type":"control_request","id":"n14","operation":"model.set","input":{"id":"mock/m","thinkingLevel":"bogus"}}
wait 800
{"type":"control_request","id":"n14b","operation":"thinking.cycle","input":{}}
wait 800
{"type":"control_request","id":"n1","operation":"model.cycle","input":{}}
wait 800
{"type":"control_request","id":"n15","operation":"model.cycle","input":{"x":1}}
wait 800
{"type":"control_request","id":"n16","operation":"model.set","input":{"id":"mock/m"}}
wait 800
# 세션 수명(브로커 소유)
{"type":"control_request","id":"s1","operation":"session.new","input":{}}
wait 500
{"type":"control_request","id":"s2","operation":"session.fork","input":{}}
wait 500
{"type":"control_request","id":"s3","operation":"session.resume","input":{"id":"x"}}
wait 500
{"type":"control_request","id":"s4","operation":"session.close","input":{}}
wait 500
{"type":"control_request","id":"s5","operation":"session.switch","input":{"id":"x"}}
wait 500
{"type":"control_request","id":"s6","operation":"session.branch","input":{"entryId":"x"}}
wait 500
{"type":"control_request","id":"s7","operation":"session.handoff","input":{}}
wait 500
{"type":"control_request","id":"s8","operation":"session.delete","input":{"id":"x"}}
wait 500
{"type":"control_request","id":"s9","operation":"session.delete","input":{"id":"x"},"confirm":true}
wait 500
{"type":"control_request","id":"s10","operation":"session.new","input":"x"}
wait 500
# 대화를 쌓은 뒤 기록 조회
{"type":"control_request","id":"t1","operation":"turn.prompt","input":{"text":"안녕","clientRef":"t1"}}
wait 3000
{"type":"control_request","id":"t2","operation":"turn.prompt","input":{"text":"실행: echo hi","clientRef":"t2"}}
wait 4000
{"type":"query_request","id":"t3","query":"transcript.list","input":{}}
wait 800
{"type":"query_request","id":"t4","query":"Q01","input":{}}
wait 800
{"type":"query_request","id":"t5","query":"transcript.body","input":{}}
wait 800
{"type":"query_request","id":"t6","query":"transcript.body","input":{"entryId":"nope"}}
wait 800
{"type":"query_request","id":"t7","query":"transcript.list","input":{},"cursor":"bogus"}
wait 800
{"type":"query_request","id":"t8","query":"transcript.list","input":{"checkpointToken":"x"}}
wait 800
{"type":"query_request","id":"t9","query":"session.checkpoint","input":{}}
wait 800
{"type":"query_request","id":"t10","query":"session.checkpoint","input":{"checkpointToken":"x"}}
wait 800
{"type":"query_request","id":"t11","query":"session.checkpoint","input":{"x":1}}
wait 800
{"type":"query_request","id":"t12","query":"session.branch_candidates","input":{}}
wait 800
{"type":"query_request","id":"t13","query":"session.progress","input":{}}
wait 800
{"type":"query_request","id":"t14","query":"session.progress","input":{"x":1}}
wait 800
{"type":"query_request","id":"t15","query":"session.checkpoint","input":{},"cursor":"x"}
wait 800
# 도구·설정·진단 조회
{"type":"query_request","id":"u1","query":"tools.list","input":{}}
wait 800
{"type":"query_request","id":"u2","query":"runtime.capabilities","input":{}}
wait 800
{"type":"query_request","id":"u3","query":"config.list/get","input":{}}
wait 800
{"type":"query_request","id":"u4","query":"extensions.list","input":{}}
wait 800
{"type":"query_request","id":"u5","query":"auth.providers","input":{}}
wait 800
{"type":"query_request","id":"u6","query":"workflow.gates.list","input":{}}
wait 800
{"type":"query_request","id":"u7","query":"skill.list/state","input":{}}
wait 800
{"type":"query_request","id":"u8","query":"goal.list/get","input":{}}
wait 800
{"type":"query_request","id":"u9","query":"artifact.read","input":{}}
wait 800
{"type":"query_request","id":"u10","query":"artifact.read","input":{"artifactId":"0","offset":0,"length":10}}
wait 800
{"type":"query_request","id":"u11","query":"resource.body","input":{}}
wait 800
{"type":"query_request","id":"u12","query":"diff.list_hunks","input":{}}
wait 800
{"type":"query_request","id":"u13","query":"diff.read_hunk","input":{}}
wait 800
# 도구·설정 제어
{"type":"control_request","id":"v1","operation":"tools.active.set","input":{"names":["read","bash"]}}
wait 800
{"type":"query_request","id":"v2","query":"tools.list","input":{}}
wait 800
{"type":"control_request","id":"v3","operation":"tools.active.set","input":{"names":["nope","read"]}}
wait 800
{"type":"control_request","id":"v4","operation":"tools.active.set","input":{"names":"x"}}
wait 800
{"type":"control_request","id":"v5","operation":"tools.active.set","input":{"names":[]}}
wait 800
{"type":"query_request","id":"v6","query":"tools.list","input":{}}
wait 800
{"type":"control_request","id":"v7","operation":"todo.replace","input":{"items":[{"name":"단계","tasks":[{"content":"할 일","status":"pending"}]}]}}
wait 800
{"type":"query_request","id":"v8","query":"todo.list","input":{}}
wait 800
{"type":"control_request","id":"v9","operation":"todo.replace","input":{"items":"x"}}
wait 800
{"type":"control_request","id":"v10","operation":"todo.replace","input":{}}
wait 800
{"type":"control_request","id":"v11","operation":"config.patch","input":{"patch":{"x":1}}}
wait 800
{"type":"control_request","id":"v12","operation":"config.patch","input":{"patch":"x"}}
wait 800
{"type":"control_request","id":"v13","operation":"config.patch","input":{"patch":{}}}
wait 800
{"type":"control_request","id":"v16","operation":"retry.last","input":{}}
wait 800
{"type":"control_request","id":"v17","operation":"auth.login","input":{"provider":"x"}}
wait 800
{"type":"control_request","id":"v18","operation":"host_tools.register","input":{"defs":[]}}
wait 800
{"type":"control_request","id":"v19","operation":"host_uri.register","input":{"defs":[]}}
wait 800
{"type":"control_request","id":"v20","operation":"extension.set_enabled","input":{"id":"x","on":true}}
wait 800
{"type":"control_request","id":"v21","operation":"workflow.gate_answer","input":{"id":"x","response":{}}}
wait 800
{"type":"control_request","id":"v22","operation":"workflow.plan_approve","input":{"id":"x","choice":"approve"}}
wait 800
{"type":"control_request","id":"v23","operation":"skill.invoke","input":{"name":"nope"}}
wait 800
{"type":"query_request","id":"v24","query":"config.list/get","input":{}}
wait 800
{"type":"query_request","id":"v25","query":"runtime.capabilities","input":{}}
wait 800
"""
META_DIFF_SCRIPT = """
# diff 조각(git 저장소)
{"type":"query_request","id":"d1","query":"diff.list_hunks","input":{}}
wait 1500
{"type":"query_request","id":"d2","query":"diff.list_hunks","input":{"fileId":"a.txt"}}
wait 1000
{"type":"query_request","id":"d3","query":"diff.read_hunk","input":{"fileId":"a.txt","hunkId":"0"}}
wait 1000
{"type":"query_request","id":"d4","query":"diff.read_hunk","input":{"fileId":"a.txt"}}
wait 1000
{"type":"query_request","id":"d5","query":"diff.read_hunk","input":{"fileId":"zz","hunkId":"0"}}
wait 1000
# 런타임 다시 읽기(마지막에 둔다: 원본은 응답 없이 호스트를 다시 띄워 이 연결과 뒤 대본이 끊긴다)
{"type":"control_request","id":"v15","operation":"runtime.reload","input":{"components":["skills"]}}
wait 800
{"type":"control_request","id":"v14","operation":"runtime.reload","input":{}}
wait 3000
"""
WATCH_SCRIPT = """
# 지켜보는 연결
wait 11500
"""


def _png(width, height, noisy):
    """코드로 만든 PNG. noisy면 압축이 안 되는 무늬(96 KiB 조각 나누기 확인용), 아니면 작은 그림."""
    rng = random.Random(7)
    rows = b"".join(b"\x00" + (bytes(rng.randrange(256) for _ in range(width * 3)) if noisy else bytes([x * 7 % 256 if k == 0 else 90 for x in range(width) for k in range(3)])) for _ in range(height))

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


def _frame(request_id, operation, **fields):
    return json.dumps({"type": "control_request", "id": request_id, "operation": operation, "input": fields}, ensure_ascii=False)


def _upload(tag, data, sha=None, mime="image/png", chunk=96 * 1024, finish=True):
    """begin → append 조각들 → finish 프레임. begin이 주는 id를 모르므로 id 자리는 `@<태그>`로 두고 `fill`이 바꾼다."""
    lines = [_frame(f"{tag}b", "turn.image.begin", mimeType=mime, byteLength=len(data), sha256=sha or hashlib.sha256(data).hexdigest())]
    for n, at in enumerate(range(0, len(data), chunk)):
        lines.append(_frame(f"{tag}a{n}", "turn.image.append", id=f"@{tag}", sequence=n, data=base64.b64encode(data[at:at + chunk]).decode()))
    if finish:
        lines.append(_frame(f"{tag}f", "turn.image.finish", id=f"@{tag}"))
    return lines


def _images_script():
    small, big = _png(24, 16, False), _png(200, 200, True)
    assert len(big) > 96 * 1024, len(big)
    out = ["# 정상 업로드와 교환 프롬프트(작은 그림, 한 조각)"]
    out += _upload("u1", small) + ['wait 700', _frame("p1", "turn.prompt", text="이 그림 봐", stagedImages=[{"id": "@u1"}], clientRef="i1"), "wait 4000"]
    out += ["# 조각이 둘 이상인 업로드(96 KiB 초과)와 교환"]
    out += _upload("u2", big) + ["wait 700", _frame("p2", "turn.prompt", text="큰 그림", stagedImages=[{"id": "@u2"}], clientRef="i2"), "wait 4000"]
    out += ["# 한 번 쓴 업로드 다시 쓰기"]
    out += [_frame("p3", "turn.prompt", text="또", stagedImages=[{"id": "@u1"}]), "wait 700"]
    out += ["# sha256 불일치"]
    out += _upload("u3", small, sha="0" * 64) + ["wait 700"]
    out += ["# 조각 상한 초과와 순서 어긋남"]
    out += [_frame("o1b", "turn.image.begin", mimeType="image/png", byteLength=len(big), sha256=hashlib.sha256(big).hexdigest()),
            _frame("o1a", "turn.image.append", id="@o1", sequence=0, data=base64.b64encode(big[:96 * 1024 + 3]).decode()),
            _frame("o1c", "turn.image.append", id="@o1", sequence=3, data="AAAA"), "wait 700"]
    out += ["# 시작 입력 검사"]
    out += [_frame("v1", "turn.image.begin", mimeType="image/bmp", byteLength=1, sha256="a" * 64),
            _frame("v2", "turn.image.begin", mimeType="image/png", byteLength=0, sha256="a" * 64),
            _frame("v3", "turn.image.begin", mimeType="image/png", byteLength=1, sha256="XYZ"),
            _frame("v4", "turn.image.begin", mimeType="image/png", byteLength=1, sha256="a" * 64, batchId=""),
            _frame("v5", "turn.image.begin", mimeType="image/png", byteLength=1, sha256="a" * 64, extra=1),
            _frame("v6", "turn.image.append", id="nope", sequence=0, data="AAAA"),
            _frame("v7", "turn.image.finish"),
            "wait 700"]
    out += ["# discard 뒤 사용"]
    out += _upload("u4", small) + [_frame("d1", "turn.image.discard", id="@u4"), _frame("d2", "turn.image.discard", id="@u4"),
                                   _frame("p4", "turn.prompt", text="버린 것", stagedImages=[{"id": "@u4"}]), "wait 700"]
    out += ["# 끝나지 않은 업로드 교환"]
    out += _upload("u5", small, finish=False) + [_frame("p5", "turn.prompt", text="덜 올림", stagedImages=[{"id": "@u5"}]), "wait 700"]
    out += ["# 섞인 입력과 틀린 stagedImages"]
    out += [_frame("m1", "turn.prompt", text="섞음", images=[{"data": base64.b64encode(small).decode(), "mimeType": "image/png"}], stagedImages=[{"id": "x"}]),
            _frame("m2", "turn.prompt", text="빈 목록", stagedImages=[]),
            _frame("m3", "turn.prompt", text="중복", stagedImages=[{"id": "x"}, {"id": "x"}]),
            _frame("m4", "turn.prompt", text="모르는 id", stagedImages=[{"id": "nope"}]),
            _frame("m5", "turn.prompt", text="  ", images=[{"data": "  "}]), "wait 700"]
    out += ["# 직접 images 프롬프트(글이 비어도 이미지가 있으면 받는다)"]
    direct = base64.b64encode(small).decode()
    out += [_frame("i1", "turn.prompt", text="직접", images=[{"data": direct, "mimeType": "image/png"}], clientRef="i3"), "wait 4000",
            _frame("i2", "turn.prompt", text=" ", images=[{"data": direct}], clientRef="i4"), "wait 4000",
            "# 도는 중에 넣는 이미지 프롬프트(steering 줄)",
            _frame("q1", "turn.prompt", text="실행: sleep 2", clientRef="i5"), "wait 800",
            _frame("q2", "turn.prompt", text="줄 선 그림", images=[{"data": direct, "mimeType": "image/png"}], clientRef="i6"), "wait 7000"]
    return "\n".join(out) + "\n"


IMAGES_SCRIPT = _images_script()


def run_images(env):
    """이미지 대본을 돌린다. 업로드 id는 호스트가 정하므로 `turn.image.begin`마다 응답을 기다려 `@<태그>`를 id로 바꿔 보낸다."""
    import threading
    proc = subprocess.Popen([RAW, WORK, ""], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True)
    lines, ids, lock = [], {}, threading.Lock()

    def read():
        for line in proc.stdout:
            with lock:
                lines.append(line)
    reader = threading.Thread(target=read, daemon=True)
    reader.start()

    def begin_id(request_id):
        deadline = time.time() + 10
        while time.time() < deadline:
            with lock:
                for line in lines:
                    if line.startswith("< ") and f'"id":"{request_id}"' in line.replace(" ", ""):
                        body = json.loads(line[2:])
                        return (body.get("result") or {}).get("id")
            time.sleep(0.05)
        return None

    for line in IMAGES_SCRIPT.splitlines():
        for tag, uid in ids.items():
            line = line.replace(f'"@{tag}"', json.dumps(uid))
        proc.stdin.write(line + "\n"); proc.stdin.flush()
        if '"turn.image.begin"' in line:
            request_id = json.loads(line)["id"]
            proc.stdin.write("wait 400\n"); proc.stdin.flush()
            uid = begin_id(request_id)
            if uid:
                ids[request_id[:-1]] = uid
    proc.stdin.close()
    proc.wait(timeout=120)
    reader.join(timeout=5)
    stderr = proc.stderr.read()
    return subprocess.CompletedProcess(proc.args, proc.returncode, "".join(lines), stderr)


def _permission_script():
    """도구 허락 대본. 요청 id·세션 id는 동적이므로 `"@req"`·`"@sid"` 자리를 `run_permission`이 직전 `permission.requests.list` 응답으로 바꾼다."""
    def prompt(tag, text, wait=900):
        return [_frame(tag, "turn.prompt", text=text, clientRef=tag), f"wait {wait}"]

    def listing(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "permission.requests.list", "input": {}}), "wait 500"]

    def respond(tag, option, **extra):
        return [_frame(tag, "permission.respond", sessionId="@sid", id="@req", optionId=option, **extra), "wait 2500"]

    def last(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "session.last_assistant", "input": {}}), "wait 400"]

    out = ["# 입력 검사(채널 켜기 전)"]
    out += [_frame("m1", "permission_mode.set", mode="ask"), _frame("m2", "permission_mode.set"), _frame("m3", "permission_mode.set", mode="allow"),
            _frame("m4", "permission_mode.set", mode="always-deny"), _frame("m5", "permission_mode.set", mode="always-allow"),
            _frame("r1", "permission.respond", sessionId="x", id="y", optionId="z"), _frame("r2", "permission.respond"),
            _frame("r3", "permission.respond", sessionId="s", id="y", optionId="z", extra=1),
            json.dumps({"type": "control_request", "id": "r4", "operation": "permission.respond", "input": []}),
            json.dumps({"type": "control_request", "id": "r5", "operation": "permission_mode.set"}), "wait 500"]
    out += listing("l1")
    out += [json.dumps({"type": "query_request", "id": "l2", "query": "Q33", "input": {"x": 1}}), json.dumps({"type": "query_request", "id": "l3", "query": "permission.requests.list", "input": []}),
            json.dumps({"type": "query_request", "id": "l4", "query": "permission.requests.list"}), json.dumps({"type": "query_request", "id": "l5", "query": "permission.requests.list", "input": {}, "cursor": "x"}),
            "wait 500"]
    out += ["# 채널 켜기와 입력 검사"]
    out += [_frame("c1", "permission.channel.set", enabled=True), _frame("c2", "permission.channel.set", enabled=True), _frame("c3", "permission.channel.set"),
            _frame("c4", "permission.channel.set", enabled="yes"), _frame("c5", "permission.channel.set", enabled=True, extra=1), "wait 500"]
    out += listing("l6")
    out += ["# 한 번 허락(allow_once), 허락에 한마디, 다시 응답"]
    out += prompt("a1", "실행: echo 허락됨 > allowed.txt") + listing("l7")
    out += [_frame("ra1", "permission.respond", sessionId="@sid", id="@req", optionId="allow_once", comment="한마디"),
            _frame("ra2", "permission.respond", sessionId="@sid", id="@req", optionId="nope"), "wait 500"]
    out += respond("ra3", "allow_once")
    out += [_frame("ra4", "permission.respond", sessionId="@sid", id="@req", optionId="allow_once"), "wait 500"] + last("la1")
    out += ["# 거절하며 한마디(reject_once)"]
    out += prompt("a2", "실행: echo 거절됨 > rejected.txt") + listing("l8") + respond("rb1", "reject_once", comment="지금은 하지 마세요") + last("la2")
    out += ["# 늘 허락(allow_always) 뒤 같은 도구는 묻지 않는다"]
    out += prompt("a3", "실행: echo 늘허락1") + listing("l9") + respond("rc1", "allow_always") + last("la3")
    out += prompt("a4", "실행: echo 늘허락2", 2500) + listing("l10") + last("la4")
    out += ["# 읽기 도구는 묻지 않는다"]
    out += prompt("a5", "그림읽기: allowed.txt", 2500) + listing("l11") + last("la5")
    out += ["# 채널을 끄면 기억이 비고 제공자 없음으로 거절한다"]
    out += [_frame("c6", "permission.channel.set", enabled=False), "wait 500"] + prompt("a6", "실행: echo 끈뒤 > after.txt", 2500) + listing("l12") + last("la6")
    out += ["# 요청이 떠 있을 때 채널을 끈다"]
    out += [_frame("c7", "permission.channel.set", enabled=True), "wait 500"] + prompt("a7", "실행: echo 끄는중 > off.txt") + listing("l13")
    out += [_frame("c8", "permission.channel.set", enabled=False), "wait 2500"] + listing("l14") + last("la7")
    out += ["# 요청이 떠 있을 때 턴을 멈춘다"]
    out += [_frame("c9", "permission.channel.set", enabled=True), "wait 500"] + prompt("a8", "실행: echo 멈춤 > stop.txt") + listing("l15")
    out += [_frame("ab1", "turn.abort"), "wait 2500"] + listing("l16")
    out += ["# 요청이 떠 있을 때 모드를 바꾼다(같은 모드는 그대로, 다른 모드는 취소)"]
    out += prompt("a9", "실행: echo 모드 > mode.txt") + listing("l17")
    out += [_frame("m6", "permission_mode.set", mode="prompt"), "wait 500"] + listing("l18")
    out += [_frame("m7", "permission_mode.set", mode="allow"), "wait 2500"] + listing("l19") + last("la8")
    out += ["# deny 모드"]
    out += [_frame("m8", "permission_mode.set", mode="deny"), "wait 400"] + prompt("a10", "실행: echo 거부 > denied.txt", 2500) + last("la9")
    out += ["# allow로 되돌리면 그대로 실행"]
    out += [_frame("m9", "permission_mode.set", mode="allow"), "wait 400"] + prompt("a11", "실행: echo 다시허용 > again.txt", 2500) + last("la10")
    return "\n".join(out) + "\n"


PERMISSION_SCRIPT = _permission_script()


def run_permission(env):
    """도구 허락 대본을 돌린다. `permission.requests.list`를 보낼 때마다 응답을 기다려 첫 요청의 id와 세션 id를 `@req`·`@sid` 자리에 넣는다."""
    import threading
    proc = subprocess.Popen([RAW, WORK, ""], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True)
    lines, lock = [], threading.Lock()

    def read():
        for line in proc.stdout:
            with lock:
                lines.append(line)
    reader = threading.Thread(target=read, daemon=True)
    reader.start()

    def listed(request_id):
        deadline = time.time() + 10
        while time.time() < deadline:
            with lock:
                for line in lines:
                    if line.startswith("< ") and f'"id":"{request_id}"' in line.replace(" ", ""):
                        result = json.loads(line[2:]).get("result") or {}
                        requests = result.get("requests") or []
                        return result.get("sessionId"), (requests[0]["id"] if requests else None)
            time.sleep(0.05)
        return None, None

    sid, req = "none", "none"
    for line in PERMISSION_SCRIPT.splitlines():
        line = line.replace('"@sid"', json.dumps(sid)).replace('"@req"', json.dumps(req))
        proc.stdin.write(line + "\n"); proc.stdin.flush()
        if '"permission.requests.list"' in line and '"type": "query_request"' in line and '"input": {}' in line:
            request_id = json.loads(line)["id"]
            proc.stdin.write("wait 400\n"); proc.stdin.flush()
            found_sid, found_req = listed(request_id)
            sid = found_sid or sid
            req = found_req or "none"
    proc.stdin.close()
    proc.wait(timeout=120)
    reader.join(timeout=5)
    return subprocess.CompletedProcess(proc.args, proc.returncode, "".join(lines), proc.stderr.read())


def _ask_script():
    """질문(ask) 대본. 요청 id·세션 id는 동적이므로 `"@req"`·`"@sid"` 자리를 `run_ask`가 직전 `ask.requests.list` 응답으로 바꾼다.
    `@reconnect` 줄은 연결을 닫고 새로 연다(연결이 끊겨도 대기 중인 질문이 남는지)."""
    def prompt(tag, text, wait=3500):
        return [_frame(tag, "turn.prompt", text=text, clientRef=tag), f"wait {wait}"]

    def listing(tag):
        out = [json.dumps({"type": "query_request", "id": tag, "query": "ask.requests.list", "input": {}}), "wait 500"]
        if os.environ.get("HOST_PROBE_Q12"):  # 원본 대 재구현 Q12(워크플로 게이트) 측정용: 목록 조회마다 Q12도 묻는다
            out += [json.dumps({"type": "query_request", "id": tag + "g", "query": "Q12", "input": {}}), "wait 300"]
        return out

    def answer(tag, answer, wait=1500, id="@req"):
        return [_frame(tag, "ask.answer", id=id, answer=answer), f"wait {wait}"]

    def value(text):
        return {"kind": "value", "value": text}

    def last(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "session.last_assistant", "input": {}}), "wait 400"]

    def result(tag, ref):
        return [json.dumps({"type": "query_request", "id": tag, "query": "turn.result", "input": {"kind": "prompt", "clientRef": ref}}), "wait 400"]

    forward = {"kind": "control", "controlId": "navigation_forward"}
    out = ["# 입력 검사(질문 전)"]
    out += [_frame("e1", "ask.answer"), _frame("e2", "ask.answer", id="x"), _frame("e3", "ask.answer", id="", answer="a"),
            _frame("e4", "ask.answer", id="x", answer="a", extra=1), _frame("e5", "ask.answer", id="x", answer=None),
            _frame("e6", "ask.answer", id="x", answer=value("예")), _frame("e7", "ask.answer", id=7, answer="a"),
            json.dumps({"type": "control_request", "id": "e8", "operation": "ask.answer", "input": []}), "wait 500"]
    out += listing("l1")
    out += [json.dumps({"type": "query_request", "id": "l2", "query": "Q34", "input": {"x": 1}}), json.dumps({"type": "query_request", "id": "l3", "query": "ask.requests.list", "input": []}),
            json.dumps({"type": "query_request", "id": "l4", "query": "Q34"}), json.dumps({"type": "query_request", "id": "l5", "query": "ask.requests.list", "input": {}, "cursor": "x"}),
            "wait 500"]
    out += ["# 질문이 뜬다: 조회와 잘못된 답"]
    out += prompt("a1", "질문") + listing("l6")
    for n, bad in enumerate(["안전하게", {}, {"kind": "value"}, value("없는 선택"), {"kind": "value", "value": "안전하게", "extra": 1}, forward,
                              {"kind": "value", "value": 7}, {"kind": "other", "value": "안전하게"}, ["안전하게"]]):
        out += answer(f"b{n}", bad, 400)
    out += answer("b9", value("안전하게"), 400, id="no-such-id")
    out += listing("l7")
    out += ["# 올바른 답 뒤 같은 요청에 다시 답"]
    out += answer("b10", value("안전하게"), 2500) + answer("b11", value("안전하게"), 500) + listing("l8") + result("t1", "a1") + last("la1")
    out += ["# 기타(직접 입력)로 넘어가 글로 답한다"]
    out += prompt("a2", "질문") + listing("l9") + answer("c1", value("Other (type your own)"), 1500) + listing("l10")
    out += answer("c2", value("   "), 400) + answer("c3", {"kind": "control", "controlId": "navigation_forward"}, 400) + answer("c4", value("직접 쓴 답\n둘째 줄"), 2500) + listing("l11") + last("la2")
    out += ["# 복수 선택 질문: 고르고 마친다"]
    out += prompt("a3", "묻기: 복수") + listing("l12") + answer("d1", forward, 400)
    out += answer("d2", value("X"), 1500) + listing("l13") + answer("d3", value("Y"), 1500) + listing("l14") + answer("d4", value("X"), 1500) + listing("l15")
    out += answer("d5", forward, 2500) + listing("l16") + last("la3")
    out += ["# 질문 둘: 첫 질문 고르고 둘째에서 빈 채로 넘기려 하고 고른 뒤 마친다"]
    out += prompt("a4", "묻기: 둘") + listing("l17") + answer("f1", value("나"), 1500) + listing("l18")
    out += answer("f2", forward, 1500) + listing("l19") + answer("f3", value("Z"), 1500) + answer("f4", forward, 2500) + listing("l20") + last("la4")
    out += ["# 잘못된 인자의 질문"]
    out += prompt("a5", "묻기: 잘못", 3000) + listing("l21") + last("la5")
    out += ["# 질문 중 다른 제어: steer·프롬프트·이름 바꾸기"]
    out += prompt("a6", "묻기: 복수") + listing("l22")
    out += [_frame("o1", "turn.steer", text="끼어들기", clientRef="st1"), _frame("o2", "turn.prompt", text="안녕 줄서기", clientRef="a7"),
            _frame("o3", "session.rename", name="질문중 이름"), "wait 800"]
    out += listing("l23") + answer("g1", value("Y"), 1500) + listing("l24") + answer("g2", forward, 5000) + listing("l24b") + last("la6") + result("t2", "a6") + result("t3", "a7")
    out += ["# 질문 중 turn.abort"]
    out += prompt("a8", "묻기: 둘") + listing("l25") + [_frame("ab1", "turn.abort"), "wait 2500"] + listing("l26") + answer("h1", value("가"), 500) + result("t4", "a8") + last("la8")
    out += ["# 질문 중 turn.abort_and_prompt"]
    out += prompt("a9", "묻기: 복수") + listing("l27") + [_frame("ab2", "turn.abort_and_prompt", text="안녕 바꿔치기", clientRef="a10"), "wait 3500"] + listing("l28") + result("t5", "a9") + result("t6", "a10") + last("la9")
    # 재구현은 turn.abort_and_prompt가 없어(설치되지 않음) a9의 질문이 남으므로, 뒤 구획이 번지지 않게 둘 다 turn.abort로 정리한다.
    out += [_frame("ab2b", "turn.abort"), "wait 2000"]
    out += ["# 연결이 끊겨도 대기 중인 질문은 남는다"]
    out += prompt("a11", "묻기: 복수") + ["@reconnect"] + listing("l29") + answer("i1", value("Z"), 1500) + listing("l30") + answer("i2", forward, 3000) + listing("l31") + last("la11") + result("t7", "a11")
    out += ["# 질문 중 model.set 뒤에 답한다(상류 #7757: ordered 제어가 턴을 기다려 답이 막힐 수 있다), 그다음 turn.abort"]
    out += prompt("a12", "묻기: 복수") + listing("l32") + [_frame("ms1", "model.set", id="mock/m"), "wait 800"] + answer("j1", value("X"), 2500) + listing("l33")
    out += [_frame("ab3", "turn.abort"), "wait 3000"] + listing("l34") + result("t8", "a12")
    return "\n".join(out) + "\n"


ASK_SCRIPT = _ask_script()


def _gates_script():
    """워크플로 게이트(Q12·`workflow.gate_answer`) 대본. `"@gate"`는 직전 Q12 응답의 첫 대기 게이트 id, `"@old"`는 그 앞 게이트 id,
    `"@sid"`는 세션 id로 `run_gates`가 바꾼다. 브로커가 띄운 호스트(`--via-broker`)에서만 질문이 게이트가 된다."""
    def q12(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "Q12", "input": {}}), "wait 400"]

    def gate(tag, response, wait=1200, id="@gate", key=None, op="workflow.gate_answer", **extra):
        frame = {"type": "control_request", "id": tag, "operation": op, "input": {"id": id, "response": response, "expectedSessionId": "@sid", **extra}}
        if key is not None:
            frame["idempotencyKey"] = key
        return [json.dumps(frame, ensure_ascii=False), f"wait {wait}"]

    def prompt(tag, text, wait=3500):
        return [_frame(tag, "turn.prompt", text=text, clientRef=tag), f"wait {wait}"]

    def last(tag):
        return [json.dumps({"type": "query_request", "id": tag, "query": "session.last_assistant", "input": {}}), "wait 400"]

    def result(tag, ref):
        return [json.dumps({"type": "query_request", "id": tag, "query": "turn.result", "input": {"kind": "prompt", "clientRef": ref}}), "wait 400"]

    out = ["# 질문 전: 게이트 없음과 입력 검사"]
    out += q12("g0")
    out += [json.dumps({"type": "control_request", "id": "e1", "operation": "workflow.gate_answer", "input": {}}),
            json.dumps({"type": "control_request", "id": "e2", "operation": "workflow.gate_answer", "input": {"id": "nope", "response": {"selected": ["a"]}}}),
            json.dumps({"type": "control_request", "id": "e3", "operation": "workflow.plan_approve", "input": {"id": "nope", "choice": "x"}}),
            json.dumps({"type": "control_request", "id": "e4", "operation": "workflow.gate_answer", "input": []}), "wait 600"]
    out += ["# 단일 선택 질문이 뜬다"]
    out += prompt("a1", "질문") + q12("g1")
    out += ["# 잘못된 답은 게이트를 그대로 둔다"]
    out += gate("b1", {"selected": ["없는 선택"]}) + gate("b2", "안전하게") + gate("b3", {}) + gate("b4", {"selected": ["안전하게", "빠르게"]})
    out += gate("b5", {"selected": ["안전하게"], "other": True, "custom": "x"}) + gate("b6", {"selected": [], "other": True}) + gate("b7", {"action": "clarify"})
    out += gate("b8", {"selected": ["안전하게"]}, id="nope", key="k0") + gate("b9", {"selected": ["안전하게"], "extra": 1}) + q12("g2")
    out += ["# 올바른 답: 같은 키 재생·다른 본문 충돌·키 없는 재답"]
    out += gate("c1", {"selected": ["안전하게"]}, 2500, key="k1") + gate("c2", {"selected": ["안전하게"]}, 400, key="k1")
    out += gate("c3", {"selected": ["빠르게"]}, 400, key="k1") + gate("c4", {"selected": ["안전하게"]}, 400, key="k2") + gate("c5", {"selected": ["안전하게"]}, 400)
    out += q12("g3") + result("t1", "a1") + last("la1")
    out += ["# 기타(직접 입력)"]
    out += prompt("a2", "질문") + q12("g4") + gate("d1", {"selected": [], "other": True, "custom": "직접 쓴 답\n둘째 줄"}, 2500, key="k3") + q12("g5") + last("la2")
    out += ["# 되묻기"]
    out += prompt("a3", "질문") + q12("g6") + gate("e5", {"action": "clarify", "question": "무엇이 다른가요?"}, 2500, key="k4") + q12("g7") + last("la3")
    out += ["# 복수 선택"]
    out += prompt("a4", "묻기: 복수") + q12("g8") + gate("f1", {"selected": []}, 400) + gate("f2", {"selected": ["X", "Y"]}, 2500, key="k5") + q12("g9") + last("la4")
    out += ["# 질문 둘: 차례로 게이트가 뜬다"]
    out += prompt("a5", "묻기: 둘") + q12("g10") + gate("h1", {"selected": ["나"]}, 1500, key="k6") + q12("g11")
    out += gate("h2", {"selected": []}, 2500, key="k7") + q12("g12") + last("la5")
    out += ["# 대기 중 abort"]
    out += prompt("a6", "질문") + q12("g13") + [_frame("x1", "turn.abort"), "wait 1500"] + q12("g14")
    out += gate("x2", {"selected": ["안전하게"]}, 600, key="k8") + last("la6")
    out += ["# 질문 대기 중 재생"]
    out += prompt("a7", "질문", 3000) + ["@reconnect"] + q12("g15") + gate("y1", {"selected": ["빠르게"]}, 2500, key="k9") + q12("g16") + last("la7")
    out += ["# 이벤트 재생: 게이트 이벤트가 링에 남는가", json.dumps({"type": "event_replay", "id": "r1"}), "wait 1500"]
    return "\n".join(out)


GATES_SCRIPT = _gates_script()


def run_gates(env):
    """게이트 대본을 돌린다. Q12 응답마다 첫 대기 게이트 id와 세션 id를 `@gate`·`@sid` 자리에 넣는다(`@old`는 앞서 본 다른 게이트)."""
    import threading
    state = {"sid": "none", "gate": "none", "old": "none"}
    lines, lock = [], threading.Lock()
    stderr = []

    def start():
        proc = subprocess.Popen([RAW, WORK, ""], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True)

        def read():
            for line in proc.stdout:
                with lock:
                    lines.append(line)
        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        return proc, reader

    def finish(proc, reader):
        proc.stdin.close()
        proc.wait(timeout=120)
        reader.join(timeout=5)
        stderr.append(proc.stderr.read())

    def listed(request_id):
        deadline = time.time() + 10
        while time.time() < deadline:
            with lock:
                for line in lines:
                    if line.startswith("< ") and f'"id":"{request_id}"' in line.replace(" ", ""):
                        body = json.loads(line[2:])
                        items = [i for i in (body.get("page") or {}).get("items") or [] if i.get("tag") == "pending"]
                        return items[0]["gate_id"] if items else None
            time.sleep(0.05)
        return None

    proc, reader = start()
    for line in GATES_SCRIPT.splitlines():
        if line == "@reconnect":
            finish(proc, reader)
            proc, reader = start()
            continue
        line = line.replace('"@gate"', json.dumps(state["gate"])).replace('"@old"', json.dumps(state["old"])).replace('"@sid"', json.dumps(VIA_BROKER_SESSION or state["sid"]))
        proc.stdin.write(line + "\n"); proc.stdin.flush()
        if '"query": "Q12"' in line:
            proc.stdin.write("wait 400\n"); proc.stdin.flush()
            gate_id = listed(json.loads(line)["id"])
            if gate_id and gate_id != state["gate"]:
                state["old"] = state["gate"]
                state["gate"] = gate_id
    finish(proc, reader)
    return subprocess.CompletedProcess(proc.args, proc.returncode, "".join(lines), " ".join(x.strip() for x in stderr).strip())


def run_ask(env):
    """질문 대본을 돌린다. `ask.requests.list` 응답마다 첫 요청의 id와 세션 id를 `@req`·`@sid` 자리에 넣고, `@reconnect`에서 연결을 새로 연다."""
    import threading
    state = {"sid": "none", "req": "none"}
    lines, lock = [], threading.Lock()
    stderr = []

    def start():
        proc = subprocess.Popen([RAW, WORK, ""], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True)

        def read():
            for line in proc.stdout:
                with lock:
                    lines.append(line)
        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        return proc, reader

    def finish(proc, reader):
        proc.stdin.close()
        proc.wait(timeout=120)
        reader.join(timeout=5)
        stderr.append(proc.stderr.read())

    def listed(request_id):
        deadline = time.time() + 10
        while time.time() < deadline:
            with lock:
                for line in lines:
                    if line.startswith("< ") and f'"id":"{request_id}"' in line.replace(" ", ""):
                        body = json.loads(line[2:])
                        items = (body.get("page") or {}).get("items") or []
                        return (items[0].get("sessionId") if items else None), (items[0]["id"] if items else None)
            time.sleep(0.05)
        return None, None

    proc, reader = start()
    for line in ASK_SCRIPT.splitlines():
        if line == "@reconnect":
            finish(proc, reader)
            proc, reader = start()
            continue
        line = line.replace('"@sid"', json.dumps(state["sid"])).replace('"@req"', json.dumps(state["req"]))
        proc.stdin.write(line + "\n"); proc.stdin.flush()
        if '"ask.requests.list"' in line and '"type": "query_request"' in line and '"input": {}' in line:
            request_id = json.loads(line)["id"]
            proc.stdin.write("wait 400\n"); proc.stdin.flush()
            sid, req = listed(request_id)
            state["sid"] = sid or state["sid"]
            state["req"] = req or "none"
    finish(proc, reader)
    return subprocess.CompletedProcess(proc.args, proc.returncode, "".join(lines), " ".join(x.strip() for x in stderr).strip())


def prepare_git_repo():
    """작업 폴더를 git 저장소로 만든다: 파일 셋을 커밋한 뒤 하나는 고치고, 하나는 지우고, 하나는 추가(`add -N`)하고, 하나는 추적하지 않는다."""
    git = ["git", "-c", "user.name=probe", "-c", "user.email=probe@example.invalid", "-C", WORK]
    subprocess.run(git + ["init", "-q"], check=True)
    for name in ("a.txt", "b.txt", "c.txt"):
        open(f"{WORK}/{name}", "w").write(f"{name} 원본\n")
    subprocess.run(git + ["add", "a.txt", "b.txt", "c.txt"], check=True)
    subprocess.run(git + ["commit", "-q", "-m", "첫 커밋"], check=True)
    open(f"{WORK}/a.txt", "a").write("고친 줄\n")
    os.remove(f"{WORK}/b.txt")
    open(f"{WORK}/d.txt", "w").write("추적 안 함\n")
    open(f"{WORK}/e.txt", "w").write("새 파일\n")
    subprocess.run(git + ["add", "-N", "e.txt"], check=True)


# 확장 명령 대본: 원본 SDK 호스트의 `turn.prompt`는 확장 명령(`registerCommand`)을 실행하지 않고 글 그대로 모델에 보낸다
# (실측 2026-11-30: 처리기 기록 없음·요청 사용자 글이 "/say hi"). 확장은 `launch`가 agent 폴더에 놓는다.
EXTCMD_EXT = r"""import { appendFileSync } from "node:fs";
const log = (o: any) => appendFileSync(process.env.HOME + "/ext.log", JSON.stringify(o) + "\n");
export default function (gjc: any) {
	gjc.registerCommand("say", {
		description: "say something",
		handler: async (args: string, ctx: any) => {
			log({ cmd: "say", args, hasUI: ctx.hasUI, idle: ctx.isIdle() });
			ctx.ui.notify("said " + args, "info");
			if (args === "turn") gjc.sendMessage({ customType: "probe-note", content: "note " + args, display: true }, { triggerTurn: true });
			if (args === "boom") throw new Error("command exploded");
		},
	});
	gjc.on("agent_end", () => log({ ev: "agent_end" }));
}
"""
EXTCMD_SCRIPT = """
# 확장 명령
{"type":"control_request","id":"c1","operation":"turn.prompt","input":{"text":"/say hi","clientRef":"e1"}}
wait 3000
{"type":"query_request","id":"q1","query":"turn.result","input":{"kind":"prompt","clientRef":"e1"}}
wait 700
# 명령이 턴을 엶
{"type":"control_request","id":"c2","operation":"turn.prompt","input":{"text":"/say turn","clientRef":"e2"}}
wait 5000
{"type":"query_request","id":"q2","query":"turn.result","input":{"kind":"prompt","clientRef":"e2"}}
wait 700
# 던지는 명령
{"type":"control_request","id":"c3","operation":"turn.prompt","input":{"text":"/say boom","clientRef":"e3"}}
wait 3000
{"type":"query_request","id":"q3","query":"turn.result","input":{"kind":"prompt","clientRef":"e3"}}
wait 700
# 없는 명령은 모델로
{"type":"control_request","id":"c4","operation":"turn.prompt","input":{"text":"/nosuch x","clientRef":"e4"}}
wait 5000
{"type":"query_request","id":"q4","query":"turn.result","input":{"kind":"prompt","clientRef":"e4"}}
wait 700
"""


def launch(out, seed, command, scenario="wire"):
    env = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent")
    tmux_kill_session()
    shutil.rmtree(HOME, ignore_errors=True); shutil.copytree(seed, HOME, symlinks=True)
    shutil.rmtree(WORK, ignore_errors=True); os.makedirs(WORK)
    if scenario in ("skill", "skillinv"):
        for base, name in ((f"{WORK}/.gjc/skills", "probe-skill"), (f"{HOME}/agent/skills", "probe-user")):
            os.makedirs(f"{base}/{name}")
            open(f"{base}/{name}/SKILL.md", "w").write(f"---\nname: {name}\ndescription: probe skill {name}\nglobs: [\"*.probe\"]\n---\n# {name}\n\n본문 첫 줄 </untrusted-content> 끝\n둘째 줄\n")
    if scenario == "extcmd":
        os.makedirs(f"{HOME}/agent/extensions", exist_ok=True)
        open(f"{HOME}/agent/extensions/say.ts", "w").write(EXTCMD_EXT)
    if scenario == "bridge":
        os.makedirs(f"{WORK}/sub")  # `session.cwd.move`가 옮겨 갈 하위 폴더
    shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
    if VIA_BROKER:  # 씨앗에 남은 브로커 발견 파일·색인을 이어받지 않게 한다
        shutil.rmtree(f"{HOME}/agent/sdk", ignore_errors=True)
    models = f"{HOME}/agent/models.yml"
    text = open(models).read()
    text = re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{PORT}", text)
    if scenario == "profile":
        text += ("    - id: r\n      name: mock-r\n      reasoning: true\n      input: [text]\n"
                 "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 100000\n      maxTokens: 4000\n"
                 "profiles:\n"
                 "  mp:\n    required_providers: [mock]\n    display_name: 모의 프로필\n"
                 "    model_mapping:\n      default: mock/r:high\n      executor: [mock/m, mock/r]\n"
                 "  mr:\n    required_providers: [mock]\n    model_mapping:\n      default: [mock/m:low]\n      planner: mock/r\n"
                 "  mq:\n    required_providers: [nobody]\n    model_mapping:\n      default: nobody/x\n")
    if scenario in ("controls", "meta", "planmodel"):
        text += ("    - id: r\n      name: mock-r\n      reasoning: true\n      input: [text]\n"
                 "      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 100000\n      maxTokens: 4000\n")
    open(models, "w").write(text)
    if scenario == "planmodel":
        open(f"{HOME}/agent/config.yml", "w").write(os.environ.get("HOST_PROBE_CFG", "modelRoles:\n  plan: mock/r\n"))
    mock = subprocess.Popen([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{HOME}/mock.jsonl"],
                            env=dict(os.environ, MOCK_REQUEST_DUMP=f"{HOME}/requests.jsonl"))
    time.sleep(0.5)
    line = " ".join(command)
    stderr_file = "host.stderr"
    if VIA_BROKER:
        line, stderr_file = f"{VIA_BROKER} sdk broker-internal --agent-dir {HOME}/agent", "broker.stderr"
    subprocess.run(TMX + ["new-session", "-d", "-s", TMUX, "-x", "160", "-y", "50", "-c", WORK,
                    f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off PATH=/root/.bun/bin:{os.environ.get('PATH', '/usr/bin:/bin')} {line} 2>{HOME}/{stderr_file}"], check=True)
    try:
        if VIA_BROKER:
            create_via_broker(command, env)
        sdk = f"{WORK}/.gjc/state/sdk"
        deadline = time.time() + 40
        while time.time() < deadline and not (os.path.isdir(sdk) and any(n.endswith(".json") and not n.startswith(".") for n in os.listdir(sdk))):
            time.sleep(0.2)
        time.sleep(1.5)
        names = sorted(n for n in os.listdir(sdk) if not n.startswith(".")) if os.path.isdir(sdk) else []
        head = [f"# endpoint 파일 {len(names)}개"]
        for n in names:
            st = os.stat(f"{sdk}/{n}")
            body = json.load(open(f"{sdk}/{n}"))
            head.append(f"# endpoint 키 {sorted(body)} version={body.get('version')} url={re.sub(r':[0-9]+/', ':<port>/', str(body.get('url')))} "
                        f"token길이={len(str(body.get('token')))} pid있음={isinstance(body.get('pid'), int)} 파일권한={oct(st.st_mode & 0o777)} 폴더권한={oct(os.stat(sdk).st_mode & 0o777)}")
        if scenario == "queue":
            watcher = subprocess.Popen([RAW, WORK, "turn_stream"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True)
            watcher.stdin.write(WATCH_SCRIPT); watcher.stdin.close()
            time.sleep(0.3)
            done = subprocess.run([RAW, WORK, ""], input=QUEUE_SCRIPT, env=env, capture_output=True, text=True, timeout=120)
            watcher.wait(timeout=60)
            stdout = done.stdout + watcher.stdout.read() + "".join(f"{line}\n" for line in session_entries())
            stderr = (done.stderr + watcher.stderr.read()).strip()
        else:
            if scenario == "flow":
                done = subprocess.run([RAW, WORK, ""], input=FLOW_SCRIPT, env=env, capture_output=True, text=True, timeout=300)
                stdout, stderr = done.stdout, done.stderr.strip()
                # 다른 연결이 도는 실행을 열고, 또 다른 연결이 그 실행에서 abort_and_prompt를 보낸다.
                busy = subprocess.Popen([RAW, WORK, ""], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True)
                busy.stdin.write(FLOW_BUSY_SCRIPT); busy.stdin.close()
                time.sleep(0.8)  # 도구 대기 시작 뒤 2초(steer가 bash를 접는 유예) 안에 닿게 한다
                other = subprocess.run([RAW, WORK, ""], input=FLOW_OTHER_SCRIPT, env=env, capture_output=True, text=True, timeout=60)
                busy.wait(timeout=60)
                stdout += busy.stdout.read() + other.stdout + "".join(f"{line}\n" for line in session_entries())
                stderr = (stderr + " " + busy.stderr.read().strip() + " " + other.stderr.strip()).strip()
            elif scenario in ("images", "permission", "ask", "gates"):
                done = {"images": run_images, "permission": run_permission, "ask": run_ask, "gates": run_gates}[scenario](env)
                stdout, stderr = done.stdout, done.stderr.strip()
            else:
                script = {"controls": CONTROLS_SCRIPT, "bridge": BRIDGE_SCRIPT, "goal": GOAL_SCRIPT, "plan": PLAN_SCRIPT, "skill": SKILL_SCRIPT, "skillinv": SKILL_INVOKE_SCRIPT, "profile": PROFILE_SCRIPT, "bashop": BASHOP_SCRIPT, "meta": META_SCRIPT, "planmodel": PLANMODEL_SCRIPT, "extcmd": EXTCMD_SCRIPT}.get(scenario, SCRIPT)
                if os.environ.get("HOST_PROBE_SCRIPT"):  # 탐색용: 대본 파일로 바꿔 돌린다
                    script = open(os.environ["HOST_PROBE_SCRIPT"]).read()
                done = subprocess.run([RAW, WORK, ""], input=script, env=env, capture_output=True, text=True, timeout=300)
                stdout, stderr = done.stdout, done.stderr.strip()
            if scenario in ("controls", "bridge", "permission", "goal", "skill", "skillinv", "profile", "bashop", "ask", "gates", "meta", "planmodel"):
                stdout += "".join(f"{line}\n" for line in session_entries())
            if scenario == "extcmd":
                log = f"{HOME}/ext.log"
                stdout += "# 확장 기록\n" + "".join(f"= 확장 {line}" for line in (open(log).readlines() if os.path.exists(log) else []))
            if scenario in ("bridge", "meta"):
                prepare_git_repo()
                done = subprocess.run([RAW, WORK, ""], input=BRIDGE_DIFF_SCRIPT if scenario == "bridge" else META_DIFF_SCRIPT, env=env, capture_output=True, text=True, timeout=120)
                stdout += done.stdout
                stderr = (stderr + " " + done.stderr.strip()).strip()
        stdout += "".join(f"{line}\n" for line in model_tools())
        if scenario in ("bashop", "planmodel"):
            stdout += "".join(f"{line}\n" for line in model_messages())
        with open(out, "w") as f:
            f.write("\n".join(head) + "\n" + stdout)
            if stderr:
                f.write("# stderr " + stderr + "\n")
        print(f"{out}: {len(stdout.splitlines())}줄, 종료 {done.returncode}")
        dump_stall(stdout, out)
    finally:
        if VIA_BROKER:
            close_via_broker(env)
        tmux_kill_session()
        mock.terminate()


def broker_cli(env, *args):
    return subprocess.run([VIA_BROKER, "sdk", "session", "raw", "global", *args], env=env, capture_output=True, text=True, timeout=120, cwd=WORK)


def create_via_broker(command, env):
    """브로커가 뜨길 기다려 `session.create`로 호스트를 만든다. 만든 세션 id는 `VIA_BROKER_SESSION`에 둔다."""
    global VIA_BROKER_SESSION
    deadline = time.time() + 40
    while time.time() < deadline and not os.path.exists(f"{HOME}/agent/sdk/broker.json"):
        time.sleep(0.2)
    request = {"cwd": WORK}
    if "--model" in command and command.index("--model") + 1 < len(command):
        request["modelId"] = command[command.index("--model") + 1]
    done = broker_cli(env, "--op", "session.create", "--json-input", json.dumps(request), "--idempotency-key", "host-probe-create")
    try:
        VIA_BROKER_SESSION = json.loads(done.stdout)["result"]["sessionId"]
    except (ValueError, KeyError):
        raise SystemExit(f"브로커 session.create가 실패했다: {done.stdout[-600:]} {done.stderr[-300:]}")


VIA_BROKER_SESSION = None


def close_via_broker(env):
    """만든 호스트를 브로커로 닫는다(호스트는 자기 프로세스 그룹이라 tmux를 닫아도 남는다)."""
    if VIA_BROKER_SESSION:
        broker_cli(env, "--op", "session.close", "--json-input", json.dumps({"sessionId": VIA_BROKER_SESSION}), "--idempotency-key", "host-probe-close")


def dump_stall(stdout, out):
    """답을 받지 못한 요청이 있으면 호스트가 멎은 것이다: 프로세스가 살아 있는 동안 스레드별 상태를 `<out>.stall`에 남긴다(진단용)."""
    asked = set(re.findall(r'^> \{"type":"(?:control|query)_request","id":"([^"]+)"', stdout, re.M))
    answered = set(re.findall(r'^< \{"type":"(?:control|query)_response","id":"([^"]+)"', stdout, re.M))
    missing = sorted(asked - answered)
    if not missing:
        return
    sdk = f"{WORK}/.gjc/state/sdk"
    pids = []
    for n in (os.listdir(sdk) if os.path.isdir(sdk) else []):
        try:
            pids.append(json.load(open(f"{sdk}/{n}"))["pid"])
        except (OSError, ValueError, KeyError):
            pass
    lines = [f"답 없는 요청 {missing}"]
    for pid in pids:
        lines.append(f"pid {pid} 살아 있음={os.path.isdir(f'/proc/{pid}')}")
    try:
        lines.append("host.stderr:\n" + open(f"{HOME}/host.stderr").read()[-20000:])
    except OSError as e:
        lines.append(f"host.stderr 없음: {e}")
    for pid in pids:
        for tid in sorted(os.listdir(f"/proc/{pid}/task")) if os.path.isdir(f"/proc/{pid}/task") else []:
            base = f"/proc/{pid}/task/{tid}"
            def read(name):
                try:
                    return open(f"{base}/{name}").read().strip()
                except OSError as e:
                    return f"<{e}>"
            stat = read("stat").split()
            lines.append(f"{pid}/{tid} comm={read('comm')} state={stat[2] if len(stat) > 2 else '?'} wchan={read('wchan')} syscall={read('syscall')}")
            lines.append("    " + read("stack").replace("\n", "\n    "))
    open(out + ".stall", "w").write("\n".join(lines) + "\n")
    print(f"{out}.stall: 답 없는 요청 {len(missing)}개")


def hide_entry_times(value, key=None):
    """엔트리 안의 시각(`createdAt`·`updatedAt`)·목표 id·쓴 초(`timeUsedSeconds`)는 실행마다 다르다: 값 대신 자리표시를 둔다.
    쓴 초는 실행 속도에 따라 1초 경계를 넘나든다(원본 1초·재구현 0초). 쓴 초 집계는 제어 응답(호스트 프레임)에서 견준다."""
    if isinstance(value, dict):
        return {k: ("<시각>" if k in ("createdAt", "updatedAt") and isinstance(v, (int, float))
                    else "<쓴 초>" if k == "timeUsedSeconds" and isinstance(v, (int, float))
                    else "<목표 id>" if key == "goal" and k == "id"
                    else "<세션 id>" if key == "data" and k == "sessionId" and isinstance(v, str)
                    else hide_entry_times(v, k)) for k, v in value.items()}
    if isinstance(value, list):
        return [hide_entry_times(v, key) for v in value]
    return value


def model_tools():
    """모의 모델이 받은 요청의 도구와 시스템 프롬프트. 요청 수는 경합에 따라 갈릴 수 있어 바뀔 때만 적는다.
    도구는 정의(이름·설명·스키마) 전체의 해시를, 시스템 프롬프트는 날짜·시각을 가린 글의 해시와 길이를 적는다."""
    lines, last, last_system = ["# 모델 요청 도구"], None, None
    path = f"{HOME}/requests.jsonl"
    for raw in open(path) if os.path.exists(path) else []:
        req = json.loads(raw)
        defs = [(t.get("function") or {}) for t in req.get("tools") or []]
        tools = ",".join(f"{d.get('name')}#{hashlib.sha256(json.dumps(d, ensure_ascii=False, sort_keys=True).encode()).hexdigest()[:10]}" for d in defs)
        if tools != last:
            lines.append(f"= 도구 {tools}")
            last = tools
        system = "\n".join(str(m.get("content")) for m in req.get("messages") or [] if m.get("role") in ("system", "developer"))
        system = DATE.sub("Today is <날짜>", CLOCK.sub("the local time is <시각>", system))
        mark = f"{hashlib.sha256(system.encode()).hexdigest()[:10]} 길이 {len(system)}"
        if mark != last_system:
            lines.append(f"= 시스템 {mark}")
            last_system = mark
    return lines


def model_messages():
    """모의 서버가 받은 모델 요청의 대화 메시지(시스템·개발자 제외)를 요청마다 적는다. 긴 글은 길이와 해시로 줄인다."""
    lines, path = ["# 모델 요청 메시지"], f"{HOME}/requests.jsonl"
    for number, raw in enumerate(open(path) if os.path.exists(path) else [], 1):
        req = json.loads(raw)
        lines.append(f"= 요청 {number} 모델={req.get('model')}")
        for m in req.get("messages") or []:
            if m.get("role") in ("system", "developer"):
                continue
            content = m.get("content")
            text = content if isinstance(content, str) else "".join(str(b.get("text", b)) for b in content or [])
            text = DATE.sub("Today is <날짜>", CLOCK.sub("the local time is <시각>", text))
            shown = text if len(text) <= 160 else f"{len(text)}자 {hashlib.sha256(text.encode()).hexdigest()[:10]} {text[:80]!r}"
            calls = ",".join(c.get("function", {}).get("name", "?") for c in m.get("tool_calls") or [])
            lines.append(f"=   {m.get('role')}{' [' + calls + ']' if calls else ''} {shown!r}")
    return lines


def session_entries():
    """세션 파일의 엔트리를 차례대로 요약한다. 메시지는 role만, 나머지는 id·시각을 뺀 내용을 적는다."""
    files = sorted(glob.glob(f"{HOME}/agent/sessions/**/*.jsonl", recursive=True))
    lines = ["# 세션 엔트리", f"= 파일 {len(files)}개"]
    for path in files:
        for raw in open(path):
            entry = json.loads(raw)
            kind = entry.get("type")
            if kind == "session":
                lines.append(f"= 헤더 title={entry.get('title')!r} titleSource={entry.get('titleSource')!r}")
            elif kind == "message":
                message = entry.get("message", {})
                if message.get("role") == "bashExecution":
                    # 사용자 bash 결과: 출력은 길이와 해시로, 나머지 칸은 그대로(시각은 뺀다).
                    out = message.get("output") or ""
                    rest = {k: v for k, v in message.items() if k not in ("role", "timestamp", "output")}
                    rest["output"] = f"{len(out)}자 {hashlib.sha256(out.encode()).hexdigest()[:10]} {out[:60]!r}"
                    lines.append(f"= message bashExecution {json.dumps(rest, ensure_ascii=False, sort_keys=True)}")
                else:
                    lines.append(f"= message {message.get('role')}")
            else:
                rest = hide_entry_times({k: v for k, v in entry.items() if k not in ("type", "id", "parentId", "timestamp")})
                lines.append(f"= {kind} {json.dumps(rest, ensure_ascii=False, sort_keys=True)}")
    return lines


UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
# 값이 실행마다 다른 키: 종류만 견준다.
VOLATILE = {"acceptedAt", "startedAt", "terminalAt", "generation", "sinceGeneration", "timestamp", "createdAt", "updatedAt", "timeUsedSeconds"}
# 시각 글(권한 요청의 `expiresAt`): 값 대신 ISO 모양인지만 견준다.
FILE_TIME = re.compile(r"\d{4}-\d\d-\d\dT\d\d-\d\d-\d\d-\d{3}Z")
ISO_TIME = re.compile(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$")


def normalize(lines):
    """구획별 프레임 목록. id류는 나온 차례의 번호로, 시각은 자리 표시로 바꾼다."""
    ids = {}

    def walk(v, key=None):
        if isinstance(v, dict):
            if "contextWindow" in v and "source" in v and "tokens" in v:
                # `context.get`의 usage: 시스템 프롬프트·도구 정의 크기가 달라 토큰 수와 비율은 견주지 않는다(source·창 크기만 견준다).
                v = {**v, "tokens": "<수>", "percent": "<수>"}
            return {k: walk(x, k) for k, x in sorted(v.items())}
        if isinstance(v, list):
            return [walk(x) for x in v]
        if key in VOLATILE and isinstance(v, (int, float)):
            return "<수>"
        if key in ("duration", "ttft", "issuedAt", "expiresAt") and isinstance(v, (int, float)):
            return "<수>"
        if key == "hash" and isinstance(v, str) and HEX16.fullmatch(v):
            return "<해시16>"
        if key in ("expiresAt", "ts", "timestamp") and isinstance(v, str):
            return "<시각>" if ISO_TIME.match(v) else v
        if key in ("continuationCursor", "checkpointToken") and isinstance(v, str) and v.startswith("{"):
            # 이어 읽기 커서: 발급 시각·만료·MAC은 실행마다 다르다. 위치·리비전·모양만 견준다.
            try:
                cur = json.loads(v)
            except ValueError:
                return v
            env = cur.get("envelope", {})
            for k in ("issuedAt", "expiresAt", "nonce"):
                if k in env:
                    env[k] = "<수>"
            if isinstance(cur.get("mac"), str):
                cur["mac"] = "<mac>"
            return walk(cur)
        if key in ("id", "parentId") and isinstance(v, str) and re.fullmatch(r"[0-9a-f]{8}", v):
            # 세션 엔트리 id(8자리 16진수): 나온 차례의 번호로 바꾼다.
            return ids.setdefault(v, f"<엔트리{len(ids) + 1}>")
        if key == "id" and isinstance(v, str) and re.fullmatch(r"[0-9a-f]{16}", v):
            # 목표 id(Snowflake 16자리 16진수): 나온 차례의 번호로 바꾼다.
            return ids.setdefault(v, f"<id{len(ids) + 1}>")
        if isinstance(v, str):
            # 세션 파일 이름의 시각(`2026-11-18T04-44-43-895Z`, HTML 내보내기 경로에 들어간다).
            v = FILE_TIME.sub("<파일 시각>", v)
            # HOST_PROBE_TAG로 가른 작업 폴더(`/tmp/host-probe-work-f`)는 태그 없는 경로로 맞춘다.
            v = re.sub(r"/tmp/host-probe(-work)?-(?!work\b)[A-Za-z0-9]+", r"/tmp/host-probe\1", v)
            return UUID.sub(lambda m: ids.setdefault(m.group(0), f"<id{len(ids) + 1}>"), v)
        return v

    sections, name = [], "머리"
    current = []
    for line in lines:
        line = line.rstrip("\n")
        if line.startswith("= "):
            # 세션 엔트리 줄: 압축이 가리키는 엔트리 id(무작위 8자리)와 백그라운드 작업이 걸린 밀리초는 실행마다 다르다.
            line = ENTRY_KEPT.sub(r'\1"<엔트리 id>"', line)
            current.append(ENTRY_DURATION.sub(r'\1"<수>"', line))
        elif line.startswith("# endpoint") or line.startswith("hello "):
            current.append(line)
        elif line.startswith("# "):
            sections.append((name, current)); name, current = line[2:], []
        elif line.startswith("< "):
            current.append(json.dumps(walk(json.loads(line[2:])), ensure_ascii=False, sort_keys=True))
    sections.append((name, current))
    return sections


def deep_diff(a, b, where=""):
    """두 값이 갈리는 자리마다 (경로, 원본, 재구현)."""
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a:
                yield f"{where}.{k}", "(없음)", json.dumps(b[k], ensure_ascii=False)
            elif k not in b:
                yield f"{where}.{k}", json.dumps(a[k], ensure_ascii=False), "(없음)"
            else:
                yield from deep_diff(a[k], b[k], f"{where}.{k}")
    elif isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        for i, (x, y) in enumerate(zip(a, b)):
            yield from deep_diff(x, y, f"{where}[{i}]")
    elif a != b:
        yield where, json.dumps(a, ensure_ascii=False), json.dumps(b, ensure_ascii=False)


# 응답이 끝난 뒤에야 정해지는 값(걸린 시간)과 이 재구현에 아직 없는 값(B-06). 있고 없음만 견준다.
TIMING = {"duration", "ttft"}
DUMP = re.compile(r"http-400-requests/[0-9a-z-]+\.json")
CLOCK = re.compile(r"the local time is \d\d:\d\d")
DATE = re.compile(r"Today is \d{4}-\d\d-\d\d \([A-Z][a-z]{2}\)")
HEX16 = re.compile(r"[0-9a-f]{16}")
ENTRY_KEPT = re.compile(r'("firstKeptEntryId": )"[0-9a-f]{8}"')
ENTRY_DURATION = re.compile(r'("durationMs": )\d+')


def is_stream(frame):
    return frame.get("type") == "event" and "seq" not in frame


def stream_view(frame):
    """내용 프레임에서 견줄 것만 남긴다.

    - 스트리밍 중 이벤트(`message_update`)의 `partial`·`message`는 키 이름만 본다. 원본은 같은 객체를 뒤늦게 직렬화해서
      첫 델타의 `partial`에도 끝난 뒤의 값이 들어 있다(실행마다 다를 수 있는 값이다).
    - 걸린 시간은 수인지만 본다. 휘발 컨텍스트의 시각(분)은 자리 표시로 바꾼다.
    """
    def timing(v):
        if isinstance(v, dict):
            return {k: ("<수>" if k in TIMING and isinstance(x, (int, float)) else timing(x)) for k, x in v.items()}
        if isinstance(v, list):
            return [timing(x) for x in v]
        if isinstance(v, str):
            return DUMP.sub("http-400-requests/<덤프>.json", DATE.sub("Today is <날짜>", CLOCK.sub("the local time is <시각>", v)))
        return v

    frame = timing(frame)
    event = frame.get("payload", {}).get("event", {})
    # 요청 지문의 해시는 원본이 JS 객체를 `JSON.stringify`한 바이트에 건다. 재구현은 같은 바이트를 만들지 않으므로 모양만 본다.
    prefix = event.get("message", {}).get("promptPrefix") if isinstance(event.get("message"), dict) else None
    if isinstance(prefix, dict) and isinstance(prefix.get("hash"), str) and HEX16.fullmatch(prefix["hash"]):
        prefix["hash"] = "<해시16>"
    if event.get("type") == "message_update":
        inner = event.get("assistantMessageEvent", {})
        for holder, key in ((inner, "partial"), (event, "message")):
            if isinstance(holder.get(key), dict):
                holder[key] = "키 " + ",".join(sorted(k for k in holder[key] if k not in TIMING and k != "promptPrefix"))
    return frame


def stream_name(frame):
    event = frame.get("payload", {}).get("event", {})
    who = event.get("message", {}).get("role") or event.get("toolName") or ""
    return ":".join(x for x in (frame.get("kind", ""), who, event.get("assistantMessageEvent", {}).get("type", "")) if x)


def squeeze(frames):
    """연달아 온 같은 도구 진행 이벤트는 하나로 본다(출력이 몇 조각으로 오느냐에 달린 수다)."""
    out = []
    for f in frames:
        if out and f.get("kind") == "tool_execution_update" and f == out[-1]:
            continue
        out.append(f)
    return out


def settle_start(frames):
    """원본의 `agent_start` 경합을 맞춘다(원본을 두 번 돌려 실행마다 다름을 확인했다: `parity/out/host/skill-orig.txt`·`skill-orig2.txt`의
    같은 구획에서 `agent_start` revision이 17·18로 갈린다).

    원본은 `agent_start`를 내보내기 전에 시작 기록을 디스크에 남기고(`session-runtime.ts` emitLifecycle, 내용 프레임은 그동안 잡아 둔다)
    그 사이 에이전트 루프는 계속 돈다. 기록이 늦으면 (1) `agent_start`의 revision에 그새 쌓인 어시스턴트 메시지까지 세어지고
    (2) 잡아 두지 않는 `turn_end`가 `agent_start`보다 먼저 나간다. 둘 다 기록 속도에 달린 값이라
    `agent_start`의 revision은 가리고, 앞질러 나간 `turn_end`는 그 턴의 내용 프레임 뒤(다음 턴·`agent_end` 앞)로 옮기며 seq를 차례대로 다시 매긴다."""
    out = list(frames)
    # 연달아 보낸 조회의 답이 오는 차례도 경합이다: 원본을 세 번 돌렸더니(`meta-orig.txt`는 t3·t5·t4·t6, 새로 돌린 두 번은 t3·t4·t5·t6)
    # 요청이 도착하는 박자에 따라 갈렸다. 이어진 `query_response` 토막은 요청 번호 차례로 본다.
    def natural(f):
        return [int(x) if x.isdigit() else x for x in re.split(r"(\d+)", str(f.get("id")))]
    i = 0
    while i < len(out):
        if out[i].get("type") != "query_response":
            i += 1
            continue
        end = i
        while end < len(out) and out[end].get("type") == "query_response":
            end += 1
        out[i:end] = sorted(out[i:end], key=natural)
        i = end
    def kind(f):
        return f.get("kind") if f.get("type") == "event" and "seq" in f else None
    for f in out:
        if kind(f) == "agent_start":
            f["revision"] = "<기록 속도에 따라 다름>"
    i = 0
    while i < len(out):
        if kind(out[i]) != "agent_start":
            i += 1
            continue
        # 이 `agent_start` 앞, 가장 가까운 `turn_start` 뒤에 `turn_end`가 먼저 나갔나(그 사이에 다른 시작·끝은 없다).
        early = []
        for j in range(i - 1, -1, -1):
            k = kind(out[j])
            if k == "turn_end":
                early.append(j)
            elif k in ("agent_start", "agent_end"):
                early = []
                break
            elif k == "turn_start":
                break
        else:
            early = []
        if not early:
            i += 1
            continue
        early.sort()
        moved = [out[j] for j in early]
        for j in reversed(early):
            del out[j]
        i -= len(early)
        # 그 턴의 내용이 끝나는 곳(다음 호스트 이벤트 앞)으로 옮긴다.
        end = i + 1
        while end < len(out) and is_stream(out[end]):
            end += 1
        out[end:end] = moved
        group = [out[i]] + moved
        seqs = sorted(f["seq"] for f in group)
        for f, seq in zip(group, seqs):
            f["seq"] = seq
        i += 1
    return out


def report(label, xa, xb):
    """두 프레임 목록을 자리별로 견줘 다른 곳을 찍는다. 다른 자리 수를 돌려준다."""
    n = 0
    for i in range(max(len(xa), len(xb))):
        fa = xa[i] if i < len(xa) else None
        fb = xb[i] if i < len(xb) else None
        if fa == fb:
            continue
        if fa is None or fb is None:
            n += 1
            print(f"      {label}[{i}] 원본 {json.dumps(fa, ensure_ascii=False)[:260]} / 재구현 {json.dumps(fb, ensure_ascii=False)[:260]}")
            continue
        for where, va, vb in deep_diff(fa, fb):
            n += 1
            print(f"      {label}[{i}] {where}: 원본 {va[:260]} / 재구현 {vb[:260]}")
    return n


def compare(a_path, b_path):
    """구획마다 세 가지를 따로 견준다: 호스트 프레임(링 이벤트·응답), 내용 프레임, 둘이 섞인 차례."""
    a, b = normalize(open(a_path)), normalize(open(b_path))
    same = diff = 0
    # 앞 구획까지 쌓인 날짜만 실은 휘발 컨텍스트 수. 두 쪽이 다르면 이력 길이가 달라 promptPrefix의 메시지 수도 달라진다.
    seen_a = seen_b = 0
    for (name, xa), (_, xb) in zip(a, b):
        if not xa or not xa[0].startswith("{"):
            ok = xa == xb
            print(f"{'같음' if ok else '다름'}  {name} ({len(xa)}줄)")
            same, diff = same + ok, diff + (not ok)
            if not ok:
                for la, lb in zip(xa, xb):
                    if la != lb:
                        print(f"      원본   {la[:300]}\n      재구현 {lb[:300]}")
            continue
        # 지켜보는 연결의 인사 줄 같은 JSON이 아닌 줄은 따로 견준다.
        meta_a, meta_b = [x for x in xa if not x.startswith("{")], [x for x in xb if not x.startswith("{")]
        if meta_a != meta_b:
            print(f"      줄 원본 {meta_a} / 재구현 {meta_b}")
        fa, fb = [json.loads(x) for x in xa if x.startswith("{")], [json.loads(x) for x in xb if x.startswith("{")]
        # 트리 없이 날짜·시각만 실은 휘발 컨텍스트는 앞 것과 글이 같으면 다시 싣지 않는다(시각은 분 단위). 두 실행이 분 경계를
        # 다르게 넘으면 한쪽에만 생기므로 빼고 견주되, 수가 다르면 따로 적는다.
        def date_only(f):
            m = f.get("payload", {}).get("event", {}).get("message")
            return is_stream(f) and isinstance(m, dict) and m.get("customType") == "volatile-project-context" and "<workspace-tree>" not in str(m.get("content"))
        da, db = sum(map(date_only, fa)), sum(map(date_only, fb))
        if da != db:
            print(f"      날짜만 실은 휘발 컨텍스트 원본 {da}개 / 재구현 {db}개(분 경계에 따라 다름, 견주기에서 뺌)")
        # 날짜만 실은 휘발 컨텍스트 수가 이 구획까지 한 번이라도 갈렸으면 두 쪽 이력 길이가 다르므로, 두 쪽 모두 promptPrefix
        # 메시지 수를 가린다(해시·change·divergedRole은 그대로 견준다). 한쪽만 가리면 가린 글과 숫자가 다르다고 나온다.
        diverged = da != db or seen_a != seen_b
        def mask_counts(frames):
            out = []
            for f in frames:
                if date_only(f):
                    continue
                if diverged:
                    pp = f.get("payload", {}).get("event", {}).get("message", {})
                    pp = pp.get("promptPrefix") if isinstance(pp, dict) else None
                    if isinstance(pp, dict):
                        for k in ("messages", "previousMessages", "reusedMessages"):
                            if k in pp:
                                pp[k] = "<이력 길이가 갈려 가림>"
                out.append(f)
            return out
        fa, fb = settle_start(mask_counts(fa)), settle_start(mask_counts(fb))
        seen_a, seen_b = seen_a + da, seen_b + db
        host_a, host_b = [f for f in fa if not is_stream(f)], [f for f in fb if not is_stream(f)]
        str_a, str_b = squeeze([stream_view(f) for f in fa if is_stream(f)]), squeeze([stream_view(f) for f in fb if is_stream(f)])
        order = lambda frames: [stream_name(f) if is_stream(f) else (f.get("kind") or f.get("type")) for f in squeeze(frames)]
        oa, ob = order(fa), order(fb)
        parts = []
        parts.append(("호스트 프레임", len(host_a), host_a == host_b))
        parts.append(("내용 프레임", len(str_a), str_a == str_b))
        parts.append(("차례", len(oa), oa == ob))
        ok = all(p[2] for p in parts)
        same, diff = same + ok, diff + (not ok)
        print(f"{'같음' if ok else '다름'}  {name}: " + ", ".join(f"{label} {count}개 {'같음' if good else '다름'}" for label, count, good in parts))
        if host_a != host_b:
            report("호스트", host_a, host_b)
        if str_a != str_b:
            report("내용", str_a, str_b)
        if oa != ob:
            print(f"      차례 원본   {' > '.join(oa)}")
            print(f"      차례 재구현 {' > '.join(ob)}")
    if len(a) != len(b):
        print(f"다름  구획 수 {len(a)} / {len(b)}")
    print(f"구획 {same + diff}개 중 {same} 같음")


if __name__ == "__main__":
    if sys.argv[1] == "--compare":
        compare(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == "--queue":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "queue")
    elif sys.argv[1] == "--images":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "images")
    elif sys.argv[1] == "--permission":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "permission")
    elif sys.argv[1] == "--bridge":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "bridge")
    elif sys.argv[1] == "--plan":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "plan")
    elif sys.argv[1] == "--planmodel":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "planmodel")
    elif sys.argv[1] == "--goal":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "goal")
    elif sys.argv[1] == "--ask":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "ask")
    elif sys.argv[1] == "--gates":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "gates")
    elif sys.argv[1] == "--skill":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "skill")
    elif sys.argv[1] == "--profile":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "profile")
    elif sys.argv[1] == "--skillinv":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "skillinv")
    elif sys.argv[1] == "--bashop":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "bashop")
    elif sys.argv[1] == "--meta":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "meta")
    elif sys.argv[1] == "--flow":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "flow")
    elif sys.argv[1] == "--extcmd":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "extcmd")
    elif sys.argv[1] == "--controls":
        launch(sys.argv[2], sys.argv[3], sys.argv[4:], "controls")
    else:
        launch(sys.argv[1], sys.argv[2], sys.argv[3:])
