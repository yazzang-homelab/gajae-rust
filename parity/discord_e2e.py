#!/usr/bin/env python3
"""gjc-discord 종단 시험.

가짜 디스코드(gjcn/tools/fake-discord) + 모의 프로바이더(bench/discord_ask_mock.py) + 원본 gjc TUI(tmux 창)를 띄우고,
브리지에 DM·슬래시 명령·버튼을 주입해 브리지가 디스코드로 보내는 요청을 확인한다.

사용법: discord_e2e.py <원본 gjc 바이너리> <준비된 HOME(온보딩을 마친 것)>
결과: 사례마다 PASS/FAIL 한 줄, 마지막에 요약. 실패가 있으면 종료 코드 1.
실제 디스코드의 본문 검증은 이 시험의 범위가 아니다.
"""
import hashlib, json, os, shutil, subprocess, sys, time, urllib.request
import e2e_images
from e2e_images import picture

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GJC, SEED_HOME = sys.argv[1], sys.argv[2]
HOME = "/tmp/dc-e2e"
WORK = f"{HOME}/work"
# 환경 변수 E2E_FEED(ring 또는 stream)를 주면 브리지를 그 방식으로 띄운다. 없으면 브리지의 기본값.
FEED = ["--feed", os.environ["E2E_FEED"]] if os.environ.get("E2E_FEED") else []
MOCK_PORT, FAKE_PORT = 18781, 18790
TMUX = "gjc-e2e"
API = f"http://127.0.0.1:{FAKE_PORT}"
results = []
procs = []


def check(name, ok, detail=""):
    results.append((name, bool(ok)))
    print(f"{'PASS' if ok else 'FAIL'} {name}" + (f" — {detail}" if detail and not ok else ""), flush=True)


