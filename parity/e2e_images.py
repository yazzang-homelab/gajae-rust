"""종단 시험(discord_e2e.py, telegram_e2e.py)이 같이 쓰는 이미지 도우미."""
import io, json, os, subprocess


def picture(kind, size=(64, 48), noise=False, frames=1):
    """시험용 이미지 바이트(kind는 PNG·JPEG·GIF·WEBP). noise면 압축되지 않는 내용으로 채워 파일을 크게 만든다. frames가 2 이상이면 움직이는 그림."""
    from PIL import Image

    def frame(i):
        if noise:
            return Image.frombytes("RGB", size, os.urandom(size[0] * size[1] * 3))
        return Image.new("RGB", size, (40 + 60 * i, 120, 200))

    out = io.BytesIO()
    images = [frame(i) for i in range(frames)]
    if frames > 1:
        images[0].save(out, kind, save_all=True, append_images=images[1:], duration=200, loop=0)
    else:
        images[0].save(out, kind)
    return out.getvalue()


def set_models(content, port):
    """시드 models.yml(글만 받는 모델 m 하나)을 시험용으로 고친다: 포트를 바꾸고, m은 이미지도 받게 하고, 글만 받는 모델 t를 더한다."""
    import re
    content = re.sub(r"127\.0\.0\.1:\d+", f"127.0.0.1:{port}", content)
    assert content.count("    - id: m\n") == 1 and content.count("input: [text]\n") == 1, "시드 models.yml의 모양이 달라졌다"
    block = content[content.index("    - id: m\n"):]
    return content.replace("input: [text]\n", "input: [text, image]\n") + block.replace("- id: m\n", "- id: t\n", 1)


def outgoing_files(work, home):
    """세션이 채팅 창으로 보낼 파일을 작업 폴더에 두고 {상대 경로: 내용}을 돌려준다. 작업 폴더 밖(home)에는 보내면 안 되는 파일을 둔다."""
    files = {"shot.png": picture("PNG", (320, 200), noise=True), "out/chart.png": picture("PNG", (120, 80)), "out/보고서.pdf": b"%PDF-1.4\n" + os.urandom(2000)}
    for name, data in files.items():
        os.makedirs(os.path.dirname(f"{work}/{name}"), exist_ok=True)
        with open(f"{work}/{name}", "wb") as f:
            f.write(data)
    with open(f"{home}/secret.txt", "w") as f:
        f.write("작업 폴더 밖의 파일")
    return files


def git(work, *args):
    """작업 폴더에서 git을 돌리고 표준 출력을 돌려준다."""
    done = subprocess.run(["git", "-c", "user.name=e2e", "-c", "user.email=e2e@example.invalid", "-c", "core.quotepath=false", *args], cwd=work, check=True, capture_output=True)
    return done.stdout


def prepare_repo(work):
    """작업 폴더를 git 저장소로 만들고 바뀐 파일 둘(고친 것, 지운 것)과 추적하지 않는 새 파일 하나를 둔다."""
    git(work, "init", "-q")
    with open(f"{work}/.gitignore", "w") as f:
        f.write("*\n!main.txt\n!old.txt\n!big.txt\n!.gitignore\n")
    with open(f"{work}/main.txt", "w") as f:
        f.write("".join(f"{i}번째 줄\n" for i in range(30)))
    with open(f"{work}/old.txt", "w") as f:
        f.write("지울 파일\n")
    with open(f"{work}/big.txt", "w") as f:
        f.write("".join(f"큰 파일의 {i}번째 줄\n" for i in range(400)))
    git(work, "add", "-A"); git(work, "commit", "-q", "-m", "처음")
    lines = open(f"{work}/main.txt").read().splitlines(True)
    lines[3] = "고친 줄\n"; lines.append("덧붙인 줄\n")
    with open(f"{work}/main.txt", "w") as f:
        f.write("".join(lines))
    os.remove(f"{work}/old.txt")


def grow_diff(work):
    """바뀐 내용을 글 한 통에 못 담을 만큼 늘린다. 울타리 표시가 든 줄도 넣는다."""
    with open(f"{work}/big.txt", "w") as f:
        f.write("".join(f"바꾼 {i}번째 줄\n" for i in range(400)) + "```\n")


def host(home, work, *args):
    """세션 호스트에 요청 하나를 보낸다(gjc-bridge의 probe 예제). 결과 JSON을 돌려주고, 실패하면 None."""
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    env = dict(os.environ, HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", PROBE_CAP="100000000", PROBE_ALL="1")
    got = subprocess.run([f"{root}/gjcn/target/release/examples/probe", work, *args], env=env, capture_output=True, text=True)
    head, sep, body = (got.stdout + got.stderr).strip().partition(" ok ")
    try:
        return json.loads(body) if sep else None
    except ValueError:
        return None


TODO_PHASES = [{"name": "준비", "tasks": [{"content": "자료 모으기", "status": "completed"}, {"content": "환경 만들기", "status": "in_progress", "notes": ["적어 둔 것"]}]},
               {"name": "구현", "tasks": [{"content": "코드 쓰기", "status": "pending"}, {"content": "안 하기로 한 것", "status": "abandoned"}]}]
TODO_BODY = "**준비**\n✅ 자료 모으기\n▶️ 환경 만들기\n　└ 적어 둔 것\n**구현**\n▫️ 코드 쓰기\n✖️ 안 하기로 한 것"


def mock_records(path, start=0):
    """모의 프로바이더가 받은 요청 기록 중 start번째부터."""
    import json
    return [json.loads(line) for line in open(path)][start:]


def saved_files(text):
    """글에 적힌 저장 파일 알림마다 (경로, 형식 또는 None)."""
    import re
    return [(m.group(1), m.group(2)) for m in re.finditer(r"\[user attached a file, saved to (\S+?)(?: \(([^)]*)\))?\]", text)]