def http(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(API + path, data=data, method=method, headers={"content-type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        raw = r.read()
    return json.loads(raw) if raw else None


def log():
    return http("GET", "/_log")


def wait(pred, timeout=30, since=0):
    """기록에서 since 뒤로 pred에 맞는 첫 항목을 기다린다."""
    end = time.time() + timeout
    while time.time() < end:
        for e in log()[since:]:
            if pred(e):
                return e
        time.sleep(0.2)
    return None


seq = 0


def mark():
    return len(log())


def snowflake(ago=0):
    """`ago`초 전에 만들어진 디스코드 id. 위쪽은 2015-01-01부터의 밀리초, 아래 22비트는 순번이다."""
    global seq
    seq += 1
    return str(((int((time.time() - ago) * 1000) - 1420070400000) << 22) | seq)


def dm(text, user="u1", attachments=()):
    http("POST", "/_inject", {"t": "MESSAGE_CREATE", "d": {"id": snowflake(), "type": 0, "channel_id": "dm1", "author": {"id": user}, "content": text, "attachments": list(attachments)}})


def attach(name, data, mime=None, status=None):
    """가짜 디스코드에 파일을 올려 두고(status를 주면 그 상태로 거절하게 하고) 메시지에 붙일 첨부 항목을 돌려준다."""
    path = f"/attachments/{len(name)}-{hashlib.sha256(name.encode()).hexdigest()[:10]}"
    http("POST", "/_file", {"path": path, "status": status} if status else {"path": path, "hex": data.hex()})
    item = {"id": path, "filename": name, "size": len(data), "url": API + path}
    if mime:
        item["content_type"] = mime
    return item


def mock_records(start):
    return e2e_images.mock_records(f"{HOME}/mock.jsonl", start)


def mock_count():
    return sum(1 for _ in open(f"{HOME}/mock.jsonl"))


def image_cases():
    """DM에 붙어 온 이미지를 세션에 넣는다."""
    png, jpeg, gif, webp = picture("PNG"), picture("JPEG", (200, 120)), picture("GIF"), picture("WEBP")
    sha = lambda b: hashlib.sha256(b).hexdigest()

    n = mock_count(); s = mark(); dm("이 그림 봐 줘", attachments=[attach("화면.png", png, "image/png")])
    answer = said("받은 글: 이 그림 봐 줘 [이미지 1장: image/png", s)
    got = [r["images"] for r in mock_records(n) if r["images"]]
    check("이미지: 글과 함께 모델에 전달", answer and got and len(got[0]) == 1, f"{answer and answer['body']} {got}")
    print(f"     (관측) 보낸 PNG {len(png)}바이트 {sha(png)[:12]} → 모델이 받은 것 {got[0] if got else None}")
    check("이미지: 내용이 바뀌지 않고 감", bool(got) and got[0][0]["sha256"] == sha(png) and got[0][0]["bytes"] == len(png), str(got))
    check("이미지: 다 넣었으면 따로 알리지 않음", not said("넣지 못했습니다", s, 2))
    check("이미지: 끝난 뒤 대기 상태", wait_idle(40))

    n = mock_count(); s = mark(); dm("", attachments=[attach("a.jpg", jpeg, "image/jpeg"), attach("b.gif", gif, "image/gif"), attach("c.webp", webp, "image/webp")])
    answer = said("[이미지 3장: image/jpeg", s)
    got = [r["images"] for r in mock_records(n) if r["images"]]
    check("이미지: 글 없이 여러 장(JPEG·GIF·WebP)", answer and got and [i["mime"] for i in got[0]] == ["image/jpeg", "image/gif", "image/webp"], f"{answer and answer['body']} {got}")
    check("이미지: 여러 장 뒤 대기 상태", wait_idle(40))

    # 디스코드가 알려 준 형식이 틀려도 내용으로 정한다(확장자·content_type은 JPEG, 내용은 PNG).
    n = mock_count(); s = mark(); dm("형식 시험", attachments=[attach("거짓.jpg", png + b"\x00", "image/jpeg")])
    answer = said("받은 글: 형식 시험", s)
    print(f"     (관측) 형식이 틀리게 붙은 PNG: {answer and answer['body'].get('content')}")
    check("이미지: 형식은 내용으로 정함", answer and "[이미지 1장: image/png" in answer["body"]["content"], str(answer))
    check("이미지: 형식 시험 뒤 대기 상태", wait_idle(40))

    # 큰 이미지는 원본 TUI가 붙여 넣은 이미지에 하듯이 줄여서 넣는다(긴 쪽 1568 이하, 500 KiB 이하). 여러 조각(96 KiB씩)으로 올라간다.
    big = picture("PNG", (700, 500), noise=True)
    n = mock_count(); s = mark(); t0 = time.time(); dm("큰 그림", attachments=[attach("큰것.png", big, "image/png")])
    answer = said("받은 글: 큰 그림 [이미지 1장", s, 60)
    got = [r["images"] for r in mock_records(n) if r["images"]]
    one = got[0][0] if got and len(got[0]) == 1 else {}
    print(f"     (관측) 압축 안 되는 PNG {len(big)}바이트 700×500 → 모델이 받은 것 {one}, 답까지 {time.time() - t0:.1f}초")
    check("이미지: 한도 안이어도 큰 파일은 다시 만들어 여러 조각으로 올림", answer and one.get("size") == [700, 500] and 96 * 1024 < one.get("bytes", 0) <= 500 * 1024, f"{len(big)}바이트 {answer and answer['body']} {got}")
    check("이미지: 큰 파일 뒤 대기 상태", wait_idle(40))
    photo = picture("JPEG", (4032, 3024), noise=True)
    n = mock_count(); s = mark(); t0 = time.time(); dm("휴대폰 사진", attachments=[attach("사진.jpg", photo, "image/jpeg")])
    answer = said("받은 글: 휴대폰 사진 [이미지 1장", s, 90)
    got = [r["images"] for r in mock_records(n) if r["images"]]
    one = got[0][0] if got and len(got[0]) == 1 else {}
    print(f"     (관측) 사진 {len(photo)}바이트 4032×3024 → 모델이 받은 것 {one}, 답까지 {time.time() - t0:.1f}초")
    check("이미지: 큰 사진은 줄여서 넣음", answer and one.get("bytes", 10**9) <= 500 * 1024 and max(one.get("size") or [9999]) <= 1568, f"{len(photo)}바이트 {answer and answer['body']} {got}")
    check("이미지: 줄였다는 기록이 로그 콘솔에 남음", "사진.jpg: 4032×3024 → " in open(f"{HOME}/bridge.log").read())
    check("이미지: 큰 사진 뒤 대기 상태", wait_idle(40))

    # 이미지로 올릴 수 없는 것(문서, 이름만 그림인 것, 움직이는 그림)은 파일로 저장하고 경로를 글에 적는다.
    # 받지 못했거나 세션이 받지 않은 것은 이유를 알린다. 넣을 수 있는 것과 글은 넣는다.
    moving = picture("GIF", frames=3)
    n = mock_count(); s = mark()
    dm("섞어서", attachments=[
        attach("메모 (최종).txt", b"hello", "text/plain"),
        attach("좋은것.png", png, "image/png"),
        attach("없어진것.png", b"", "image/png", status=404),
        attach("이름만.png", b"<html>not an image</html>", "image/png"),
        attach("깨진것.png", png[:40] + b"\x00" * 40, "image/png"),
        attach("움직임.gif", moving, "image/gif"),
        {"id": "x", "filename": "남의것.png", "content_type": "image/png", "size": 10, "url": "http://127.0.0.1:1/x.png"},
    ])
    note = said("넣지 못했습니다", s, 30)
    body = (note or {}).get("body", {}).get("content", "")
    print(f"     (관측) 넣지 못한 첨부 안내:\n{body}")
    wanted = ["첨부 3개는 넣지 못했습니다", "없어진것.png (받지 못함: HTTP 404)", "깨진것.png (세션이 받지 않음: ", "남의것.png (받지 못함: 디스코드의 첨부 주소가 아님)"]
    check("첨부: 넣지 못한 것은 이유를 알림", all(w in body for w in wanted), body)
    check("첨부: 섞은 뒤 대기 상태", wait_idle(40))
    record = next((r for r in mock_records(n) if "섞어서" in r["text"]), {"text": "", "images": []})
    files = e2e_images.saved_files(record["text"])
    print(f"     (관측) 모델이 받은 글:\n{record['text']}")
    check("첨부: 넣을 수 있는 이미지와 글은 들어감", record["text"].startswith("섞어서\n") and [i["mime"] for i in record["images"]] == ["image/png"], str(record))
    contents = [(os.path.basename(path)[17:], kind, open(path, "rb").read() if os.path.isfile(path) else None) for path, kind in files]
    check("첨부: 이미지로 못 올리는 것은 파일로 저장하고 경로를 글에 적음", contents == [("메모_최종_.txt", "text/plain", b"hello"), ("이름만.png", "image/png", b"<html>not an image</html>"), ("움직임.gif", "image/gif", moving)], str([(c[0], c[1], c[2] and len(c[2])) for c in contents]))
    inside = f"{HOME}/.local/state/gjc-bridge/discord/files"
    check("첨부: 사용자만 볼 수 있는 곳에 저장", bool(files) and all(os.path.dirname(path) == inside and os.stat(path).st_mode & 0o777 == 0o600 for path, _ in files) and os.stat(inside).st_mode & 0o777 == 0o700, str(files))

    # 글 없이 파일만 와도 넣는다.
    n = mock_count(); s = mark(); dm("", attachments=[attach("보고서.pdf", b"%PDF-1.7 test", "application/pdf")])
    answer = said("받은 글: [user attached a file, saved to ", s)
    check("첨부: 글 없이 파일만", answer and "보고서.pdf (application/pdf)]" in answer["body"]["content"], str(answer))
    check("첨부: 파일만 넣은 뒤 대기 상태", wait_idle(40))

    # 넣을 것이 하나도 없으면 세션에 보내지 않는다.
    n = mock_count(); s = mark(); dm("", attachments=[attach("없어진것2.png", b"", "image/png", status=404)])
    note = said("첨부 1개는 넣지 못했습니다", s, 20)
    time.sleep(2)
    check("첨부: 넣을 것이 없으면 세션에 보내지 않음", note and mock_count() == n, f"{note} 요청 {mock_count() - n}개")

    # 작업 중인 턴에는 이미지를 넣을 수 없다(turn.steer는 글만 받는다). 글과 파일만 넣고 알린다.
    s = mark(); dm("실행: sleep 12"); time.sleep(4)
    n = mock_count(); dm("중간 글과 그림", attachments=[attach("중간.png", png, "image/png"), attach("중간.txt", b"mid", "text/plain")])
    told = said("중간.png (작업 중에는 이미지를 넣을 수 없음", s, 20)
    steered = said("받은 글: 중간 글과 그림", s, 40)
    check("첨부: 작업 중에는 이미지를 빼고 알림", told and steered and "[이미지" not in steered["body"]["content"], f"{told} {steered}")
    record = next((r for r in mock_records(n) if "중간 글과 그림" in r["text"]), {"text": ""})
    check("첨부: 작업 중에도 파일은 글과 함께 들어감", [(os.path.basename(p)[17:], k) for p, k in e2e_images.saved_files(record["text"])] == [("중간.txt", "text/plain")], record["text"])
    s2 = mark(); dm("실행: sleep 8"); time.sleep(3)
    n = mock_count(); dm("", attachments=[attach("혼자.png", png, "image/png")])
    check("첨부: 작업 중에 그림만 오면 안내", said("혼자.png (작업 중에는 이미지를 넣을 수 없음", s2, 10))
    check("첨부: 작업 뒤 대기 상태", wait_idle(60))

    # 이미지를 받지 않는 모델(models.yml의 input이 text뿐).
    kind, data = command("model", name="mock/t")
    n = mock_count(); s = mark(); dm("글만 받는 모델에게", attachments=[attach("화면2.png", png, "image/png")])
    answer = dm_message(lambda b: "글만 받는 모델에게" in (b.get("content") or "") or "넣지 못했습니다" in (b.get("content") or "") or "오류" in (b.get("content") or ""), s, 40)
    time.sleep(3)
    texts = [e["body"].get("content") for e in log()[s:] if e["path"] == "/channels/dm1/messages" and e["method"] == "POST"]
    got = [r["images"] for r in mock_records(n)]
    print(f"     (관측) 글만 받는 모델에 그림을 보냄: DM {texts}, 모델이 받은 이미지 {got}")
    check("이미지: 글만 받는 모델에도 글은 전달", answer and any("받은 글: 글만 받는 모델에게" in (t or "") for t in texts), str(texts))
    check("이미지: 글만 받는 모델 뒤 대기 상태", wait_idle(40))
    kind, data = command("model", name="mock/m")
    check("이미지: 모델 되돌림", embed(data).get("title") == "모델을 바꿨습니다", text_of(data))

    downloads = [e for e in log() if e["method"] == "GET" and e["path"].startswith("/attachments/")]
    print(f"     (관측) 첨부 받기 {len(downloads)}번")



def uploads(since):
    """since 뒤로 파일을 붙여 올린 메시지."""
    return [e for e in log()[since:] if e["method"] == "POST" and e["path"] == "/channels/dm1/messages" and e["body"].get("_files")]


def outgoing_cases():
    """세션이 만든 이미지·파일을 DM에 붙여 보낸다."""
    files = e2e_images.outgoing_files(WORK, HOME)
    chart, pdf = files["out/chart.png"], files["out/보고서.pdf"]
    sha = lambda b: hashlib.sha256(b).hexdigest()
    upload = lambda since, timeout=30: wait(lambda e: e in uploads(since), timeout=timeout, since=since)
    check("보내기: 띄운 세션의 시스템 프롬프트에 안내가 들어감", any(r.get("hint") for r in mock_records(0)))

    # 도구가 돌려준 이미지(read 도구로 읽은 그림). 세션 파일과 blob에서 꺼내 답 뒤에 올린다.
    s = mark(); dm("그림읽기: shot.png")
    answer = said("받은 글: 그림읽기: shot.png [이미지 1장: image/", s, 60)
    up = upload(s)
    got = up["body"]["_files"] if up else []
    blobs = set(os.listdir(f"{HOME}/agent/blobs")) if os.path.isdir(f"{HOME}/agent/blobs") else set()
    print(f"     (관측) 읽은 PNG {len(files['shot.png'])}바이트 → 올린 것 {got}, 본문 {({k: v for k, v in up['body'].items() if k != '_files'}) if up else None}")
    check("보내기: 도구가 돌려준 이미지를 답 뒤에 올림", answer and up and up["n"] > answer["n"] and len(got) == 1 and got[0]["field"] == "files[0]" and got[0]["filename"].startswith("shot."), f"{answer and answer['n']} {up}")
    check("보내기: 올린 이미지는 세션이 저장한 내용 그대로", bool(got) and got[0]["sha256"] in blobs and got[0]["content_type"].startswith("image/"), f"{got} {sorted(blobs)[:3]}")
    check("보내기: 이미지 뒤 대기 상태", wait_idle(40))

    # 답에 `![설명](경로)`로 적힌 작업 폴더 안의 파일.
    s = mark(); dm("답글: 차트입니다 ![매출 차트](out/chart.png) 그리고 ![보고서.pdf](out/보고서.pdf) 끝")
    answer = said("차트입니다 [첨부: chart.png] 그리고 [첨부: 보고서.pdf] 끝", s, 60)
    up = upload(s)
    got = up["body"]["_files"] if up else []
    check("보내기: 답의 표기를 첨부 표시로 바꿈", answer, str([e["body"].get("content") for e in log()[s:] if e["path"] == "/channels/dm1/messages"]))
    check("보내기: 답에 적힌 파일을 내용 그대로 올림", [(f["filename"], f["sha256"], f["content_type"]) for f in got] == [("chart.png", sha(chart), "image/png"), ("보고서.pdf", sha(pdf), "application/octet-stream")], str(got))
    check("보내기: 설명을 붙이고 멘션을 막음", up and up["body"].get("attachments") == [{"id": 0, "filename": "chart.png", "description": "매출 차트"}, {"id": 1, "filename": "보고서.pdf"}] and up["body"].get("allowed_mentions") == {"parse": []}, str(up and up["body"]))
    check("보내기: 파일 뒤 대기 상태", wait_idle(40))

    # 답에 적은 파일을 그 턴에 도구로 읽었으면 도구 결과 쪽(줄여진 사본)은 올리지 않는다.
    s = mark(); dm("그림읽기: out/chart.png 답글: 여기 ![](out/chart.png)")
    answer = said("여기 [첨부: chart.png]", s, 60)
    upload(s)
    time.sleep(3)
    sent = [(f["filename"], f["sha256"]) for e in uploads(s) for f in e["body"]["_files"]]
    check("보내기: 답에 적은 파일을 도구로 읽었어도 한 번만 올림", answer and sent == [("chart.png", sha(chart))], str(sent))
    check("보내기: 겹친 뒤 대기 상태", wait_idle(40))

    # 작업 폴더 밖의 파일, 없는 파일은 올리지 않고 이유를 글에 적는다. 웹 주소는 건드리지 않는다.
    s = mark(); dm("답글: ![](../secret.txt) ![x](없음.png) ![배지](https://example.com/a.png)")
    answer = said("[첨부 실패: secret.txt (작업 폴더 밖의 파일)] [첨부 실패: 없음.png (파일 없음)] ![배지](https://example.com/a.png)", s, 60)
    time.sleep(3)
    check("보내기: 작업 폴더 밖의 파일과 없는 파일은 올리지 않고 이유를 알림", answer and not uploads(s), f"{[e['body'].get('content') for e in log()[s:] if e['path'] == '/channels/dm1/messages']} {uploads(s)}")
    check("보내기: 거절 뒤 대기 상태", wait_idle(40))

    # 디스코드가 올리기를 거절하면(413) DM으로 알린다.
    http("POST", "/_limit", {"count": 1, "status": 413})
    s = mark(); dm("답글: ![](out/chart.png)")
    told = said("파일을 올리지 못했습니다: chart.png", s, 60)
    refused = [e for e in log()[s:] if e.get("status") == 413]
    check("보내기: 올리기가 거절되면 알림", told and len(refused) == 1, f"{told} {refused}")
    check("보내기: 알린 뒤 대기 상태", wait_idle(40))


def more_command_cases():
    """세션 호스트의 조회·조작을 그대로 내놓는 명령: /usage, /todo, /diff, /rename."""
    fields = lambda data: {f["name"]: f["value"] for f in embed(data).get("fields", [])}
    kind, data = command("usage")
    check("/usage: 토큰과 비용을 보여 줌", embed(data).get("title") == "사용량" and set(fields(data)) >= {"입력", "출력", "캐시 읽기", "캐시 쓰기", "비용"} and fields(data)["입력"].endswith(" 토큰") and fields(data)["비용"].startswith("$"), str(data)[:300])

    kind, data = command("todo")
    check("/todo: 비어 있으면 그렇게 알림", "할 일 목록이 비어 있습니다" in text_of(data), text_of(data))
    replaced = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": e2e_images.TODO_PHASES}, ensure_ascii=False))
    kind, data = command("todo")
    check("/todo: 단계별 할 일과 상태를 보여 줌", replaced and embed(data).get("title") == "할 일 1/3" and embed(data).get("description") == e2e_images.TODO_BODY, f"{replaced} {text_of(data)}")
    # 할 일을 남겨 두면 원본이 다음 턴 끝에 "남은 일을 하라"는 턴을 이어 간다(Reminder 1/3~3/3). 비워 둔다.
    emptied = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": []}))
    check("/todo: 시험이 넣은 할 일을 비움", emptied == {"replaced": []}, str(emptied))

    e2e_images.prepare_repo(WORK)
    s = mark(); kind, data = command("diff")
    shown = said("```diff\n", s, 20)
    content = (shown or {}).get("body", {}).get("content", "")
    check("/diff: 바뀐 파일과 줄 수를 보여 줌", embed(data).get("title") == "바뀐 파일 2개 (+2 −2)" and embed(data).get("description") == "`main.txt` +2 −1\n`old.txt` +0 −1", text_of(data))
    check("/diff: 바뀐 내용을 코드 글로 보냄", shown and "-3번째 줄\n+고친 줄" in content and "-지울 파일" in content and content.endswith("\n```") and not uploads(s), content[:300])
    s = mark(); kind, data = command("diff", file="OLD")
    shown = said("```diff\n", s, 20)
    content = (shown or {}).get("body", {}).get("content", "")
    check("/diff 경로: 경로의 일부로 한 파일만 봄", embed(data).get("title") == "바뀐 파일 1개 (+0 −1)" and "-지울 파일" in content and "main.txt" not in content, f"{text_of(data)} / {content[:200]}")
    s = mark(); kind, data = command("diff", file="없는파일")
    time.sleep(2)
    check("/diff 경로: 맞는 파일이 없으면 알리고 아무것도 보내지 않음", "바뀐 파일은 2개입니다" in text_of(data) and not [e for e in log()[s:] if e["path"] == "/channels/dm1/messages"], text_of(data))
    e2e_images.grow_diff(WORK)
    expected = e2e_images.git(WORK, "diff").rstrip(b"\n")
    s = mark(); kind, data = command("diff")
    up = wait(lambda e: e in uploads(s), timeout=30, since=s)
    got = up["body"]["_files"] if up else []
    print(f"     (관측) 바뀐 내용 {len(expected)}바이트 → 올린 것 {got}")
    check("/diff: 길거나 울타리를 깨는 내용은 파일로 붙임", embed(data).get("title") == "바뀐 파일 3개 (+403 −402)" and [(f["filename"], f["content_type"], f["size"], f["sha256"]) for f in got] == [("changes.diff", "text/plain; charset=utf-8", len(expected), hashlib.sha256(expected).hexdigest())] and not said("```diff", s, 2), f"{text_of(data)} {got}")

    kind, data = command("rename", name="채팅에서 붙인 이름")
    meta = e2e_images.host(HOME, WORK, "query", "session.metadata") or [{}]
    check("/rename: 세션 이름을 바꿈", embed(data).get("title") == "세션 이름을 바꿨습니다" and meta[0].get("name") == "채팅에서 붙인 이름", f"{text_of(data)} {meta}")
    # /last, /jobs, /export: 마지막 답 다시 보기, 뒤에서 돌린 작업, 대화 내보내기.
    s = mark(); dm("실행: echo jobs-probe 답글: 다시 볼 답")
    first = said("다시 볼 답", s, 60)
    check("새 명령: 준비 턴 뒤 대기 상태", bool(first) and wait_idle(40))
    s = mark(); kind, data = command("last")
    again = said("다시 볼 답", s, 20)
    check("/last: 마지막 답을 다시 보냄", embed(data).get("title") == "마지막 답" and bool(again), f"{text_of(data)} {again}")
    kind, data = command("jobs")
    check("/jobs: 뒤에서 돌린 작업과 상태를 보여 줌", embed(data).get("title") == "뒤에서 도는 작업: 0개" and "`echo jobs-probe" in text_of(data) and "bash · 끝남" in text_of(data), text_of(data))
    pages = lambda: sorted(n for n in os.listdir(WORK) if n.endswith(".html"))
    before = pages()
    s = mark(); kind, data = command("export")
    up = wait(lambda e: e in uploads(s), timeout=30, since=s)
    got = up["body"]["_files"] if up else []
    name = got[0]["filename"] if got else ""
    print(f"     (관측) 내보낸 것 {[(f['filename'][:14], f['content_type'], f['size']) for f in got]}")
    check("/export: 대화를 HTML 파일로 올림", embed(data).get("title") == "대화 내보내기" and len(got) == 1 and name.startswith("gjc-session-") and name.endswith(".html") and got[0]["content_type"] == "text/html; charset=utf-8" and got[0]["size"] > 10000, f"{text_of(data)} {got}")
    check("/export: 작업 폴더에 파일을 남기지 않음", pages() == before, str(pages()))
    if name:
        open(f"{WORK}/{name}", "w").write("old")
        s = mark(); command("export")
        up = wait(lambda e: e in uploads(s), timeout=30, since=s)
        check("/export: 전부터 있던 파일은 지우지 않음(원본이 덮어씀)", bool(up) and os.path.exists(f"{WORK}/{name}") and os.path.getsize(f"{WORK}/{name}") > 10000, str(pages()))
        os.remove(f"{WORK}/{name}")
    check("새 명령 뒤 대기 상태", wait_idle(40))


def btw_cases():
    """곁질문(/btw): 작업을 끊지 않고 묻는다. 앞선 곁대화를 같이 보내고, 세션 기록에는 남기지 않는다."""
    footer = lambda data: (embed(data).get("footer") or {}).get("text")
    start = mock_count()
    kind, data = command("btw", question="지금 상태 알려 줘")
    check("/btw: 답을 카드로 보여 줌", embed(data).get("title") == "곁질문 · 지금 상태 알려 줘" and embed(data).get("description") == "받은 글: 지금 상태 알려 줘" and footer(data) == "작업을 끊지 않았고 대화 기록에 남지 않습니다", str(data)[:300])
    kind, data = command("btw", question="이어서 묻기")
    asked = [r for r in mock_records(start) if r["text"] == "이어서 묻기"]
    check("/btw: 앞선 곁대화를 같이 보냄(모델에는 도구 없이)", len(asked) == 1 and asked[0]["tail"] == [["user", "지금 상태 알려 줘"], ["assistant", "받은 글: 지금 상태 알려 줘"], ["user", "이어서 묻기"]] and asked[0]["tools"] == [], str(asked)[:400])

    before = e2e_images.host(HOME, WORK, "query", "session.last_assistant")
    s = mark(); dm("말하고실행: sleep 8")
    time.sleep(3)
    t0 = time.time(); kind, data = command("btw", question="뭐 하는 중이야?"); took = time.time() - t0
    _, status = timed_command("status")
    state = {f["name"]: f["value"] for f in embed(status).get("fields", [])}.get("상태")
    print(f"     (관측) 턴 도중 곁질문의 답까지 {took:.2f}초, 그 뒤 세션 상태 {state}")
    check("/btw: 턴이 도는 중에도 바로 답함", embed(data).get("description") == "받은 글: 뭐 하는 중이야?" and took < 5 and state == "작업 중", f"{took:.2f}초 {state} {text_of(data)}")
    answer = said("도구 결과를 받았습니다", s, 60)
    stray = [e for e in log()[s:] if e["method"] == "POST" and e["path"] == "/channels/dm1/messages" and "뭐 하는 중이야" in (e["body"].get("content") or "")]
    after = e2e_images.host(HOME, WORK, "query", "session.last_assistant")
    check("/btw: 본 턴은 그대로 끝나고, 곁질문은 기록에 남지 않음", answer and not stray and before != after and after and after[0].startswith("도구 결과를 받았습니다"), f"{before} → {after} {stray}")
    check("/btw 뒤 대기 상태", wait_idle(40))
    # 모의 프로바이더는 글에 "질문"이 있으면 도구 호출만 돌려준다. 곁질문은 도구 없이 가므로 답 글이 비게 된다.
    kind, data = command("btw", question="질문만 하는 모델")
    check("/btw: 모델이 글로 답하지 않으면 그렇게 알림", embed(data).get("title") == "곁질문 · 질문만 하는 모델" and "글로 답하지 않았습니다" in text_of(data) and footer(data) is None, text_of(data))


def folded_cases():
    """뒤로 넘긴 명령: 도는 명령에 글이 끼어들면 호스트는 명령을 뒤로 넘기고 턴을 이어 간다. 명령이 끝나면 알림 글로 모델을 한 번 더 부르는데,
    그때 도는 턴이 없으면 시작·끝 이벤트(agent_start·agent_end)를 내지 않는다(실측 appclone/bench/host-notice-ring-original.txt)."""
    s = mark(); n = mock_count()
    dm("실행: sleep 9"); time.sleep(4); dm("끼어든 글")
    first = said("받은 글: 끼어든 글", s, 20)
    check("뒤로 넘긴 명령: 끼어든 글의 답이 먼저 옴", bool(first) and wait_idle(20))
    notice = said("system-notice", s, 40)
    check("뒤로 넘긴 명령: 명령이 끝났다는 알림에 모델이 한 답도 채팅 창에 옴", bool(notice), str([r["said"][-30:] for r in e2e_images.mock_records(f"{HOME}/mock.jsonl", n)]))
    check("뒤로 넘긴 명령: 그 뒤 대기 상태", wait_idle(40))


def review_on_screen():
    """세션들의 터미널 화면 가운데 계획 검토 창이 떠 있는 것이 있는지."""
    panes = subprocess.run(["tmux", "list-panes", "-s", "-t", f"={TMUX}", "-F", "#{pane_id}"], capture_output=True, text=True).stdout.split()
    shown = lambda pane: subprocess.run(["tmux", "capture-pane", "-p", "-t", pane], capture_output=True, text=True).stdout.splitlines()
    return any("Approve and execute" in line and "Refine plan" in line for pane in panes for line in shown(pane))


def plan_cases():
    """계획 모드(/plan): 모델이 계획을 쓰고 승인을 구하면 계획 글과 승인 카드가 오고, 버튼으로 승인한다. 원본 실측 appclone/bench/host-plan-original.txt."""
    ids = lambda body: [c["custom_id"] for row in (body or {}).get("components", []) for c in row["components"]]
    review = lambda s, timeout=25: dm_message(lambda b: embed(b).get("title", "").startswith("계획 검토"), s, timeout)
    closed = lambda s, text, timeout=15: wait(lambda e: e["method"] == "PATCH" and text in json.dumps(e["body"], ensure_ascii=False), timeout=timeout, since=s)
    shown = lambda: embed(command("plan")[1]).get("title")
    check("/plan: 처음에는 꺼져 있음", shown() == "계획 모드: 꺼짐")
    kind, data = command("plan", mode="켜줘")
    check("/plan: 모르는 말이면 쓰는 법을 알림", embed(data).get("title") == "계획 모드", text_of(data))
    kind, data = command("plan", mode="on")
    check("/plan on: 켬", embed(data).get("title") == "계획 모드를 켰습니다", text_of(data))
    check("/plan: 켜져 있음", shown() == "계획 모드: 켜짐")

    s = mark(); dm("계획쓰기: 시험 계획")
    card = review(s)
    go = ids(card and card["body"])
    check("계획: 승인을 구하면 계획 글과 승인 카드가 옴", card and said("1. 첫 단계", s, 5) and len(go) == 2 and go[0].startswith("plan:go:") and go[1] == "plan:off" and all(len(g) <= 64 for g in go), str(card and card["body"])[:300])
    check("계획: 승인을 기다리는 동안 세션은 대기 상태", wait_idle(20))
    check("계획: 검토는 이 창에서 하므로 터미널의 검토 창은 닫아 둠", bool(card) and not review_on_screen())
    s = mark()
    check("/plan: 승인 대기를 알리고 계획을 다시 올림", shown() == "계획 모드: 승인 대기" and bool(review(s, 10)) and bool(closed(s, "계획을 다시 올려 닫혔습니다", 5)))
    old = go[0] if go else "plan:go:0"

    # 고쳐 달라고 하면 계획 모드인 채 턴이 돈다. 올려 둔 카드는 닫히고 새 계획이 온다.
    s = mark(); dm("계획쓰기: 고친 계획")
    card = review(s)
    go = ids(card and card["body"])
    check("계획: 고쳐 달라고 하면 옛 카드는 닫히고 새 계획이 옴", bool(closed(s, "새 턴이 시작돼 닫혔습니다")) and card and len(go) == 2 and go[0] != old and said("# 고친 계획", s, 5), str(card and card["body"])[:300])
    check("계획: 고친 뒤 대기 상태", wait_idle(20))
    kind, data = click(old)
    check("계획: 바뀐 계획은 옛 버튼으로 승인하지 않음", "계획이 바뀌었습니다" in text_of(data), text_of(data))

    s = mark(); n = mock_count()
    kind, data = click(go[0] if go else "plan:go:0")
    check("계획: 승인하면 카드가 결과로 바뀌고 버튼이 떨어짐", "승인했습니다" in text_of(data) and not ids(data), text_of(data))
    answered = said("You MUST keep going until complete", s, 30)
    got = [r.get("text", "") for r in e2e_images.mock_records(f"{HOME}/mock.jsonl", n)]
    check("계획: 세션이 원본의 승인 글을 받아 실행함", answered and any("Plan approved. You MUST execute it now." in t and "# 고친 계획" in t and "`local://PLAN.md`" in t for t in got), str(got)[-300:])
    check("계획: 승인 뒤 대기 상태", wait_idle(40))
    check("계획: 승인 뒤 터미널에 검토 창이 남지 않음", not review_on_screen())
    check("계획: 승인 뒤 계획 모드는 꺼져 있음", shown() == "계획 모드: 꺼짐")
    kind, data = click(go[0] if go else "plan:go:0")
    check("계획: 이미 닫힌 검토의 버튼", "이미 닫힌 검토" in text_of(data), text_of(data))

    # 카드에서 계획 모드를 끈다.
    command("plan", mode="on")
    s = mark(); dm("계획쓰기: 버릴 계획")
    card = review(s)
    wait_idle(20)
    kind, data = click("plan:off")
    check("계획: 카드에서 계획 모드를 끔", bool(card) and "계획 모드를 껐습니다" in text_of(data) and not ids(data), text_of(data))
    check("/plan: 끈 뒤 꺼져 있음", shown() == "계획 모드: 꺼짐" and not review_on_screen())
    s = mark(); dm("끈 뒤의 글")
    check("계획 모드를 끈 뒤: 보통으로 답함", said("받은 글: 끈 뒤의 글", s) and not review(s, 3))
    check("계획 모드를 끈 뒤 대기 상태", wait_idle(40))


def approve_cases():
    """도구 실행 허락(/approve): 켜면 세션이 명령을 실행하기 전에 채팅 창에 묻는다. 원본 실측 appclone/bench/host-permission-original.txt."""
    ids = lambda body: [c["custom_id"] for row in (body or {}).get("components", []) for c in row["components"]]
    asked = lambda s, timeout=20: dm_message(lambda b: embed(b).get("title") == "허락을 구합니다 · bash", s, timeout)
    patched = lambda s, text, timeout=20: wait(lambda e: e["method"] == "PATCH" and text in json.dumps(e["body"], ensure_ascii=False), timeout=timeout, since=s)
    kind, data = command("approve")
    check("/approve: 처음에는 꺼져 있음", embed(data).get("title") == "허락 받기: 꺼짐", text_of(data))
    kind, data = command("approve", mode="켜줘")
    check("/approve: 모르는 말이면 쓰는 법을 알림", embed(data).get("title") == "허락 받기", text_of(data))
    kind, data = command("approve", mode="on")
    check("/approve on: 켜고 무엇을 묻는지 알림", embed(data).get("title") == "허락 받기를 켰습니다" and "파일 쓰기와 고치기는 묻지 않고" in text_of(data), text_of(data))

    s = mark(); dm("실행: echo 허락 > approved.txt")
    card = asked(s)
    go = ids(card and card["body"])
    check("허락: 명령을 실행하기 전에 카드로 물음", card and "echo 허락 > approved.txt" in embed(card["body"]).get("description", "") and len(go) == 4 and all(g.startswith("permit:") and len(g) <= 64 for g in go), str(card and card["body"])[:400])
    _, status = timed_command("status")
    check("허락: 답을 기다리는 동안 작업 중이고 명령은 아직 돌지 않음", {f["name"]: f["value"] for f in embed(status).get("fields", [])}.get("상태") == "작업 중" and not os.path.exists(f"{WORK}/approved.txt"))
    kind, data = command("approve")
    check("/approve: 켜져 있고 기다리는 요청 1개", embed(data).get("title") == "허락 받기: 켜짐" and "요청 1개" in embed(data).get("description", ""), text_of(data))
    kind, data = click(go[0] if go else "permit:?:0")
    check("허락: 한 번 허락하면 카드를 결과로 고치고 버튼을 뗌", "한 번 허락했습니다" in text_of(data) and not ids(data), text_of(data))
    check("허락: 허락한 명령이 돌고 답이 옴", said("도구 결과를 받았습니다", s, 30) and os.path.exists(f"{WORK}/approved.txt"))
    check("허락: 그 뒤 대기 상태", wait_idle(40))

    s = mark(); n = mock_count(); dm("실행: echo 거절 > rejected.txt")
    card = asked(s)
    go = ids(card and card["body"])
    kind, data = click(go[2] if len(go) > 2 else "permit:?:2")
    answer = said("Tool call rejected by user", s, 30)
    check("허락: 거절하면 명령이 돌지 않고 모델이 거절을 받음", "거절했습니다" in text_of(data) and answer and not os.path.exists(f"{WORK}/rejected.txt"), f"{text_of(data)} {answer and answer['body']}")
    kind, data = click(go[0] if go else "permit:?:0")
    check("허락: 이미 답한 요청의 버튼", "이미 닫힌 요청" in text_of(data), text_of(data))
    check("허락: 거절 뒤 대기 상태", wait_idle(40))

    # 원본은 파일 쓰기에는 허락을 구하지 않는다(실측 appclone/bench/host-permission-write-original.txt).
    s = mark(); dm("파일쓰기: written.txt")
    wrote = said("Successfully wrote", s, 30)
    check("허락: 파일 쓰기는 묻지 않고 함", bool(wrote) and os.path.exists(f"{WORK}/written.txt") and not dm_message(lambda b: embed(b).get("title", "").startswith("허락을 구합니다"), s, 2), str(wrote and wrote["body"])[:200])
    check("허락: 쓰기 뒤 대기 상태", wait_idle(40))

    # 다른 클라이언트(터미널)가 시작한 턴의 요청도 이 창에 온다. 허락할 사람이 여기에만 있다.
    s = mark()
    subprocess.run([f"{ROOT}/gjcn/target/release/examples/control", WORK, "turn.prompt", json.dumps({"text": "실행: echo 터미널 > terminal.txt"}, ensure_ascii=False)], stdout=subprocess.DEVNULL)
    card = asked(s)
    go = ids(card and card["body"])
    check("허락: 터미널에서 시작한 턴의 요청도 물음", bool(card) and len(go) == 4)
    # 답하지 않고 끈다: 요청은 취소되고 카드는 닫힌다.
    kind, data = command("approve", mode="off")
    check("/approve off: 끔", embed(data).get("title") == "허락 받기를 껐습니다", text_of(data))
    check("/approve off: 떠 있던 요청 카드를 닫음", bool(patched(s, "허락 받기를 꺼서 취소됐습니다")) and wait_idle(40) and not os.path.exists(f"{WORK}/terminal.txt"))
    s = mark(); dm("실행: echo 끈뒤 > after.txt")
    check("/approve off 뒤: 묻지 않고 명령이 돎", said("도구 결과를 받았습니다", s, 30) and os.path.exists(f"{WORK}/after.txt") and not asked(s, 3))
    check("/approve off 뒤 대기 상태", wait_idle(40))


def goal_cases():
    """목표(/goal): 정하면 그 글로 턴을 시작한다. 호스트가 이어 붙이는 턴의 답도 채팅 창에 보내고, 목표가 어떻게 됐는지 알린다."""
    card = lambda name, s, timeout=40: dm_message(lambda b: embed(b).get("title") == name, s, timeout)
    field = lambda data, name: {f["name"]: f["value"] for f in embed(data).get("fields", [])}.get(name)
    footer = lambda data: (embed(data).get("footer") or {}).get("text") or ""
    answers = lambda s: [e["body"]["content"] for e in log()[s:] if e["method"] == "POST" and e["path"] == "/channels/dm1/messages" and e["body"].get("content")]
    kind, data = command("goal")
    check("/goal: 목표가 없으면 없다고 알림", embed(data).get("title") == "목표" and "목표가 없습니다" in text_of(data), text_of(data))
    kind, data = command("goal", goal="pause")
    check("/goal pause: 멈출 목표가 없음", "멈출 목표가 없습니다" in text_of(data), text_of(data))
    kind, data = command("goal", goal="resume")
    check("/goal resume: 이을 목표가 없음", "이을 목표가 없습니다" in text_of(data), text_of(data))
    kind, data = command("goal", goal="set")
    check("/goal set: 목표가 없으면 쓰는 법을 알림", "목표를 적어 주세요" in text_of(data), text_of(data))

    # 이어 붙은 턴에서 모델이 목표를 끝낸다.
    n = mock_count(); s = mark()
    kind, data = command("goal", goal="바로끝 목표")
    check("/goal <목표>: 목표를 정함", embed(data).get("title") == "목표를 정했습니다" and embed(data).get("description") == "바로끝 목표" and field(data, "상태") == "진행 중", text_of(data))
    first = said("받은 글: 바로끝 목표", s)
    second = said("도구 결과를 받았습니다: Goal: 바로끝 목표", s, 40)
    done = card("목표가 끝났습니다", s)
    asked = mock_records(n)
    check("/goal: 목표 글로 턴을 시작하고 그 답을 보냄", first and asked and asked[0]["text"] == "바로끝 목표", f"{first and first['body']} {[r['text'][:40] for r in asked]}")
    check("/goal: 호스트가 이어 붙인 턴의 답도 보냄", bool(second), str(answers(s))[:400])
    check("/goal: 목표가 끝나면 알림", bool(done) and wait_idle(40))
    print(f"     (관측) 목표 하나에 모델 호출 {len(mock_records(n))}번, 채팅 창에 간 답 {len(answers(s))}개")
    kind, data = command("goal", goal="show")
    check("/goal show: 끝난 뒤에는 목표 없음", "목표가 없습니다" in text_of(data), text_of(data))

    # 도구 없이 글만 답하는 모델: 호스트는 끝없이 턴을 이어 붙인다. 세 번 이어지면 목표를 멈춘다.
    n = mock_count(); s = mark()
    kind, data = command("goal", goal="끝나지 않는 목표")
    stalled = card("목표를 멈췄습니다", s, 60)
    check("/goal: 도구 없이 답만 이어지면 목표를 멈추고 알림", stalled and "3번" in footer(stalled["body"]) and field(stalled["body"], "상태") == "멈춤", str(stalled and stalled["body"])[:300])
    check("/goal: 멈춘 뒤 대기 상태", wait_idle(60))
    turns = mock_count() - n
    time.sleep(3)
    print(f"     (관측) 멈출 때까지 모델 호출 {turns}번, 채팅 창에 간 답 {len(answers(s))}개")
    check("/goal: 멈춘 뒤에는 턴이 더 이어지지 않음", mock_count() - n == turns and turns < 60, f"{turns} → {mock_count() - n}")
    check("/goal: 멈춘 목표를 또 알리지 않음", not card("목표가 멈춰 있습니다", s, 1))
    kind, data = command("goal")
    check("/goal: 멈춘 목표를 보여 줌", embed(data).get("description") == "끝나지 않는 목표" and field(data, "상태") == "멈춤", text_of(data))
    kind, data = command("goal", goal="다른 목표")
    check("/goal <목표>: 이미 목표가 있으면 새로 정하지 않음", "/goal resume" in text_of(data) and field(data, "지금 목표") == "끝나지 않는 목표", text_of(data))

    # 멈춘 목표를 잇는다: 글 한 줄로 턴을 시작한다. 같은 모델이라 다시 멈춘다.
    n = mock_count(); s = mark()
    kind, data = command("goal", goal="resume")
    asked = mock_records(n)
    check("/goal resume: 멈춘 목표를 잇고 턴을 시작함", embed(data).get("title") == "목표를 이어서 합니다" and card("목표를 멈췄습니다", s, 60) and asked and asked[0]["text"] == "멈췄던 목표를 이어서 진행해 주세요.", f"{text_of(data)} {[r['text'][:40] for r in asked[:2]]}")
    check("/goal resume 뒤 대기 상태", wait_idle(60))

    kind, data = command("goal", goal="drop")
    go = [c["custom_id"] for row in (data or {}).get("components", []) for c in row["components"]]
    check("/goal drop: 확인 버튼", len(go) == 2 and go[0].startswith("goaldrop:") and go[1] == "cancel", str(go))
    kind, data = click(go[0] if go else "goaldrop:?")
    check("/goal drop: 확인 뒤 버림", embed(data).get("title") == "목표를 버렸습니다" and field(data, "상태") == "버림", text_of(data))
    kind, data = command("goal")
    check("/goal: 버린 뒤에는 목표 없음", "목표가 없습니다" in text_of(data), text_of(data))

    # 이어 붙은 턴이 도는 동안: 작업 중으로 보이고, 목표를 멈추면 그 턴이 끝난 뒤 더 이어지지 않는다.
    n = mock_count(); s = mark()
    kind, data = command("goal", goal="느린이어가기 목표")
    first = said("받은 글: 느린이어가기 목표", s)
    time.sleep(5)
    _, status = timed_command("status")
    state = field(status, "상태")
    check("/goal: 이어 붙은 턴이 도는 동안 작업 중으로 보임", first and state == "작업 중", f"{state} {first and first['body']}")
    # 호스트는 이어 붙은 턴을 어느 연결에게도 끊게 해 주지 않는다. 대신 목표를 멈춰 그 턴 뒤로 이어가지 않게 한다.
    took, data = timed_command("stop")
    check("/stop: 이어 붙은 턴은 끊지 못하니 목표를 멈춤", took < 3 and "목표를 멈춰 두었으니" in text_of(data), f"{took:.1f}초 {text_of(data)}")
    kind, data = command("goal")
    _, status = timed_command("status")
    check("/stop 뒤: 목표는 멈췄고 도는 턴은 그대로 돎", field(data, "상태") == "멈춤" and field(status, "상태") == "작업 중", f"{text_of(data)} {field(status, '상태')}")
    check("/stop 뒤: 도는 턴이 끝난 뒤 대기 상태", wait_idle(60))
    turns = mock_count() - n
    time.sleep(3)
    print(f"     (관측) 느린 목표: 모델 호출 {turns}번, 채팅 창에 간 답 {answers(s)}")
    check("/stop 뒤: 턴이 더 이어지지 않고, 직접 멈춘 목표는 또 알리지 않음", mock_count() - n == turns and not card("목표가 멈춰 있습니다", s, 1), f"{turns} → {mock_count() - n}")
    kind, data = command("goal", goal="drop")
    go = [c["custom_id"] for row in (data or {}).get("components", []) for c in row["components"]]
    kind, data = click(go[0] if go else "goaldrop:?")
    check("/goal drop: 멈춘 목표를 버림", embed(data).get("title") == "목표를 버렸습니다", text_of(data))
    check("/goal 뒤 대기 상태", wait_idle(40))


def progress_cases():
    """긴 턴의 진행 카드: 간격(이 시험에서는 4초)마다 카드 하나를 올리고 고치다가 턴이 끝나면 닫는다."""
    head = lambda e: embed(e["body"]).get("title") or ""
    posts = lambda s: [e for e in log()[s:] if e["method"] == "POST" and e["path"] == "/channels/dm1/messages" and head(e).startswith("작업 ")]
    patches = lambda s: [e for e in log()[s:] if e["method"] == "PATCH" and e["path"].startswith("/channels/dm1/messages/") and head(e).startswith("작업 ")]
    s = mark(); dm("답글: 금방 끝나는 턴")
    quick = said("금방 끝나는 턴", s, 40)
    check("진행: 금방 끝난 턴에는 카드를 올리지 않음", quick and wait_idle(40) and not posts(s) and not patches(s), f"{posts(s)} {patches(s)}")

    s = mark(); dm("말하고실행: sleep 13")
    # 할 일은 턴이 도는 동안만 둔다. 남겨 두면 원본이 턴 끝에 "남은 일을 하라"는 턴을 이어 간다.
    time.sleep(1.5)
    placed = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": e2e_images.TODO_PHASES}, ensure_ascii=False))
    first = wait(lambda e: e in posts(s), timeout=20, since=s)
    card = embed(first["body"]) if first else {}
    print(f"     (관측) 첫 진행 카드: {json.dumps(card, ensure_ascii=False)[:500]}")
    check("진행: 긴 턴에 카드를 올림(모델 호출 수, 할 일, 도는 도구, 최근 글)", placed and card.get("title", "").startswith("작업 중 · ") and {f["name"]: f["value"] for f in card.get("fields", [])} == {"모델 호출": "1번", "할 일": "1/3"}
          and card.get("description") == "▶️ 환경 만들기\n🔧 **bash** `sleep 13`\n**최근** 먼저 명령을 돌려 보겠습니다.", str(card)[:400])
    cleared = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": []}))
    answer = said("도구 결과를 받았습니다", s, 60)
    closed = wait(lambda e: e in patches(s) and head(e).startswith("작업 끝 · "), timeout=20, since=s)
    edits = patches(s)
    check("진행: 같은 카드를 고쳐 가다가 턴이 끝나면 닫음", cleared is not None and closed and len(posts(s)) == 1 and len(edits) >= 2 and len({e["path"] for e in edits}) == 1 and all(head(e).startswith("작업 중 · ") for e in edits[:-1])
          and embed(edits[-1]["body"]).get("description") == "모델 호출 2번" and not embed(edits[-1]["body"]).get("fields"), f"{[head(e) for e in edits]} {closed and closed['body']}")
    check("진행: 답은 따로 옴", answer, str([e["body"].get("content") for e in log()[s:] if e["path"] == "/channels/dm1/messages"])[:300])
    check("진행: 끝난 뒤 대기 상태", wait_idle(40))


def missed_cases():
    """듣지 못한 동안 온 DM: 브리지가 꺼져 있던 사이에 온 글을 다시 띄웠을 때 넘기는지, 오래된 글은 넘기지 않고 알리는지."""
    def written(text, ago=0, user="u1", clear=False):
        """채널 기록에만 넣는다(게이트웨이로는 가지 않는다)."""
        m = {"id": snowflake(ago), "type": 0, "channel_id": "dm1", "author": {"id": user}, "content": text, "attachments": []}
        http("POST", "/_history", {"message": m, "clear": clear})
        return m

    def stop_bridge():
        bridge.terminate(); bridge.wait(timeout=10)

    replies = lambda fragment, s: [e for e in log()[s:] if e["method"] == "POST" and e["path"] == "/channels/dm1/messages" and fragment in (e["body"].get("content") or "")]
    state = f"{HOME}/.local/state/gjc-bridge/discord/last-dm-dm1"
    check("놓친 DM: 본 곳을 파일에 적어 둠", os.path.exists(state) and open(state).read().isdigit(), state)

    s = mark(); stop_bridge()
    missed = written("답글: 꺼져 있을 때 보낸 글")
    written("답글: 남이 보낸 글", user="u2")
    start_bridge()
    asked = wait(lambda e: e["method"] == "GET" and e["path"].startswith("/channels/dm1/messages?after="), timeout=15, since=s)
    check("놓친 DM: 다시 붙으면 마지막으로 본 글 뒤를 물음", asked and asked["path"].endswith("&limit=100"), str(asked))
    check("놓친 DM: 꺼져 있던 사이의 글을 세션에 넘김", said("꺼져 있을 때 보낸 글", s, 40) and wait_idle(40))
    # 같은 글이 게이트웨이로 한 번 더 와도(이어받기가 다시 보내 줄 때) 두 번 넘기지 않는다.
    http("POST", "/_inject", {"t": "MESSAGE_CREATE", "d": missed})
    dm("답글: 다시 붙은 뒤의 글")
    later = said("다시 붙은 뒤의 글", s, 40)
    check("놓친 DM: 같은 글을 두 번 넘기지 않음", later and wait_idle(40) and len(replies("꺼져 있을 때 보낸 글", s)) == 1 and not replies("남이 보낸 글", s), str([e["body"].get("content") for e in log()[s:] if e["path"] == "/channels/dm1/messages"])[:300])

    # 오래 꺼져 있었던 경우: 본 곳을 20분 전으로 돌리고, 11분 전 글과 방금 글을 기록에 둔다.
    s = mark(); stop_bridge()
    open(state, "w").write(snowflake(1200))
    written("답글: 한참 전에 보낸 글", ago=660, clear=True)
    fresh = written("답글: 방금 보낸 글", ago=5)
    start_bridge()
    check("놓친 DM: 온 지 10분 안의 글은 넘김", said("방금 보낸 글", s, 40) and wait_idle(40))
    notice = said("꺼져 있는 동안 받은 글 1개는 온 지 10분이 넘어 세션에 넘기지 않았습니다", s, 10)
    check("놓친 DM: 오래된 글은 넘기지 않고 몇 개였는지 알림", notice and not replies("한참 전에 보낸 글", s), str([e["body"].get("content") for e in log()[s:] if e["path"] == "/channels/dm1/messages"])[:300])
    check("놓친 DM: 본 곳이 방금 글까지 나아감", open(state).read() == fresh["id"], open(state).read())
    lines = [line for line in open(f"{HOME}/bridge.log") if "듣지 못한 동안" in line]
    print(f"     (관측) 로그: {[line.strip()[9:] for line in lines]}")
    check("놓친 DM: 로그 콘솔에 남김", len(lines) == 2, str(lines))


def folder_cases():
    """작업 폴더 옮기기(`/cd`): 다른 폴더에서 세션을 띄우고, 메뉴로 돌아오고, 브리지를 다시 띄워도 옮긴 폴더에서 이어 가는지.
    들어올 때 WORK에는 도는 세션이 둘 있다(이어 띄운 첫 세션, `/new`로 띄운 둘째 세션)."""
    field = lambda data, name: {f["name"]: f["value"] for f in embed(data).get("fields", [])}.get(name)
    other = f"{HOME}/other/proj"
    os.makedirs(other)
    kind, data = command("cd")
    check("/cd: 지금 폴더와 도는 세션 수를 보여 줌", kind == 4 and f"지금 `{WORK}` · 실행 중인 세션 2개" in text_of(data) and "세션이 있는 다른 폴더가 없습니다" in text_of(data), text_of(data)[:300])
    kind, data = command("cd", path="없는폴더")
    check("/cd: 없는 폴더는 거절", kind == 4 and "`없는폴더` 폴더가 없습니다." in text_of(data), text_of(data))
    since = mark(); iid, token = interact(4, {"name": "cd", "options": [{"name": "path", "type": 3, "value": f"{HOME}/oth", "focused": True}]})
    auto = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since)
    values = [c["value"] for c in ((auto or {}).get("body", {}).get("data", {}).get("choices") or [])]
    check("/cd 자동 완성: 치는 경로 아래의 폴더", auto and auto["body"]["type"] == 8 and values == [f"{HOME}/other"], str(values))

    # 허락 받기를 켠 채 폴더를 떠나도 그 세션의 허락 받기를 끈다.
    command("approve", mode="on")
    kind, data = command("cd", path="../other/proj")
    check("/cd: 다른 폴더로 옮김", kind == 5 and f"작업 폴더를 `{other}`로 옮겼습니다." in text_of(data) and "이 폴더에는 세션이 없습니다" in text_of(data), text_of(data))
    check("/cd: 떠나는 세션에 켜 둔 허락 받기를 끔", "떠난 세션의 허락 받기를 껐습니다" in text_of(data), text_of(data))
    s = mark(); dm("거기 있나요")
    check("/cd 뒤: 옮긴 폴더에 세션이 없으면 안내", said("연결된 세션이 없습니다", s, 10))
    kind, data = command("resume")
    check("/cd 뒤: /resume 목록은 옮긴 폴더의 것", "이 폴더에 지난 세션이 없습니다" in text_of(data), text_of(data))

    kind, data = command("new")
    desc = embed(data).get("description", "")
    third = desc.split("`")[1] if "`" in desc else ""
    check("/cd 뒤 /new: 옮긴 폴더에서 세션을 띄움", len(third) == 36 and os.path.exists(f"{other}/.gjc/state/sdk/{third}.json"), text_of(data))
    time.sleep(1.5)
    s = mark(); dm("실행: pwd > where.txt")
    ran = said("도구 결과를 받았습니다", s, 30)
    where = open(f"{other}/where.txt").read().strip() if os.path.exists(f"{other}/where.txt") else None
    check("옮긴 폴더의 세션이 그 폴더에서 일함", ran and where == other, f"{where}")
    check("옮긴 폴더의 세션: 그 뒤 대기 상태", wait_idle(40))
    kind, data = command("status")
    check("/status: 옮긴 폴더를 보여 줌", field(data, "작업 폴더") == f"`{other}`", text_of(data))

    # 세션이 있는 폴더는 메뉴로 고른다(값은 경로의 지문).
    kind, data = command("cd")
    menu = ((data or {}).get("components") or [{}])[0].get("components", [{}])[0]
    option = next((o for o in menu.get("options", []) if o["label"] == WORK), None)
    check("/cd: 세션이 있는 폴더를 고르는 메뉴", menu.get("custom_id") == "cd" and option and len(option["value"]) == 16 and len(menu["options"]) == 1, str(menu)[:300])
    kind, data = click("cd", [option["value"]] if option else ["없음"])
    check("/cd 메뉴: 고른 폴더로 옮김(도는 세션이 여럿이면 고르게 함)", kind == 6 and f"작업 폴더를 `{WORK}`로 옮겼습니다." in text_of(data) and "실행 중인 세션이 2개입니다. `/resume`으로 고르세요." in text_of(data), text_of(data))
    kind, data = click("cd", ["0123456789abcdef"])
    check("/cd 메뉴: 모르는 값은 거절", kind == 7 and "더 이상 찾지 못했습니다" in text_of(data), text_of(data))
    kind, data = command("cd", path=other)
    check("/cd: 도는 세션이 하나인 폴더로 옮기면 그 세션에 붙음", f"실행 중인 세션 `{third}`에 연결했습니다" in text_of(data), text_of(data))
    time.sleep(1.5)
    s = mark(); dm("셋째에게")
    check("다시 붙은 세션이 답함", said("받은 글: 셋째에게", s) and wait_idle(40))

    # 브리지를 다시 띄워도(--cwd는 처음 폴더 그대로) 옮긴 폴더에서 이어 간다.
    memo = f"{HOME}/.local/state/gjc-bridge/discord/folder.json"
    saved = json.load(open(memo)) if os.path.exists(memo) else None
    check("/cd: 옮긴 폴더를 적어 둠", saved == {"base": WORK, "folder": other}, str(saved))
    bridge.terminate(); bridge.wait(timeout=10)
    start_bridge()
    time.sleep(3)
    kind, data = command("status")
    check("다시 띄운 브리지: 옮긴 폴더의 세션에 붙어 있음", field(data, "작업 폴더") == f"`{other}`" and third in ((embed(data).get("footer") or {}).get("text") or ""), text_of(data))
    s = mark(); dm("다시 띄운 뒤")
    check("다시 띄운 브리지: 그 세션이 답함", said("받은 글: 다시 띄운 뒤", s))
    move_cases(third, other)


def move_cases(third, other):
    """세션 옮기기(`/move`): 붙어 있는 세션을 다른 폴더로 옮기고, 옮겨진 세션을 끝낸 뒤 옮긴 폴더에서 이어 가는지.
    들어올 때 브리지는 `other`를 보고 거기서 도는 세션 `third`에 붙어 있다."""
    field = lambda data, name: {f["name"]: f["value"] for f in embed(data).get("fields", [])}.get(name)
    moved = f"{HOME}/other/moved"
    os.makedirs(moved)
    endpoint = lambda folder: f"{folder}/.gjc/state/sdk/{third}.json"
    pid_in = lambda folder: json.load(open(endpoint(folder))).get("pid") if os.path.exists(endpoint(folder)) else None
    memo = lambda: json.load(open(f"{HOME}/.local/state/gjc-bridge/discord/folder.json"))

    def end_session():
        command("exit")
        return click(f"exit:{third}")

    check("/move 전: 대기 상태", wait_idle(40))
    kind, data = command("move", path="없는폴더")
    check("/move: 없는 폴더는 거절", kind == 4 and "`없는폴더` 폴더가 없습니다." in text_of(data), text_of(data))
    since = mark(); iid, token = interact(4, {"name": "move", "options": [{"name": "path", "type": 3, "value": "../mov", "focused": True}]})
    auto = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since)
    values = [c["value"] for c in ((auto or {}).get("body", {}).get("data", {}).get("choices") or [])]
    check("/move 자동 완성: 세션이 일하는 폴더에서 본 경로", values == [f"{other}/../moved"], str(values))
    kind, data = command("move", path="../moved")
    check("/move: 세션을 다른 폴더로 옮김", kind == 5 and embed(data).get("title") == "세션을 옮겼습니다" and f"세션이 이제 `{moved}`에서 일합니다." in text_of(data), text_of(data))
    check("/move: endpoint는 띄운 폴더에 남음(원본 동작)", os.path.exists(endpoint(other)) and not os.path.exists(endpoint(moved)))
    kind, data = command("status")
    check("/status: 세션이 일하는 폴더를 보여 줌", field(data, "작업 폴더") == f"`{moved}`", text_of(data))
    s = mark(); dm("실행: pwd > where-moved.txt")
    ran = said("도구 결과를 받았습니다", s, 30)
    where = open(f"{moved}/where-moved.txt").read().strip() if os.path.exists(f"{moved}/where-moved.txt") else None
    check("옮긴 세션이 옮긴 폴더에서 일함", ran and where == moved, f"{where}")
    check("옮긴 세션: 그 뒤 대기 상태", wait_idle(40))
    kind, data = command("move", path=moved)
    check("/move: 이미 일하는 폴더로는 옮기지 않음", kind == 4 and "세션이 이미 그 폴더에서 일합니다." in text_of(data), text_of(data))

    pages = lambda: sorted(f"{d}/{n}" for d in (other, moved) for n in os.listdir(d) if n.endswith(".html"))
    s = mark(); kind, data = command("export")
    up = wait(lambda e: e in uploads(s), timeout=30, since=s)
    got = up["body"]["_files"] if up else []
    check("/export: 옮긴 세션의 대화를 올리고 파일을 남기지 않음", embed(data).get("title") == "대화 내보내기" and len(got) == 1 and got[0]["size"] > 10000 and pages() == [], f"{text_of(data)} {got} {pages()}")

    # 옮겨져 있던 세션을 끝내면 옮긴 폴더를 본다(그 세션은 거기서만 이어 띄울 수 있다).
    pid = pid_in(other)
    kind, data = end_session()
    check("/exit: 옮겨져 있던 세션을 끝내면 옮긴 폴더를 봄", embed(data).get("title") == "세션을 끝냈습니다" and "그 세션이 옮겨 가 있던 폴더를 봅니다" in text_of(data) and f"작업 폴더를 `{moved}`로 옮겼습니다." in text_of(data) and pid and not alive(pid), f"{text_of(data)} pid={pid}")
    check("/exit: 옮긴 폴더를 적어 둠", memo() == {"base": WORK, "folder": moved}, str(memo()))
    kind, data = command("resume", session=third)
    check("/resume: 옮긴 폴더에서 이어 띄움", kind == 5 and "연결했습니다" in text_of(data) and os.path.exists(endpoint(moved)), text_of(data))
    time.sleep(1.5)
    s = mark(); dm("옮긴 뒤 이어서")
    check("옮긴 폴더에서 이어 띄운 세션이 답함", said("받은 글: 옮긴 뒤 이어서", s) and wait_idle(40))

    # 다른 폴더를 보고 있어도 세션 id로 이어하면 그 세션의 폴더에서 띄우고 그 폴더를 본다.
    pid = pid_in(moved)
    end_session()
    kind, data = command("cd", path=other)
    check("옮겨 간 세션은 떠난 폴더의 것이 아님", f"작업 폴더를 `{other}`로 옮겼습니다." in text_of(data) and "이 폴더에는 세션이 없습니다" in text_of(data) and pid and not alive(pid), text_of(data))
    kind, data = command("resume", session=third)
    check("/resume: 다른 폴더의 세션은 그 폴더에서 띄우고 그 폴더를 봄", kind == 5 and "연결했습니다" in text_of(data) and f"이 세션의 폴더 `{moved}`를 봅니다." in text_of(data) and os.path.exists(endpoint(moved)), text_of(data))
    check("/resume: 옮겨 본 폴더를 적어 둠", memo() == {"base": WORK, "folder": moved}, str(memo()))
    time.sleep(1.5)
    s = mark(); dm("다른 폴더에서 이어서")
    check("다른 폴더에서 이어 띄운 세션이 답함", said("받은 글: 다른 폴더에서 이어서", s) and wait_idle(40))

    # 옮겨진 세션의 프로세스가 밖에서 끝나도 옮겨 가 있던 폴더를 본다.
    kind, data = command("move", path=other)
    check("/move: 전에 있던 폴더로 되돌림", f"세션이 이제 `{other}`에서 일합니다." in text_of(data), text_of(data))
    pid = pid_in(moved)
    if pid:
        os.kill(pid, 15)
    # 도는 턴이 없을 때 끝난 세션은 채팅 창에 알리지 않는다(로그에만 남긴다). 옮겨 본 폴더는 적어 둔 것으로 확인한다.
    deadline = time.time() + 30
    while time.time() < deadline and memo() != {"base": WORK, "folder": other}:
        time.sleep(0.5)
    check("옮겨진 세션이 밖에서 끝남: 옮겨 가 있던 폴더를 보고 적어 둠", pid and not alive(pid) and memo() == {"base": WORK, "folder": other}, f"{memo()} pid={pid}")

    # 다른 폴더에서 돌고 있는 세션은 또 띄우지 않고 그 폴더를 보고 붙는다(세션 파일은 옮겨 간 폴더에 있다).
    kind, data = command("resume", session=third)
    time.sleep(1.5)
    command("move", path=moved)
    pid = pid_in(other)
    command("cd", path=moved)
    kind, data = command("resume", session=third)
    same = pid and pid_in(other) == pid and alive(pid) and not (pid_in(moved) and alive(pid_in(moved)))
    check("/resume: 다른 폴더에서 도는 세션은 또 띄우지 않고 그 폴더를 보고 붙음", kind == 5 and "연결했습니다" in text_of(data) and f"이 세션의 폴더 `{other}`를 봅니다." in text_of(data) and same, f"{text_of(data)} pid={pid}")
    time.sleep(1.5)
    s = mark(); dm("도는 곳에 붙은 뒤")
    check("도는 곳에 붙은 세션이 답함", said("받은 글: 도는 곳에 붙은 뒤", s) and wait_idle(40))
    kind, data = command("status")
    check("/status: 붙은 세션이 일하는 폴더를 보여 줌", field(data, "작업 폴더") == f"`{moved}`", text_of(data))

    # 다시 띄우기 버튼: 옮긴 세션을 끝내고 세션이 일하는 폴더에서 이어 띄운다(옮긴 뒤 잃은 이벤트가 돌아온다).
    again = f"{HOME}/other/again"
    os.makedirs(again)
    kind, data = command("move", path="../again")
    go = [c["custom_id"] for row in (data or {}).get("components", []) for c in row["components"]]
    check("/move: 다시 띄우기 버튼을 닮", f"세션이 이제 `{again}`에서 일합니다." in text_of(data) and go == [f"restart:{third}"], f"{text_of(data)} {go}")
    kind, data = click("restart:01a1cc85-d33a-778a-8d76-e5ed8f96ca4e")
    check("다시 띄우기: 다른 세션의 버튼은 받지 않음", embed(data).get("title") == "취소했습니다" and "더 이상 연결돼 있지 않습니다" in text_of(data), text_of(data))
    pid = pid_in(other)
    s = mark(); kind, data = click(f"restart:{third}")
    fresh = pid_in(again)
    check("다시 띄우기: 세션을 끝내고 세션이 일하는 폴더에서 이어 띄움", embed(data).get("title") == "세션 다시 띄우기" and f"`{again}`에서 다시 띄워 연결했습니다" in text_of(data) and data.get("components") == [] and pid and not alive(pid) and fresh and fresh != pid and alive(fresh), f"{text_of(data)} pid={pid} fresh={fresh}")
    check("다시 띄우기: 세션이 끝났다는 글을 따로 보내지 않음", not said("세션이 끝났습니다", s, 3))
    check("다시 띄우기: 옮긴 폴더를 적어 둠", memo() == {"base": WORK, "folder": again}, str(memo()))
    time.sleep(1.5)
    s = mark(); dm("실행: pwd > where-again.txt")
    ran = said("도구 결과를 받았습니다", s, 30)
    where = open(f"{again}/where-again.txt").read().strip() if os.path.exists(f"{again}/where-again.txt") else None
    check("다시 띄운 세션이 그 폴더에서 일함", ran and where == again and wait_idle(40), f"{where}")
    kind, data = command("status")
    check("/status: 다시 띄운 세션의 폴더", field(data, "작업 폴더") == f"`{again}`", text_of(data))


def interact(kind, data, user="u1"):
    """인터랙션을 주입하고 (id, token)을 돌려준다."""
    global seq
    seq += 1
    iid, token = f"i{seq}", f"t{seq}"
    http("POST", "/_inject", {"t": "INTERACTION_CREATE", "d": {"id": iid, "token": token, "type": kind, "user": {"id": user}, "data": data}})
    return iid, token


def command(_command, **options):
    since = mark()
    iid, token = interact(2, {"name": _command, "options": [{"name": k, "type": 3, "value": v} for k, v in options.items()]})
    first = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since)
    if first is None:
        return None, None
    if first["body"]["type"] in (5, 6):
        # 미뤄 둔 답: 나중에 고친 본문이 최종 답이다.
        final = wait(lambda e: e["path"] == f"/webhooks/app1/{token}/messages/@original", timeout=90, since=since)
        return first["body"]["type"], (final or {}).get("body")
    return first["body"]["type"], first["body"].get("data")


def timed_command(_command, **options):
    """명령을 보내고 (첫 응답까지 걸린 초, 최종 본문)을 돌려준다. 디스코드는 3초 안에 첫 응답이 없으면 인터랙션을 버린다."""
    since = mark(); t0 = time.time()
    iid, token = interact(2, {"name": _command, "options": [{"name": k, "type": 3, "value": v} for k, v in options.items()]})
    first = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since, timeout=20)
    took = time.time() - t0
    if first is None:
        return took, None
    if first["body"]["type"] in (5, 6):
        final = wait(lambda e: e["path"] == f"/webhooks/app1/{token}/messages/@original", timeout=60, since=since)
        return took, (final or {}).get("body")
    return took, first["body"].get("data")


def wait_idle(limit=60):
    deadline = time.time() + limit
    while time.time() < deadline:
        _, data = timed_command("status")
        if {f["name"]: f["value"] for f in embed(data).get("fields", [])}.get("상태") == "대기 중":
            return True
        time.sleep(1)
    return False


def click(custom_id, values=None):
    since = mark()
    data = {"custom_id": custom_id}
    if values is not None:
        data["values"] = values
    iid, token = interact(3, data)
    first = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since)
    if first is None:
        return None, None
    if first["body"]["type"] == 6:
        final = wait(lambda e: e["path"] == f"/webhooks/app1/{token}/messages/@original", timeout=90, since=since)
        return 6, (final or {}).get("body")
    return first["body"]["type"], first["body"].get("data")


def embed(data):
    return ((data or {}).get("embeds") or [{}])[0]


def text_of(data):
    e = embed(data)
    return f"{e.get('title', '')} | {e.get('description', '')}"


def dm_message(pred, since, timeout=40):
    return wait(lambda e: e["method"] == "POST" and e["path"] == "/channels/dm1/messages" and pred(e["body"]), timeout=timeout, since=since)


def said(fragment, since, timeout=40):
    return dm_message(lambda b: fragment in (b.get("content") or ""), since, timeout)


def spawn(args, env=None, out=None):
    p = subprocess.Popen(args, env=env, stdout=out or subprocess.DEVNULL, stderr=out or subprocess.DEVNULL)
    procs.append(p)
    return p


def alive(pid):
    return os.path.isdir(f"/proc/{pid}")


def endpoint_pid(session_id):
    try:
        return json.load(open(f"{WORK}/.gjc/state/sdk/{session_id}.json"))["pid"]
    except (OSError, ValueError, KeyError):
        return None



def stop_broker():
    """이 시험의 agent 폴더로 뜬 브로커만 끝낸다. 남아 있으면 다음 실행이 HOME을 새로 만들 때 부딪힌다.
    끝나 가는 TUI가 브로커를 다시 띄울 수 있어 잠깐 뒤에 한 번 더 한다."""
    for _ in range(2):
        subprocess.run(["pkill", "-f", f"sdk broker-internal --agent-dir {HOME}/agent"], stderr=subprocess.DEVNULL)
        time.sleep(0.5)


def setup():
    stop_broker()
    subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
    shutil.rmtree(HOME, ignore_errors=True)
    shutil.copytree(SEED_HOME, HOME, symlinks=True)
    # 이 호스트에 떠 있는 로컬 모델 서버(llama-server 등)를 발견하면 /model 목록이 바뀐다. 씨앗 사본에서는 로컬 공급자를 닫힌 포트로 돌린다.
    with open(f"{HOME}/agent/.env", "a") as f:
        f.write("\nLLAMA_CPP_BASE_URL=http://127.0.0.1:1\nOMLX_BASE_URL=http://127.0.0.1:1/v1\nOLLAMA_BASE_URL=http://127.0.0.1:1\nLM_STUDIO_BASE_URL=http://127.0.0.1:1/v1\n")
    shutil.rmtree(WORK, ignore_errors=True)
    shutil.rmtree(f"{HOME}/agent/sessions", ignore_errors=True)
    os.makedirs(WORK)
    models = f"{HOME}/agent/models.yml"
    content = open(models).read()
    import re
    content = e2e_images.set_models(content, MOCK_PORT)
    open(models, "w").write(content)
    spawn([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(MOCK_PORT), f"{HOME}/mock.jsonl"])
    spawn([f"{ROOT}/gjcn/target/release/fake-discord", str(FAKE_PORT)])
    time.sleep(0.5)
    launch = f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"
    env = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent", DISCORD_BOT_TOKEN="fake-token", DISCORD_USER_ID="u1",
               DISCORD_API_BASE=API, GJC_LAUNCH=launch, GJC_TMUX_SESSION=TMUX, GJC_BRIDGE_TRACE="1", GJC_PROGRESS_SECS="4")
    global bridge_env
    bridge_env = env
    start_bridge()


def start_bridge():
    """브리지를 띄운다. 로그는 이어 쓴다(다시 띄우는 시험이 있다)."""
    global bridge
    bridge = spawn([f"{ROOT}/gjcn/target/release/gjc-discord", "--cwd", WORK, "--env", "/dev/null", *FEED], env=bridge_env, out=open(f"{HOME}/bridge.log", "a"))


def run():
    registered = wait(lambda e: e["method"] == "PUT" and e["path"] == "/applications/app1/commands", timeout=15)
    check("시작: 슬래시 명령 25개 등록", registered and len(registered["body"]) == 25)
    time.sleep(1.5)  # 게이트웨이 READY

    s = mark(); dm("아무도 없나요")
    check("세션 없음: DM 글에 안내", said("연결된 세션이 없습니다", s, 10))
    kind, data = command("status")
    check("세션 없음: /status", kind == 4 and embed(data).get("title") == "세션 없음", text_of(data))
    kind, data = interact_unauthorized()
    check("다른 사용자의 명령은 거절(본인만 보임)", kind == 4 and data.get("flags") == 64, str(data))

    kind, data = command("new")
    desc = embed(data).get("description", "")
    first = desc.split("`")[1] if "`" in desc else ""
    check("/new: 미룬 뒤 새 세션에 연결", kind == 5 and "연결했습니다" in desc and len(first) == 36, text_of(data))
    time.sleep(1.5)

    kind, data = command("status")
    fields = {f["name"]: f["value"] for f in embed(data).get("fields", [])}
    check("/status: 모델·상태·세션", fields.get("모델") == "`mock/m`" and fields.get("상태") == "대기 중" and first in embed(data).get("footer", {}).get("text", ""), str(fields))

    s = mark(); dm("안녕")
    check("DM → 세션 → DM 답", said("받은 글: 안녕", s))

    since = mark(); iid, token = interact(4, {"name": "model", "options": [{"name": "name", "type": 3, "value": "moc", "focused": True}]})
    auto = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since)
    values = [c["value"] for c in ((auto or {}).get("body", {}).get("data", {}).get("choices") or [])]
    check("/model 자동 완성", auto and auto["body"]["type"] == 8 and "mock/m" in values, str(values))
    kind, data = command("model", name="nope/x")
    check("/model: 없는 모델은 원본 오류 문구", "Model nope/x was not found." in text_of(data), text_of(data))
    kind, data = command("model", name="mock/m")
    check("/model: 바꾸기", embed(data).get("title") == "모델을 바꿨습니다" and "`mock/m`" in text_of(data), text_of(data))
    kind, data = command("model")
    menu = (((data or {}).get("components") or [{}])[0].get("components") or [{}])[0]
    picks = [o["value"] for o in menu.get("options", [])]
    providers = sorted({v.split("/")[0] for v in picks}) if menu.get("custom_id") == "model" else picks
    check("/model: 현재 모델과 고르는 메뉴", embed(data).get("title") == "모델" and "지금 `mock/m`" in text_of(data) and menu.get("custom_id") in ("model", "modelgroup") and picks, text_of(data))
    # 쓸 수 있는 공급자(자격이 있는 것)의 모델만 나와야 한다. 이 시험 환경에는 mock 공급자만 있다.
    check("/model: 쓸 수 있는 모델만", providers == ["mock"], f"{menu.get('custom_id')} {providers[:8]} ({len(picks)}개)")
    print(f"     (관측) /model 본문: {embed(data).get('description', '')[:160]!r}")
    kind, data = click("model", ["mock/m"])
    check("/model: 메뉴에서 고르면 바뀜", kind == 6 and embed(data).get("title") == "모델을 바꿨습니다" and data.get("components") == [], text_of(data))
    kind, data = click("model", ["nope/x"])
    check("/model: 메뉴의 없는 모델은 오류", kind == 6 and "Model nope/x was not found." in text_of(data), text_of(data))
    kind, data = click("modelgroup", ["mock"])
    sub = (((data or {}).get("components") or [{}])[0].get("components") or [{}])[0]
    check("/model: 묶음을 고르면 그 모델 메뉴", kind == 7 and embed(data).get("title") == "모델 · mock" and sub.get("custom_id") == "model" and "mock/m" in [o["value"] for o in sub.get("options", [])], text_of(data))
    kind, data = command("effort", level="high")
    check("/effort: 바꾸기", embed(data).get("title") == "추론 강도를 바꿨습니다", text_of(data))
    kind, data = command("effort")
    buttons = [b["custom_id"] for row in (data or {}).get("components", []) for b in row["components"]]
    check("/effort: 현재 강도와 버튼", embed(data).get("title") == "추론 강도" and "이 모델이 받는 값" in text_of(data) and buttons and all(b.startswith("effort:") for b in buttons), f"{text_of(data)} {buttons}")
    kind, data = click(buttons[0] if buttons else "effort:off")
    check("/effort: 버튼으로 바꿈", kind == 6 and embed(data).get("title") == "추론 강도를 바꿨습니다" and (buttons[0].split(":")[1] if buttons else "?") in text_of(data), text_of(data))
    kind, data = command("skills")
    title = embed(data).get("title", "")
    check("/skills: 목록", title.startswith("스킬"), text_of(data)[:200])
    print(f"     (관측) /skills 제목: {title}")
    kind, data = command("retry")
    check("/retry: 다시 시도할 턴 없음", embed(data).get("title") == "다시 시도할 턴이 없습니다", text_of(data))
    kind, data = command("stop")
    check("/stop: 진행 중인 작업 없음", "진행 중인 작업이 없습니다." in text_of(data), text_of(data))

    # 질문: 버튼으로 답하기
    s = mark(); dm("질문 해 줘")
    ask = dm_message(lambda b: embed(b).get("title") == "질문" and b.get("components"), s)
    buttons = [c for row in (ask or {}).get("body", {}).get("components", []) for c in row["components"]]
    check("질문: 임베드와 버튼", ask and [b["label"] for b in buttons] == ["1. 빠르게", "2. 안전하게", "3. Other (type your own)"] and buttons[1]["style"] == 1, str([b.get("label") for b in buttons]))
    if buttons:
        s2 = mark(); kind, data = click(buttons[1]["custom_id"])
        check("질문: 버튼 답 → 메시지 닫힘", kind == 6 and "답: 안전하게" in text_of(data) and data.get("components") == [], text_of(data))
        check("질문: 답이 도구 결과로 들어감", said("User selected: 안전하게", s2))
        kind, data = click(buttons[0]["custom_id"])
        check("질문: 닫힌 질문의 버튼", "이미 닫힌 질문입니다." in text_of(data), text_of(data))

    # 질문: 글로 답하기(Other → 직접 입력)
    s = mark(); dm("질문 해 줘")
    ask = dm_message(lambda b: embed(b).get("title") == "질문" and b.get("components"), s)
    if ask:
        s2 = mark(); dm("9")
        check("질문: 범위 밖 번호는 안내", said("1~3 사이 번호로 답해 주세요.", s2, 10))
        s3 = mark(); dm("3")
        editor = dm_message(lambda b: "답을 글로 써 주세요." in embed(b).get("description", ""), s3)
        check("질문: Other를 고르면 입력형 질문으로 바뀜", editor and editor["body"].get("components") == [])
        s4 = mark(); dm("직접 쓴 답")
        check("질문: 글 답이 도구 결과로 들어감", said("User provided custom input: 직접 쓴 답", s4))
        patched = [e for e in log()[s:] if e["method"] == "PATCH" and e["path"].startswith("/channels/dm1/messages/")]
        check("질문: 지난 질문 메시지의 버튼을 뗌", len(patched) >= 2 and all(e["body"].get("components") == [] for e in patched), str(len(patched)))
    else:
        check("질문: 두 번째 질문 표시", False)

    # 세션이 작업 중일 때(도구가 15초 도는 턴): 명령은 3초 안에 응답하고, 순서 줄을 막는 제어는 보내지 않는다.
    # 원본 호스트는 작업 중에 받은 model.set·turn.prompt를 턴이 끝날 때까지 붙들고 그 뒤의 제어를 모두 막는다.
    s = mark(); dm("실행: sleep 15"); time.sleep(4)
    took, data = timed_command("status")
    fields = {f["name"]: f["value"] for f in embed(data).get("fields", [])}
    check("작업 중: /status가 3초 안에 응답", took < 3 and fields.get("상태") == "작업 중", f"{took:.1f}초 {fields}")
    took, data = timed_command("model", name="mock/m")
    check("작업 중: /model은 턴이 끝난 뒤로 미룸", took < 3 and "이 턴이 끝나면 `mock/m`로 바꿉니다" in text_of(data), f"{took:.1f}초 {text_of(data)}")
    took, data = timed_command("retry")
    check("작업 중: /retry는 거절", took < 3 and "세션이 작업 중입니다" in text_of(data), f"{took:.1f}초 {text_of(data)}")
    took, data = timed_command("compact")
    check("작업 중: /compact는 거절", took < 3 and "세션이 작업 중입니다" in text_of(data), f"{took:.1f}초 {text_of(data)}")
    took, data = timed_command("effort", level="off")
    check("작업 중: /effort는 바로 바뀜", took < 3 and embed(data).get("title") == "추론 강도를 바꿨습니다", f"{took:.1f}초 {text_of(data)}")
    took, data = timed_command("skills")
    check("작업 중: /skills 조회", took < 3 and embed(data).get("title", "").startswith("스킬"), f"{took:.1f}초 {text_of(data)[:80]}")
    s2 = mark(); took, data = timed_command("stop")
    check("작업 중: /stop으로 멈춤", took < 3 and "멈췄습니다." in text_of(data), f"{took:.1f}초 {text_of(data)}")
    changed = dm_message(lambda b: embed(b).get("title") == "모델을 바꿨습니다", s2, 30)
    check("작업 중: 턴이 끝나면 미뤄 둔 모델로 바꾸고 알림", changed and "`mock/m`" in embed(changed["body"]).get("description", ""))
    check("작업 중: 멈춘 뒤 대기 상태", wait_idle(40))

    # 작업 중에 쓴 글은 진행 중인 턴에 넣는다(turn.steer). 다음 턴까지 기다리지 않는다.
    s = mark(); dm("실행: sleep 15"); time.sleep(4)
    t0 = time.time(); dm("중간에 한마디")
    steered = said("받은 글: 중간에 한마디", s, 40)
    check("작업 중: 글이 진행 중인 턴에 들어가 답이 옴", steered and "진행 중인 턴에 넣음" in open(f"{HOME}/bridge.log").read(), f"{time.time() - t0:.1f}초")
    print(f"     (관측) 작업 중에 쓴 글의 답까지 {time.time() - t0:.1f}초")
    check("작업 중: 끝난 뒤 대기 상태", wait_idle(60))

    # 속도 제한(429): 긴 답의 첫 통이 5초 동안 거절돼도 그동안 온 명령에 3초 안에 답하고, 답은 빠짐없이 순서대로 간다.
    s = mark(); http("POST", "/_limit", {"count": 1, "retry_after": 5}); dm("긴글")
    refused = wait(lambda e: e.get("status") == 429, since=s, timeout=40)
    took, data = timed_command("status")
    answered_at = mark()
    check("속도 제한: 대기 중에도 /status가 3초 안에 응답", refused and took < 3 and embed(data).get("title"), f"{took:.1f}초 {text_of(data)[:80]}")
    parts = []
    deadline = time.time() + 30
    while time.time() < deadline and sum(len(p) for p in parts) < 4800:
        parts = [e["body"].get("content") or "" for e in log()[s:] if e["path"] == "/channels/dm1/messages" and e["method"] == "POST" and e.get("status") != 429 and "embeds" not in e["body"]]
        time.sleep(0.3)
    first_ok = next((e["n"] for e in log()[s:] if e["path"] == "/channels/dm1/messages" and e.get("status") != 429), None)
    check("속도 제한: 거절된 통을 다시 보내 답이 빠짐없이 감", len(parts) == 3 and sum(len(p) for p in parts) >= 4800 and parts[0] == refused["body"]["content"], f"{[len(p) for p in parts]}")
    check("속도 제한: 답보다 명령 응답이 먼저 나감", first_ok is not None and first_ok >= answered_at, f"첫 통 {first_ok}, 명령 응답 뒤 {answered_at}")
    check("속도 제한: 끝난 뒤 대기 상태", wait_idle(40))

    # 터미널(다른 클라이언트)에서 시작한 턴은 DM으로 보내지 않는다
    s = mark()
    subprocess.run([f"{ROOT}/gjcn/target/release/examples/control", WORK, "turn.prompt", json.dumps({"text": "터미널에서 온 글"})], stdout=subprocess.DEVNULL)
    time.sleep(5)
    leaked = [e for e in log()[s:] if e["path"] == "/channels/dm1/messages"]
    check("터미널 턴은 DM에 보내지 않음", not leaked and "터미널 턴, 보내지 않음" in open(f"{HOME}/bridge.log").read(), str(leaked)[:200])

    # 다른 연결이 시작한 턴은 호스트가 멈춤을 허용하지 않는다(시작한 연결만 멈출 수 있다). 멈췄다고 하지 않는다.
    subprocess.run([f"{ROOT}/gjcn/target/release/examples/control", WORK, "turn.prompt", json.dumps({"text": "실행: sleep 10"})], stdout=subprocess.DEVNULL)
    time.sleep(4)
    took, data = timed_command("stop")
    check("터미널 턴: /stop은 멈출 수 없다고 알림", took < 3 and "이 창에서 시작한 작업이 아니어서" in text_of(data), f"{took:.1f}초 {text_of(data)}")
    check("터미널 턴: 끝난 뒤 대기 상태", wait_idle(60))

    # 16 KiB(턴 결과 조회의 한도)를 넘는 답도 끝까지 간다.
    s = mark(); dm("아주긴글")
    tail = said("599번째 줄입니다", s, 60)
    whole = "".join(e["body"].get("content") or "" for e in log()[s:] if e["path"] == "/channels/dm1/messages" and e["method"] == "POST" and e.get("status") != 429 and "embeds" not in e["body"])
    check("아주 긴 답: 잘리지 않고 끝까지 감", tail and whole.count("번째 줄입니다") == 600, f"{whole.count('번째 줄입니다')}줄")
    check("아주 긴 답: 끝난 뒤 대기 상태", wait_idle(40))

    # 프로바이더가 거절한 턴은 그 오류 문구를 알린다.
    s = mark(); dm("오류내기")
    failed = said("오류:", s, 60)
    check("실패한 턴: 프로바이더의 오류 문구를 알림", failed and "모의 프로바이더가 거절했습니다" in failed["body"]["content"], str(failed)[:300])
    check("실패한 턴: 끝난 뒤 대기 상태", wait_idle(60))

    # 실패한 턴을 /retry로 다시 돌리면 그 답이 온다.
    s = mark(); dm("한번실패 글")
    check("/retry: 먼저 실패를 알림", said("오류:", s, 60) and wait_idle(60))
    s = mark(); kind, data = command("retry")
    retried = said("받은 글: 한번실패 글", s, 60)
    check("/retry: 다시 돌린 턴의 답이 옴", retried, f"{text_of(data)} / {str(retried)[:200]}")
    check("/retry: 끝난 뒤 대기 상태", wait_idle(60))

    image_cases()
    outgoing_cases()
    more_command_cases()
    btw_cases()
    plan_cases()
    approve_cases()
    folded_cases()
    goal_cases()
    progress_cases()
    missed_cases()

    kind, data = command("clear")
    go = [c["custom_id"] for row in (data or {}).get("components", []) for c in row["components"]]
    check("/clear: 확인 버튼", go == [f"clear:{first}", "cancel"], str(go))
    kind, data = click("cancel")
    check("/clear: 취소", kind == 7 and embed(data).get("title") == "취소했습니다", text_of(data))
    kind, data = click(f"clear:{first}")
    check("/clear: 비우기", embed(data).get("title") == "대화를 비웠습니다", text_of(data))

    kind, data = command("compact")
    check("/compact: 미룬 뒤 결과", kind == 5 and embed(data).get("title") in ("요약했습니다", "요약"), text_of(data))
    print(f"     (관측) /compact 결과: {text_of(data)[:160]}")

    kind, data = command("resume")
    menu = ((data or {}).get("components") or [{}])[0].get("components", [{}])[0]
    check("/resume: 목록과 선택 메뉴", menu.get("custom_id") == "resume" and any(o["value"] == first and "지금 연결됨" in o["description"] for o in menu.get("options", [])), text_of(data)[:300])

    # 허락 받기를 켠 채 떠나면 그 세션의 명령이 답할 사람 없이 1분 뒤 취소된다. 옮길 때 끈다.
    command("approve", mode="on")
    kind, data = command("new")
    desc = embed(data).get("description", "")
    second = desc.split("`")[1] if "`" in desc else ""
    check("/new: 두 번째 세션", len(second) == 36 and second != first, text_of(data))
    check("/new: 떠나는 세션에 켜 둔 허락 받기를 끔", "떠난 세션의 허락 받기를 껐습니다" in desc, text_of(data))
    time.sleep(1.5)
    s = mark(); dm("둘째에게")
    check("두 번째 세션이 답함", said("받은 글: 둘째에게", s))

    kind, data = click("resume", [first])
    check("/resume: 실행 중인 세션으로 옮김", kind == 6 and "연결했습니다" in text_of(data) and first in text_of(data), text_of(data))
    time.sleep(1.5)
    s = mark(); dm("첫째에게")
    check("옮긴 세션이 답함", said("받은 글: 첫째에게", s))
    kind, data = command("approve")
    check("돌아온 세션: 허락 받기가 꺼져 있음", embed(data).get("title") == "허락 받기: 꺼짐", text_of(data))
    s = mark(); dm("실행: echo 옮긴뒤 > moved.txt")
    check("돌아온 세션: 묻지 않고 명령이 돎", said("도구 결과를 받았습니다", s, 30) and os.path.exists(f"{WORK}/moved.txt"))
    check("돌아온 세션: 그 뒤 대기 상태", wait_idle(40))

    pid = endpoint_pid(first)
    kind, data = command("exit")
    go = [c["custom_id"] for row in (data or {}).get("components", []) for c in row["components"]]
    check("/exit: 확인 버튼", go == [f"exit:{first}", "cancel"], str(go))
    kind, data = click(f"exit:{first}")
    check("/exit: 세션 프로세스가 끝남", kind == 6 and embed(data).get("title") == "세션을 끝냈습니다" and pid and not alive(pid), f"{text_of(data)} pid={pid}")
    s = mark(); dm("거기 있나요")
    check("/exit 뒤: 세션 없음 안내", said("연결된 세션이 없습니다", s, 10))

    kind, data = command("resume", session=first)
    check("/resume: 끝난 세션을 다시 띄워 연결", kind == 5 and "연결했습니다" in text_of(data), text_of(data))
    time.sleep(1.5)
    before = sum(1 for _ in open(f"{HOME}/mock.jsonl"))
    s = mark(); dm("이어서")
    check("이어 띄운 세션이 답함", said("받은 글: 이어서", s))
    kind, data = command("resume", session="$(id)")
    check("/resume: 이상한 세션 id는 거절", "세션 id가 올바르지 않습니다" in text_of(data), text_of(data))
    folder_cases()
    return before


def interact_unauthorized():
    since = mark()
    iid, token = interact(2, {"name": "status"}, user="u2")
    e = wait(lambda e: e["path"] == f"/interactions/{iid}/{token}/callback", since=since, timeout=10)
    return (e["body"]["type"], e["body"].get("data", {})) if e else (None, {})


def main():
    setup()
    try:
        run()
    finally:
        # 브리지가 보낸 요청 전체를 남긴다(실제 디스코드 본문 검증에 다시 쓴다).
        try:
            json.dump(log(), open(f"{HOME}/rest-log.json", "w"), ensure_ascii=False)
        except OSError:
            pass
        for p in procs:
            p.terminate()
        subprocess.run(["tmux", "kill-session", "-t", TMUX], stderr=subprocess.DEVNULL)
        stop_broker()
    failed = [n for n, ok in results if not ok]
    print(f"\n{len(results) - len(failed)}/{len(results)} 통과" + (f", 실패: {failed}" if failed else ""))
    sys.exit(1 if failed else 0)


main()
