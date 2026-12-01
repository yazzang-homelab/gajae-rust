#!/usr/bin/env python3
"""gjc-telegram 종단 시험.

가짜 텔레그램(gjcn/tools/fake-telegram) + 모의 프로바이더(bench/discord_ask_mock.py) + 원본 gjc TUI(tmux 창)를 띄우고,
브리지에 글·명령·버튼 누름을 주입해 브리지가 텔레그램으로 보내는 호출을 확인한다.

사용법: telegram_e2e.py <원본 gjc 바이너리> <준비된 HOME(온보딩을 마친 것)>
결과: 사례마다 PASS/FAIL 한 줄, 마지막에 요약. 실패가 있으면 종료 코드 1.
실제 텔레그램의 본문 검증(HTML 구문, 길이 한도)은 이 시험의 범위가 아니다.
"""
import hashlib, json, os, re, shutil, subprocess, sys, time, urllib.request
import e2e_images
from e2e_images import picture

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GJC, SEED_HOME = sys.argv[1], sys.argv[2]
HOME = "/tmp/tg-e2e"
WORK = f"{HOME}/work"
# 환경 변수 E2E_FEED(ring 또는 stream)를 주면 브리지를 그 방식으로 띄운다. 없으면 브리지의 기본값.
FEED = ["--feed", os.environ["E2E_FEED"]] if os.environ.get("E2E_FEED") else []
MOCK_PORT, FAKE_PORT = 18783, 18793
TMUX = "gjc-tg-e2e"
API = f"http://127.0.0.1:{FAKE_PORT}"
USER = 4242
results = []
procs = []
seq = 100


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


def mark():
    return len(log())


def wait(pred, timeout=30, since=0):
    """기록에서 since 뒤로 pred에 맞는 첫 항목을 기다린다."""
    end = time.time() + timeout
    while time.time() < end:
        for e in log()[since:]:
            if pred(e):
                return e
        time.sleep(0.2)
    return None


def delivered(e):
    """거절되지 않은 호출인지."""
    return "status" not in e


def write(text, user=USER, ago=0):
    """개인 대화에 글을 쓴다(명령도 글이다). `ago`초 전에 보낸 것으로 적는다."""
    global seq
    seq += 1
    http("POST", "/_inject", {"message": {"message_id": seq, "chat": {"id": user, "type": "private"}, "from": {"id": user}, "date": int(time.time() - ago), "text": text}})


def send(fields, user=USER):
    """개인 대화에 메시지 한 통을 보낸다. fields는 글 말고 붙는 것(photo, document, caption, media_group_id 등)이다."""
    global seq
    seq += 1
    http("POST", "/_inject", {"message": {"message_id": seq, "chat": {"id": user, "type": "private"}, "from": {"id": user}, "date": int(time.time()), **fields}})


def stored(file_id, data):
    """가짜 텔레그램에 파일을 올려 두고 그 file_id를 돌려준다."""
    http("POST", "/_file", {"file_id": file_id, "hex": data.hex()})
    return file_id


def photo(file_id, data):
    """사진 메시지의 photo 필드: 같은 그림의 작은 크기와 큰 크기. 큰 것만 받을 수 있게 올려 둔다."""
    return [{"file_id": f"{file_id}-small", "file_size": 10, "width": 9, "height": 9}, {"file_id": stored(file_id, data), "file_size": len(data), "width": 64, "height": 48}]


def mock_count():
    return sum(1 for _ in open(f"{HOME}/mock.jsonl"))


def image_cases():
    """개인 대화에 붙어 온 사진·이미지 파일을 세션에 넣는다."""
    png, jpeg, webp = picture("PNG"), picture("JPEG", (200, 120)), picture("WEBP")
    sha = lambda b: hashlib.sha256(b).hexdigest()
    images = lambda n: [r["images"] for r in e2e_images.mock_records(f"{HOME}/mock.jsonl", n) if r["images"]]

    n = mock_count(); s = mark(); send({"caption": "이 사진 봐 줘", "photo": photo("p1", jpeg)})
    answer = said("받은 글: 이 사진 봐 줘 [이미지 1장: image/jpeg", s)
    got = images(n)
    check("이미지: 사진과 글(캡션)을 모델에 전달", answer and got and len(got[0]) == 1, f"{answer and answer['body']} {got}")
    check("이미지: 가장 큰 크기를 내용 그대로 보냄", bool(got) and got[0][0]["sha256"] == sha(jpeg), f"{sha(jpeg)[:12]} {got}")
    check("이미지: 다 넣었으면 따로 알리지 않음", not said("넣지 못했습니다", s, 2))
    check("이미지: 끝난 뒤 대기 상태", wait_idle(40))

    # 여러 장을 한 번에 보내면 한 장씩 메시지 여러 통으로 온다(글은 한 통에만). 모아서 한 턴으로 넣는다.
    n = mock_count(); s = mark()
    send({"media_group_id": "g1", "photo": photo("a1", jpeg)})
    send({"media_group_id": "g1", "caption": "세 장 비교해 줘", "photo": photo("a2", png)})
    send({"media_group_id": "g1", "photo": photo("a3", webp)})
    answer = said("받은 글: 세 장 비교해 줘 [이미지 3장: image/jpeg", s)
    got = images(n)
    check("이미지: 한 번에 보낸 여러 장을 한 턴으로", answer and len(got) == 1 and [i["mime"] for i in got[0]] == ["image/jpeg", "image/png", "image/webp"], f"{answer and answer['body']} {got}")
    check("이미지: 여러 장 뒤 대기 상태", wait_idle(40))
    check("이미지: 여러 장에 '작업 중' 안내가 없음", not said("작업 중", s, 1))

    # 파일로 보낸 이미지(압축하지 않고 보내기)와 움직이지 않는 스티커(WebP).
    n = mock_count(); s = mark(); send({"caption": "파일로 보냄", "document": {"file_id": stored("d1", png), "file_name": "화면.png", "mime_type": "image/png", "file_size": len(png)}})
    check("이미지: 파일로 보낸 PNG", said("받은 글: 파일로 보냄 [이미지 1장: image/png", s) and images(n) and images(n)[0][0]["sha256"] == sha(png), str(images(n)))
    check("이미지: 파일 뒤 대기 상태", wait_idle(40))
    n = mock_count(); s = mark(); send({"sticker": {"file_id": stored("s1", webp), "is_animated": False, "is_video": False, "file_size": len(webp)}})
    check("이미지: 움직이지 않는 스티커(WebP)", said("[이미지 1장: image/webp", s), str(images(n)))
    check("이미지: 스티커 뒤 대기 상태", wait_idle(40))

    # 이미지가 아닌 파일은 저장하고 경로를 글에 적는다(글이 없어도 넣는다).
    n = mock_count(); s = mark(); send({"caption": "이 문서 봐 줘", "document": {"file_id": stored("d2", b"%PDF-1.7 test"), "file_name": "문서 1.pdf", "mime_type": "application/pdf", "file_size": 13}})
    answer = said("받은 글: 이 문서 봐 줘", s)
    record = next((r for r in e2e_images.mock_records(f"{HOME}/mock.jsonl", n) if "이 문서 봐 줘" in r["text"]), {"text": ""})
    files = e2e_images.saved_files(record["text"])
    print(f"     (관측) 모델이 받은 글: {record['text']!r}")
    inside = f"{HOME}/.local/state/gjc-bridge/telegram/files"
    check("첨부: 문서는 저장하고 경로를 글에 적음", answer and len(files) == 1 and files[0][1] == "application/pdf" and os.path.basename(files[0][0])[17:] == "문서_1.pdf" and open(files[0][0], "rb").read() == b"%PDF-1.7 test", str(files))
    check("첨부: 사용자만 볼 수 있는 곳에 저장", len(files) == 1 and os.path.dirname(files[0][0]) == inside and os.stat(files[0][0]).st_mode & 0o777 == 0o600 and os.stat(inside).st_mode & 0o777 == 0o700, str(files))
    check("첨부: 문서 뒤 대기 상태", wait_idle(40))
    n = mock_count(); s = mark(); send({"voice": {"file_id": stored("v1", b"OggS-voice"), "mime_type": "audio/ogg", "file_size": 10}})
    answer = said("받은 글: [user attached a file, saved to ", s)
    check("첨부: 글 없이 온 음성도 파일로 넣음", answer and "-음성 (audio/ogg)]" in answer["body"]["text"], str(answer and answer["body"]))
    check("첨부: 음성 뒤 대기 상태", wait_idle(40))

    # 받을 수 없는 것은 이유를 알리고 글만 넣는다.
    n = mock_count(); s = mark(); send({"caption": "너무 큰 것", "document": {"file_id": "없는것", "file_name": "큰것.png", "mime_type": "image/png"}})
    answer = said("받은 글: 너무 큰 것", s)
    note = said("첨부 1개는 넣지 못했습니다", s, 20)
    print(f"     (관측) 받을 수 없는 파일 안내: {note and note['body']['text']!r}")
    check("첨부: 받을 수 없는 파일은 이유를 알리고 글만 넣음", answer and "[이미지" not in answer["body"]["text"] and note and "큰것.png (받지 못함: getFile: 400 Bad Request: file is too big)" in note["body"]["text"], f"{answer and answer['body']} {note and note['body']}")
    check("첨부: 글만 넣은 뒤 대기 상태", wait_idle(40))
    n = mock_count(); s = mark(); send({"document": {"file_id": "없는것2", "file_name": "없는것.zip", "mime_type": "application/zip"}})
    note = said("첨부 1개는 넣지 못했습니다", s, 20)
    time.sleep(2)
    check("첨부: 넣을 것이 없으면 세션에 보내지 않음", note and mock_count() == n, f"{note and note['body']} 요청 {mock_count() - n}개")

    # 토큰이 든 주소(파일 받는 주소)가 로그에 남지 않는다.
    check("이미지: 로그에 봇 토큰이 없음", "fake-token" not in bridge_log())


def uploads(since):
    """since 뒤로 받아들여진 파일 올리기(sendPhoto, sendDocument)."""
    return [e for e in log()[since:] if e["method"] in ("sendPhoto", "sendDocument") and delivered(e)]


def outgoing_cases():
    """세션이 만든 이미지·파일을 개인 대화에 올린다."""
    files = e2e_images.outgoing_files(WORK, HOME)
    chart, pdf = files["out/chart.png"], files["out/보고서.pdf"]
    sha = lambda b: hashlib.sha256(b).hexdigest()
    upload = lambda since, timeout=30: wait(lambda e: e in uploads(since), timeout=timeout, since=since)
    shape = lambda e: (e["method"], e["body"].get("chat_id"), e["body"].get("caption"), [(f["field"], f["filename"], f["sha256"]) for f in e["body"]["_files"]])
    check("보내기: 띄운 세션의 시스템 프롬프트에 안내가 들어감", any(r.get("hint") for r in e2e_images.mock_records(f"{HOME}/mock.jsonl")))

    # 도구가 돌려준 이미지(read 도구로 읽은 그림). JPEG·PNG는 사진으로 올린다.
    s = mark(); write("그림읽기: shot.png")
    answer = said("받은 글: 그림읽기: shot.png [이미지 1장: image/", s, 60)
    up = upload(s)
    got = up["body"]["_files"] if up else []
    blobs = set(os.listdir(f"{HOME}/agent/blobs")) if os.path.isdir(f"{HOME}/agent/blobs") else set()
    print(f"     (관측) 읽은 PNG {len(files['shot.png'])}바이트 → 올린 것 {up and shape(up)} {got}")
    check("보내기: 도구가 돌려준 이미지를 답 뒤에 사진으로 올림", answer and up and up["n"] > answer["n"] and up["method"] == "sendPhoto" and up["body"].get("chat_id") == str(USER) and len(got) == 1 and got[0]["field"] == "photo" and got[0]["filename"].startswith("shot."), f"{answer and answer['n']} {up}")
    check("보내기: 올린 이미지는 세션이 저장한 내용 그대로", bool(got) and got[0]["sha256"] in blobs, f"{got} {sorted(blobs)[:3]}")
    check("보내기: 이미지 뒤 대기 상태", wait_idle(40))

    # 답에 `![설명](경로)`로 적힌 작업 폴더 안의 파일. 이미지가 아닌 것은 파일로 올린다.
    s = mark(); write("답글: 차트입니다 ![매출 차트](out/chart.png) 그리고 ![보고서.pdf](out/보고서.pdf) 끝")
    answer = said("차트입니다 [첨부: chart.png] 그리고 [첨부: 보고서.pdf] 끝", s, 60)
    wait(lambda e: len(uploads(s)) >= 2, timeout=30, since=s)
    got = [shape(e) for e in uploads(s)]
    check("보내기: 답의 표기를 첨부 표시로 바꿈", answer, str([e["body"].get("text") for e in log()[s:] if e["method"] == "sendMessage"]))
    check("보내기: 답에 적힌 파일을 내용 그대로 올림", got == [("sendPhoto", str(USER), "매출 차트", [("photo", "chart.png", sha(chart))]), ("sendDocument", str(USER), None, [("document", "보고서.pdf", sha(pdf))])], str(got))
    check("보내기: 파일 뒤 대기 상태", wait_idle(40))

    # 답에 적은 파일을 그 턴에 도구로 읽었으면 도구 결과 쪽(줄여진 사본)은 올리지 않는다.
    s = mark(); write("그림읽기: out/chart.png 답글: 여기 ![](out/chart.png)")
    answer = said("여기 [첨부: chart.png]", s, 60)
    upload(s)
    time.sleep(3)
    sent = [(f["filename"], f["sha256"]) for e in uploads(s) for f in e["body"]["_files"]]
    check("보내기: 답에 적은 파일을 도구로 읽었어도 한 번만 올림", answer and sent == [("chart.png", sha(chart))], str(sent))
    check("보내기: 겹친 뒤 대기 상태", wait_idle(40))

    # 작업 폴더 밖의 파일, 없는 파일은 올리지 않고 이유를 글에 적는다.
    s = mark(); write("답글: ![](../secret.txt) ![x](없음.png)")
    answer = said("[첨부 실패: secret.txt (작업 폴더 밖의 파일)] [첨부 실패: 없음.png (파일 없음)]", s, 60)
    time.sleep(3)
    check("보내기: 작업 폴더 밖의 파일과 없는 파일은 올리지 않고 이유를 알림", answer and not uploads(s), f"{[e['body'].get('text') for e in log()[s:] if e['method'] == 'sendMessage']} {uploads(s)}")
    check("보내기: 거절 뒤 대기 상태", wait_idle(40))

    # 텔레그램이 사진으로 받지 않으면 파일로 다시 올린다.
    http("POST", "/_fail", {"count": 1, "method": "sendPhoto", "code": 400, "description": "Bad Request: PHOTO_INVALID_DIMENSIONS"})
    s = mark(); write("답글: ![](out/chart.png)")
    up = upload(s, 60)
    refused = [e["method"] for e in log()[s:] if e.get("status") == 400]
    check("보내기: 사진으로 거절되면 파일로 올림", up and refused == ["sendPhoto"] and shape(up) == ("sendDocument", str(USER), None, [("document", "chart.png", sha(chart))]), f"{refused} {up and shape(up)}")
    check("보내기: 다시 올린 뒤 대기 상태", wait_idle(40))

    # 올리기가 끝내 거절되면 대화에 알린다.
    http("POST", "/_fail", {"count": 1, "method": "sendDocument", "code": 400, "description": "Bad Request: file must be non-empty"})
    s = mark(); write("답글: ![](out/보고서.pdf)")
    told = said("파일을 올리지 못했습니다: 보고서.pdf", s, 60)
    check("보내기: 올리기가 거절되면 알림", told and not uploads(s), f"{told} {uploads(s)}")
    check("보내기: 알린 뒤 대기 상태", wait_idle(40))


def more_command_cases():
    """세션 호스트의 조회·조작을 그대로 내놓는 명령: /usage, /todo, /diff, /rename."""
    card_body = lambda body: text_of(body).split("\n\n", 1)[1] if "\n\n" in text_of(body) else ""
    body = command("/usage")
    check("/usage: 토큰과 비용을 보여 줌", title(body) == "사용량" and set(fields(body)) >= {"입력", "출력", "캐시 읽기", "캐시 쓰기", "비용"} and fields(body)["입력"].endswith(" 토큰") and fields(body)["비용"].startswith("$"), text_of(body)[:300])

    body = command("/todo")
    check("/todo: 비어 있으면 그렇게 알림", "할 일 목록이 비어 있습니다" in text_of(body), text_of(body))
    replaced = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": e2e_images.TODO_PHASES}, ensure_ascii=False))
    body = command("/todo")
    expected_body = re.sub(r"\*\*(.+?)\*\*", r"<b>\1</b>", e2e_images.TODO_BODY)
    check("/todo: 단계별 할 일과 상태를 보여 줌", replaced and title(body) == "할 일 1/3" and expected_body in text_of(body), f"{replaced} {text_of(body)}")
    # 할 일을 남겨 두면 원본이 다음 턴 끝에 "남은 일을 하라"는 턴을 이어 간다(Reminder 1/3~3/3). 비워 둔다.
    emptied = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": []}))
    check("/todo: 시험이 넣은 할 일을 비움", emptied == {"replaced": []}, str(emptied))

    e2e_images.prepare_repo(WORK)
    s = mark(); body = command("/diff")
    shown = wait(lambda e: e["method"] == "sendMessage" and delivered(e) and e["body"].get("text", "").startswith("<pre>diff --git"), timeout=20, since=s)
    content = (shown or {}).get("body", {}).get("text", "")
    check("/diff: 바뀐 파일과 줄 수를 보여 줌", title(body) == "바뀐 파일 2개 (+2 −2)" and "<code>main.txt</code> +2 −1\n<code>old.txt</code> +0 −1" in text_of(body), text_of(body))
    check("/diff: 바뀐 내용을 코드 글로 보냄", shown and "-3번째 줄\n+고친 줄" in content and "-지울 파일" in content and content.endswith("</pre>") and not uploads(s), content[:300])
    s = mark(); body = command("/diff OLD")
    shown = wait(lambda e: e["method"] == "sendMessage" and delivered(e) and e["body"].get("text", "").startswith("<pre>diff --git"), timeout=20, since=s)
    content = (shown or {}).get("body", {}).get("text", "")
    check("/diff 경로: 경로의 일부로 한 파일만 봄", title(body) == "바뀐 파일 1개 (+0 −1)" and "-지울 파일" in content and "main.txt" not in content, f"{text_of(body)} / {content[:200]}")
    s = mark(); body = command("/diff 없는파일")
    time.sleep(2)
    check("/diff 경로: 맞는 파일이 없으면 알리고 아무것도 보내지 않음", "바뀐 파일은 2개입니다" in text_of(body) and len([e for e in log()[s:] if e["method"] in ("sendMessage", "sendDocument", "sendPhoto")]) == 1, text_of(body))
    e2e_images.grow_diff(WORK)
    expected = e2e_images.git(WORK, "diff").rstrip(b"\n")
    s = mark(); body = command("/diff")
    up = wait(lambda e: e in uploads(s), timeout=30, since=s)
    got = up["body"]["_files"] if up else []
    print(f"     (관측) 바뀐 내용 {len(expected)}바이트 → 올린 것 {up and up['method']} {got}")
    check("/diff: 길거나 울타리를 깨는 내용은 파일로 붙임", title(body) == "바뀐 파일 3개 (+403 −402)" and up and up["method"] == "sendDocument" and [(f["filename"], f["content_type"], f["size"], f["sha256"]) for f in got] == [("changes.diff", "text/plain; charset=utf-8", len(expected), hashlib.sha256(expected).hexdigest())], f"{text_of(body)} {got}")

    body = command("/rename 채팅에서 붙인 이름")
    meta = e2e_images.host(HOME, WORK, "query", "session.metadata") or [{}]
    check("/rename: 세션 이름을 바꿈", title(body) == "세션 이름을 바꿨습니다" and meta[0].get("name") == "채팅에서 붙인 이름", f"{text_of(body)} {meta}")
    body = command("/rename")
    check("/rename: 이름이 없으면 쓰는 법을 알림(세션에 넘기지 않음)", "바꿀 이름을 적어 주세요" in text_of(body), text_of(body))
    # /last, /jobs, /export: 마지막 답 다시 보기, 뒤에서 돌린 작업, 대화 내보내기.
    s = mark(); write("실행: echo jobs-probe 답글: 다시 볼 답")
    first = said("다시 볼 답", s, 60)
    check("새 명령: 준비 턴 뒤 대기 상태", bool(first) and wait_idle(40))
    s = mark(); body = command("/last")
    again = said("다시 볼 답", s, 20)
    check("/last: 마지막 답을 다시 보냄", title(body) == "마지막 답" and bool(again), f"{text_of(body)} {again}")
    body = command("/jobs")
    check("/jobs: 뒤에서 돌린 작업과 상태를 보여 줌", title(body) == "뒤에서 도는 작업: 0개" and "echo jobs-probe" in text_of(body) and "bash · 끝남" in text_of(body), text_of(body))
    pages = lambda: sorted(n for n in os.listdir(WORK) if n.endswith(".html"))
    before = pages()
    s = mark(); body = command("/export")
    up = wait(lambda e: e in uploads(s), timeout=30, since=s)
    got = up["body"]["_files"] if up else []
    name = got[0]["filename"] if got else ""
    print(f"     (관측) 내보낸 것 {[(f['filename'][:14], f['content_type'], f['size']) for f in got]}")
    check("/export: 대화를 HTML 파일로 올림", title(body) == "대화 내보내기" and up["method"] == "sendDocument" and len(got) == 1 and name.startswith("gjc-session-") and name.endswith(".html") and got[0]["content_type"] == "text/html; charset=utf-8" and got[0]["size"] > 10000, f"{text_of(body)} {got}")
    check("/export: 작업 폴더에 파일을 남기지 않음", pages() == before, str(pages()))
    if name:
        open(f"{WORK}/{name}", "w").write("old")
        s = mark(); command("/export")
        up = wait(lambda e: e in uploads(s), timeout=30, since=s)
        check("/export: 전부터 있던 파일은 지우지 않음(원본이 덮어씀)", bool(up) and os.path.exists(f"{WORK}/{name}") and os.path.getsize(f"{WORK}/{name}") > 10000, str(pages()))
        os.remove(f"{WORK}/{name}")
    check("새 명령 뒤 대기 상태", wait_idle(40))


def btw_cases():
    """곁질문(/btw): 작업을 끊지 않고 묻는다. 앞선 곁대화를 같이 보내고, 세션 기록에는 남기지 않는다."""
    records = lambda n: e2e_images.mock_records(f"{HOME}/mock.jsonl", n)
    start = mock_count()
    body = command("/btw 지금 상태 알려 줘")
    check("/btw: 답을 카드로 보여 줌", title(body) == "곁질문 · 지금 상태 알려 줘" and "받은 글: 지금 상태 알려 줘" in text_of(body) and "작업을 끊지 않았고 대화 기록에 남지 않습니다" in text_of(body), text_of(body)[:300])
    body = command("/btw 이어서 묻기")
    asked = [r for r in records(start) if r["text"] == "이어서 묻기"]
    check("/btw: 앞선 곁대화를 같이 보냄(모델에는 도구 없이)", len(asked) == 1 and asked[0]["tail"] == [["user", "지금 상태 알려 줘"], ["assistant", "받은 글: 지금 상태 알려 줘"], ["user", "이어서 묻기"]] and asked[0]["tools"] == [], str(asked)[:400])
    body = command("/btw")
    check("/btw: 질문이 없으면 쓰는 법을 알림(세션에 넘기지 않음)", "물을 것을 적어 주세요" in text_of(body), text_of(body))

    before = e2e_images.host(HOME, WORK, "query", "session.last_assistant")
    s = mark(); write("말하고실행: sleep 8")
    time.sleep(3)
    t0 = time.time(); body = command("/btw 뭐 하는 중이야?"); took = time.time() - t0
    state = fields(command("/status", timeout=20)).get("상태")
    print(f"     (관측) 턴 도중 곁질문의 답까지 {took:.2f}초, 그 뒤 세션 상태 {state}")
    check("/btw: 턴이 도는 중에도 바로 답함", "받은 글: 뭐 하는 중이야?" in text_of(body) and took < 5 and state == "작업 중", f"{took:.2f}초 {state} {text_of(body)}")
    answer = said("도구 결과를 받았습니다", s, 60)
    stray = said("뭐 하는 중이야", s, 1)
    after = e2e_images.host(HOME, WORK, "query", "session.last_assistant")
    check("/btw: 본 턴은 그대로 끝나고, 곁질문은 기록에 남지 않음", answer and not stray and before != after and after and after[0].startswith("도구 결과를 받았습니다"), f"{before} → {after} {stray}")
    check("/btw 뒤 대기 상태", wait_idle(40))
    # 모의 프로바이더는 글에 "질문"이 있으면 도구 호출만 돌려준다. 곁질문은 도구 없이 가므로 답 글이 비게 된다.
    body = command("/btw 질문만 하는 모델")
    check("/btw: 모델이 글로 답하지 않으면 그렇게 알림", title(body) == "곁질문 · 질문만 하는 모델" and "글로 답하지 않았습니다" in text_of(body), text_of(body))


def folded_cases():
    """뒤로 넘긴 명령: 도는 명령에 글이 끼어들면 호스트는 명령을 뒤로 넘기고 턴을 이어 간다. 명령이 끝나면 알림 글로 모델을 한 번 더 부르는데,
    그때 도는 턴이 없으면 시작·끝 이벤트(agent_start·agent_end)를 내지 않는다(실측 appclone/bench/host-notice-ring-original.txt)."""
    s = mark(); n = mock_count()
    write("실행: sleep 9"); time.sleep(4); write("끼어든 글")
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
    review = lambda s, timeout=25: card_with(lambda b: title(b).startswith("계획 검토"), s, timeout)
    ids = lambda body: [b["callback_data"] for b in buttons(body)]
    closed = lambda s, text, timeout=15: wait(lambda e: e["method"] == "editMessageText" and text in e["body"].get("text", ""), timeout=timeout, since=s)
    shown = lambda: title(command("/plan"))
    check("/plan: 처음에는 꺼져 있음", shown() == "계획 모드: 꺼짐")
    check("/plan: 모르는 말이면 쓰는 법을 알림", title(command("/plan 켜줘")) == "계획 모드")
    check("/plan on: 켬", title(command("/plan on")) == "계획 모드를 켰습니다")
    check("/plan: 켜져 있음", shown() == "계획 모드: 켜짐")

    s = mark(); write("계획쓰기: 시험 계획")
    card = review(s)
    go = ids(card and card["body"])
    check("계획: 승인을 구하면 계획 글과 승인 카드가 옴", card and said("1. 첫 단계", s, 5) and len(go) == 2 and go[0].startswith("plan:go:") and go[1] == "plan:off" and all(len(g.encode()) <= 64 for g in go), str(card and card["body"])[:300])
    check("계획: 승인을 기다리는 동안 세션은 대기 상태", wait_idle(20))
    check("계획: 검토는 이 창에서 하므로 터미널의 검토 창은 닫아 둠", bool(card) and not review_on_screen())
    s = mark()
    check("/plan: 승인 대기를 알리고 계획을 다시 올림", shown() == "계획 모드: 승인 대기" and bool(review(s, 10)) and bool(closed(s, "계획을 다시 올려 닫혔습니다", 5)))
    old, old_card = (go[0] if go else "plan:go:0"), message_id_of(card)

    s = mark(); write("계획쓰기: 고친 계획")
    card = review(s)
    go = ids(card and card["body"])
    check("계획: 고쳐 달라고 하면 옛 카드는 닫히고 새 계획이 옴", bool(closed(s, "새 턴이 시작돼 닫혔습니다")) and card and len(go) == 2 and go[0] != old and said("고친 계획", s, 5), str(card and card["body"])[:300])
    check("계획: 고친 뒤 대기 상태", wait_idle(20))
    took, body = press(old, old_card)
    check("계획: 바뀐 계획은 옛 버튼으로 승인하지 않음", "계획이 바뀌었습니다" in text_of(body), text_of(body))

    s = mark(); n = sum(1 for _ in open(f"{HOME}/mock.jsonl"))
    took, body = press(go[0] if go else "plan:go:0", message_id_of(card))
    check("계획: 승인하면 카드가 결과로 바뀌고 버튼이 떨어짐", "승인했습니다" in text_of(body) and not buttons(body), text_of(body))
    answered = said("You MUST keep going until complete", s, 30)
    got = [r.get("text", "") for r in e2e_images.mock_records(f"{HOME}/mock.jsonl", n)]
    check("계획: 세션이 원본의 승인 글을 받아 실행함", answered and any("Plan approved. You MUST execute it now." in t and "# 고친 계획" in t and "`local://PLAN.md`" in t for t in got), str(got)[-300:])
    check("계획: 승인 뒤 대기 상태", wait_idle(40))
    check("계획: 승인 뒤 터미널에 검토 창이 남지 않음", not review_on_screen())
    check("계획: 승인 뒤 계획 모드는 꺼져 있음", shown() == "계획 모드: 꺼짐")
    took, body = press(go[0] if go else "plan:go:0", message_id_of(card))
    check("계획: 이미 닫힌 검토의 버튼", "이미 닫힌 검토" in text_of(body), text_of(body))

    command("/plan on")
    s = mark(); write("계획쓰기: 버릴 계획")
    card = review(s)
    wait_idle(20)
    took, body = press("plan:off", message_id_of(card))
    check("계획: 카드에서 계획 모드를 끔", bool(card) and "계획 모드를 껐습니다" in text_of(body) and not buttons(body), text_of(body))
    check("/plan: 끈 뒤 꺼져 있음", shown() == "계획 모드: 꺼짐" and not review_on_screen())
    s = mark(); write("끈 뒤의 글")
    check("계획 모드를 끈 뒤: 보통으로 답함", said("받은 글: 끈 뒤의 글", s) and not review(s, 3))
    check("계획 모드를 끈 뒤 대기 상태", wait_idle(40))


def approve_cases():
    """도구 실행 허락(/approve): 켜면 세션이 명령을 실행하기 전에 채팅 창에 묻는다. 원본 실측 appclone/bench/host-permission-original.txt."""
    asked = lambda s, timeout=20: card_with(lambda b: title(b) == "허락을 구합니다 · bash", s, timeout)
    ids = lambda body: [b["callback_data"] for b in buttons(body)]
    check("/approve: 처음에는 꺼져 있음", title(command("/approve")) == "허락 받기: 꺼짐")
    check("/approve: 모르는 말이면 쓰는 법을 알림", title(command("/approve 켜줘")) == "허락 받기")
    body = command("/approve on")
    check("/approve on: 켜고 무엇을 묻는지 알림", title(body) == "허락 받기를 켰습니다" and "파일 쓰기와 고치기는 묻지 않고" in text_of(body), text_of(body))

    s = mark(); write("실행: echo 허락 > approved.txt")
    card = asked(s)
    go = ids(card and card["body"])
    check("허락: 명령을 실행하기 전에 카드로 물음", card and "echo 허락 &gt; approved.txt" in text_of(card["body"]) and len(go) == 4 and all(g.startswith("permit:") and len(g.encode()) <= 64 for g in go), str(card and card["body"])[:400])
    check("허락: 답을 기다리는 동안 작업 중이고 명령은 아직 돌지 않음", fields(command("/status", timeout=20)).get("상태") == "작업 중" and not os.path.exists(f"{WORK}/approved.txt"))
    body = command("/approve")
    check("/approve: 켜져 있고 기다리는 요청 1개", title(body) == "허락 받기: 켜짐" and "요청 1개" in text_of(body), text_of(body))
    took, body = press(go[0] if go else "permit:?:0", message_id_of(card))
    check("허락: 한 번 허락하면 카드를 결과로 고치고 버튼을 뗌", "한 번 허락했습니다" in text_of(body) and not buttons(body), text_of(body))
    check("허락: 허락한 명령이 돌고 답이 옴", said("도구 결과를 받았습니다", s, 30) and os.path.exists(f"{WORK}/approved.txt"))
    check("허락: 그 뒤 대기 상태", wait_idle(40))

    s = mark(); write("실행: echo 거절 > rejected.txt")
    card = asked(s)
    go = ids(card and card["body"])
    took, body = press(go[2] if len(go) > 2 else "permit:?:2", message_id_of(card))
    answer = said("Tool call rejected by user", s, 30)
    check("허락: 거절하면 명령이 돌지 않고 모델이 거절을 받음", "거절했습니다" in text_of(body) and answer and not os.path.exists(f"{WORK}/rejected.txt"), f"{text_of(body)} {answer and answer['body']}")
    check("허락: 거절 뒤 대기 상태", wait_idle(40))

    # 원본은 파일 쓰기에는 허락을 구하지 않는다(실측 appclone/bench/host-permission-write-original.txt).
    s = mark(); write("파일쓰기: written.txt")
    wrote = said("Successfully wrote", s, 30)
    check("허락: 파일 쓰기는 묻지 않고 함", bool(wrote) and os.path.exists(f"{WORK}/written.txt") and not card_with(lambda b: title(b).startswith("허락을 구합니다"), s, 2))
    check("허락: 쓰기 뒤 대기 상태", wait_idle(40))

    s = mark()
    subprocess.run([f"{ROOT}/gjcn/target/release/examples/control", WORK, "turn.prompt", json.dumps({"text": "실행: echo 터미널 > terminal.txt"}, ensure_ascii=False)], stdout=subprocess.DEVNULL)
    card = asked(s)
    check("허락: 터미널에서 시작한 턴의 요청도 물음", bool(card) and len(ids(card and card["body"])) == 4)
    check("/approve off: 끔", title(command("/approve off")) == "허락 받기를 껐습니다")
    closed = wait(lambda e: e["method"] == "editMessageText" and "허락 받기를 꺼서 취소됐습니다" in e["body"].get("text", ""), timeout=20, since=s)
    check("/approve off: 떠 있던 요청 카드를 닫음", bool(closed) and wait_idle(40) and not os.path.exists(f"{WORK}/terminal.txt"))
    s = mark(); write("실행: echo 끈뒤 > after.txt")
    check("/approve off 뒤: 묻지 않고 명령이 돎", said("도구 결과를 받았습니다", s, 30) and os.path.exists(f"{WORK}/after.txt") and not asked(s, 3))
    check("/approve off 뒤 대기 상태", wait_idle(40))


def goal_cases():
    """목표(/goal): 정하면 그 글로 턴을 시작한다. 호스트가 이어 붙이는 턴의 답도 채팅 창에 보내고, 목표가 어떻게 됐는지 알린다."""
    records = lambda n: e2e_images.mock_records(f"{HOME}/mock.jsonl", n)
    card = lambda name, s, timeout=40: card_with(lambda b: title(b) == name, s, timeout)
    answers = lambda s: [e["body"].get("text", "") for e in log()[s:] if e["method"] == "sendMessage" and delivered(e) and "reply_markup" not in e["body"]]
    check("/goal: 목표가 없으면 없다고 알림", "목표가 없습니다" in text_of(command("/goal")))
    check("/goal pause: 멈출 목표가 없음", "멈출 목표가 없습니다" in text_of(command("/goal pause")))
    check("/goal resume: 이을 목표가 없음", "이을 목표가 없습니다" in text_of(command("/goal resume")))
    check("/goal set: 목표가 없으면 쓰는 법을 알림", "목표를 적어 주세요" in text_of(command("/goal set")))

    # 이어 붙은 턴에서 모델이 목표를 끝낸다.
    n = mock_count(); s = mark()
    body = command("/goal 바로끝 목표")
    check("/goal <목표>: 목표를 정함", title(body) == "목표를 정했습니다" and "바로끝 목표" in text_of(body) and fields(body).get("상태") == "진행 중", text_of(body))
    first = said("받은 글: 바로끝 목표", s)
    second = said("도구 결과를 받았습니다: Goal: 바로끝 목표", s, 40)
    done = card("목표가 끝났습니다", s)
    asked = records(n)
    check("/goal: 목표 글로 턴을 시작하고 그 답을 보냄", first and asked and asked[0]["text"] == "바로끝 목표", f"{first and first['body']} {[r['text'][:40] for r in asked]}")
    check("/goal: 호스트가 이어 붙인 턴의 답도 보냄", bool(second), str(answers(s))[:400])
    check("/goal: 목표가 끝나면 알림", bool(done) and wait_idle(40))
    check("/goal show: 끝난 뒤에는 목표 없음", "목표가 없습니다" in text_of(command("/goal show")))

    # 도구 없이 글만 답하는 모델: 호스트는 끝없이 턴을 이어 붙인다. 세 번 이어지면 목표를 멈춘다.
    n = mock_count(); s = mark()
    command("/goal 끝나지 않는 목표")
    stalled = card("목표를 멈췄습니다", s, 60)
    check("/goal: 도구 없이 답만 이어지면 목표를 멈추고 알림", stalled and "3번" in text_of(stalled["body"]) and fields(stalled["body"]).get("상태") == "멈춤", str(stalled and stalled["body"])[:300])
    check("/goal: 멈춘 뒤 대기 상태", wait_idle(60))
    turns = mock_count() - n
    time.sleep(3)
    print(f"     (관측) 멈출 때까지 모델 호출 {turns}번, 채팅 창에 간 답 {len(answers(s))}개")
    check("/goal: 멈춘 뒤에는 턴이 더 이어지지 않음", mock_count() - n == turns and turns < 60, f"{turns} → {mock_count() - n}")
    body = command("/goal")
    check("/goal: 멈춘 목표를 보여 줌", "끝나지 않는 목표" in text_of(body) and fields(body).get("상태") == "멈춤", text_of(body))
    body = command("/goal 다른 목표")
    check("/goal <목표>: 이미 목표가 있으면 새로 정하지 않음", "/goal resume" in text_of(body) and "끝나지 않는 목표" in text_of(body), text_of(body))

    s = mark(); body = command("/goal drop")
    go = [b["callback_data"] for b in buttons(body)]
    check("/goal drop: 확인 버튼", len(go) == 2 and go[0].startswith("goaldrop:") and go[1] == "cancel", str(go))
    took, body = press(go[0] if go else "goaldrop:?", message_id_of(wait(is_card, since=s)))
    check("/goal drop: 확인 뒤 버림", title(body) == "목표를 버렸습니다" and fields(body).get("상태") == "버림", text_of(body))
    check("/goal: 버린 뒤에는 목표 없음", "목표가 없습니다" in text_of(command("/goal")))

    # 이어 붙은 턴이 도는 동안 목표를 멈춘다: 그 턴은 끝까지 돌고 더 이어지지 않는다.
    n = mock_count(); s = mark()
    command("/goal 느린이어가기 목표")
    first = said("받은 글: 느린이어가기 목표", s)
    time.sleep(5)
    state = fields(command("/status", timeout=20)).get("상태")
    check("/goal: 이어 붙은 턴이 도는 동안 작업 중으로 보임", first and state == "작업 중", f"{state} {first and first['body']}")
    took, body = timed_command("/goal pause")
    check("/goal pause: 턴 도중에도 바로 멈춤", took < 3 and title(body) == "목표를 멈췄습니다" and fields(body).get("상태") == "멈춤", f"{took:.1f}초 {text_of(body)}")
    check("/goal pause: 도는 턴이 끝난 뒤 대기 상태", wait_idle(60))
    turns = mock_count() - n
    time.sleep(3)
    print(f"     (관측) 느린 목표: 모델 호출 {turns}번, 채팅 창에 간 답 {answers(s)}")
    check("/goal pause: 그 뒤로 턴이 이어지지 않고, 직접 멈춘 목표는 또 알리지 않음", mock_count() - n == turns and not card("목표가 멈춰 있습니다", s, 1), f"{turns} → {mock_count() - n}")
    s = mark(); body = command("/goal drop")
    go = [b["callback_data"] for b in buttons(body)]
    took, body = press(go[0] if go else "goaldrop:?", message_id_of(wait(is_card, since=s)))
    check("/goal drop: 멈춘 목표를 버림", title(body) == "목표를 버렸습니다", text_of(body))
    check("/goal 뒤 대기 상태", wait_idle(40))


def is_progress(e):
    """긴 턴의 진행 카드(올린 것과 고친 것)인지."""
    # 제목이 `작업 중 · 1분 2초`, `작업 끝 · 3분` 꼴이다. `작업 폴더` 카드와 헷갈리지 않게 가운뎃점까지 본다.
    return e["method"] in ("sendMessage", "editMessageText") and delivered(e) and re.match(r"<b>작업 \S+ · ", e["body"].get("text", "")) is not None


def progress_cases():
    """긴 턴의 진행 카드: 간격(이 시험에서는 4초)마다 카드 하나를 올리고 고치다가 턴이 끝나면 닫는다."""
    posts = lambda s: [e for e in log()[s:] if is_progress(e) and e["method"] == "sendMessage"]
    edits_of = lambda s: [e for e in log()[s:] if is_progress(e) and e["method"] == "editMessageText"]
    s = mark(); write("답글: 금방 끝나는 턴")
    quick = said("금방 끝나는 턴", s, 40)
    check("진행: 금방 끝난 턴에는 카드를 올리지 않음", quick and wait_idle(40) and not posts(s) and not edits_of(s), f"{posts(s)} {edits_of(s)}")

    s = mark(); write("말하고실행: sleep 13")
    # 할 일은 턴이 도는 동안만 둔다. 남겨 두면 원본이 턴 끝에 "남은 일을 하라"는 턴을 이어 간다.
    time.sleep(1.5)
    placed = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": e2e_images.TODO_PHASES}, ensure_ascii=False))
    first = wait(lambda e: e in posts(s), timeout=20, since=s)
    body = first["body"] if first else {}
    print(f"     (관측) 첫 진행 카드: {json.dumps(text_of(body), ensure_ascii=False)[:500]}")
    check("진행: 긴 턴에 카드를 올림(모델 호출 수, 할 일, 도는 도구, 최근 글)", placed and title(body).startswith("작업 중 · ") and fields(body) == {"모델 호출": "1번", "할 일": "1/3"}
          and "\n\n▶️ 환경 만들기\n🔧 <b>bash</b> <code>sleep 13</code>\n<b>최근</b> 먼저 명령을 돌려 보겠습니다.\n" in text_of(body), text_of(body)[:400])
    cleared = e2e_images.host(HOME, WORK, "control", "todo.replace", json.dumps({"items": []}))
    answer = said("도구 결과를 받았습니다", s, 60)
    closed = wait(lambda e: e in edits_of(s) and title(e["body"]).startswith("작업 끝 · "), timeout=20, since=s)
    edits = edits_of(s)
    check("진행: 같은 카드를 고쳐 가다가 턴이 끝나면 닫음", cleared is not None and closed and len(posts(s)) == 1 and len(edits) >= 2 and {e["body"].get("message_id") for e in edits} == {message_id_of(first)}
          and all(title(e["body"]).startswith("작업 중 · ") for e in edits[:-1]) and text_of(edits[-1]["body"]) == f"<b>{title(edits[-1]['body'])}</b>\n\n모델 호출 2번", f"{[text_of(e['body']) for e in edits]}")
    check("진행: 답은 따로 옴", answer, str([e["body"].get("text") for e in log()[s:] if e["method"] == "sendMessage"])[:300])
    check("진행: 끝난 뒤 대기 상태", wait_idle(40))


def missed_cases():
    """꺼져 있던 동안 온 글: 텔레그램이 보관했다가 주는 글을 넘기는지, 오래된 글은 넘기지 않고 알리는지."""
    replies = lambda fragment, s: [e for e in log()[s:] if e["method"] == "sendMessage" and delivered(e) and fragment in e["body"].get("text", "")]
    s = mark()
    bridge.terminate(); bridge.wait(timeout=10)
    write("답글: 한참 전에 보낸 글", ago=660)
    write("/stop", ago=650)
    write("답글: 꺼져 있을 때 보낸 글", ago=20)
    start_bridge()
    check("밀린 글: 온 지 10분 안의 글은 다시 붙은 뒤 세션에 넘김", said("꺼져 있을 때 보낸 글", s, 40) and wait_idle(40))
    notice = said("꺼져 있는 동안 받은 글 2개는 온 지 10분이 넘어 세션에 넘기지 않았습니다", s, 10)
    check("밀린 글: 오래된 글과 명령은 넘기지 않고 몇 개였는지 한 번 알림", notice and len(replies("꺼져 있는 동안 받은 글", s)) == 1 and not replies("한참 전에 보낸 글", s) and not replies("진행 중인 작업이 없습니다", s),
          str([e["body"].get("text") for e in log()[s:] if e["method"] == "sendMessage"])[:300])
    write("답글: 다시 붙은 뒤의 글")
    check("밀린 글: 그 뒤의 글은 그대로 넘김", said("다시 붙은 뒤의 글", s, 40) and wait_idle(40) and len(replies("꺼져 있을 때 보낸 글", s)) == 1)


def folder_cases():
    """작업 폴더 옮기기(`/cd`): 다른 폴더에서 세션을 띄우고, 버튼으로 돌아오고, 브리지를 다시 띄워도 옮긴 폴더에서 이어 가는지.
    들어올 때 WORK에는 도는 세션이 둘 있다(이어 띄운 첫 세션, `/new`로 띄운 둘째 세션)."""
    other = f"{HOME}/other/proj"
    os.makedirs(other)
    body = command("/cd")
    check("/cd: 지금 폴더와 도는 세션 수를 보여 줌", f"지금 <code>{WORK}</code> · 실행 중인 세션 2개" in text_of(body) and "세션이 있는 다른 폴더가 없습니다" in text_of(body) and not buttons(body), text_of(body)[:300])
    body = command("/cd 없는폴더")
    check("/cd: 없는 폴더는 거절", "<code>없는폴더</code> 폴더가 없습니다." in text_of(body), text_of(body))

    # 허락 받기를 켠 채 폴더를 떠나도 그 세션의 허락 받기를 끈다.
    command("/approve on")
    body = command("/cd ../other/proj")
    check("/cd: 다른 폴더로 옮김", f"작업 폴더를 <code>{other}</code>로 옮겼습니다." in text_of(body) and "이 폴더에는 세션이 없습니다" in text_of(body), text_of(body))
    check("/cd: 떠나는 세션에 켜 둔 허락 받기를 끔", "떠난 세션의 허락 받기를 껐습니다" in text_of(body), text_of(body))
    s = mark(); write("거기 있나요")
    check("/cd 뒤: 옮긴 폴더에 세션이 없으면 안내", wait(lambda e: e["method"] == "sendMessage" and "연결된 세션이 없습니다" in e["body"].get("text", ""), timeout=10, since=s))
    body = command("/resume")
    check("/cd 뒤: /resume 목록은 옮긴 폴더의 것", "이 폴더에 지난 세션이 없습니다" in text_of(body), text_of(body))

    body = command("/new")
    found = re.search(r"<code>([0-9a-f-]{36})</code>", text_of(body))
    third = found.group(1) if found else ""
    check("/cd 뒤 /new: 옮긴 폴더에서 세션을 띄움", third and os.path.exists(f"{other}/.gjc/state/sdk/{third}.json"), text_of(body))
    time.sleep(1.5)
    s = mark(); write("실행: pwd > where.txt")
    ran = said("도구 결과를 받았습니다", s, 30)
    where = open(f"{other}/where.txt").read().strip() if os.path.exists(f"{other}/where.txt") else None
    check("옮긴 폴더의 세션이 그 폴더에서 일함", ran and where == other, f"{where}")
    check("옮긴 폴더의 세션: 그 뒤 대기 상태", wait_idle(40))
    check("/status: 옮긴 폴더를 보여 줌", fields(command("/status")).get("작업 폴더") == f"<code>{other}</code>")

    # 세션이 있는 폴더는 버튼으로 고른다(값은 경로의 지문).
    s = mark(); body = command("/cd")
    card = message_id_of(wait(is_card, since=s))
    choices = [b for b in buttons(body) if b["text"].startswith(f"{WORK} · ")]
    data = choices[0]["callback_data"] if choices else "cd:없음"
    check("/cd: 세션이 있는 폴더를 고르는 버튼", len(buttons(body)) == 1 and re.fullmatch(r"cd:[0-9a-f]{16}", data), str(buttons(body))[:300])
    took, body = press(data, card)
    check("/cd 버튼: 고른 폴더로 옮김(도는 세션이 여럿이면 고르게 함)", f"작업 폴더를 <code>{WORK}</code>로 옮겼습니다." in text_of(body) and "실행 중인 세션이 2개입니다. <code>/resume</code>으로 고르세요." in text_of(body), text_of(body))
    took, body = press("cd:0123456789abcdef", card)
    check("/cd 버튼: 모르는 값은 거절", "더 이상 찾지 못했습니다" in text_of(body), text_of(body))
    body = command(f"/cd {other}")
    check("/cd: 도는 세션이 하나인 폴더로 옮기면 그 세션에 붙음", f"실행 중인 세션 <code>{third}</code>에 연결했습니다" in text_of(body), text_of(body))
    time.sleep(1.5)
    s = mark(); write("셋째에게")
    check("다시 붙은 세션이 답함", said("받은 글: 셋째에게", s) and wait_idle(40))

    # 브리지를 다시 띄워도(--cwd는 처음 폴더 그대로) 옮긴 폴더에서 이어 간다.
    memo = f"{HOME}/.local/state/gjc-bridge/telegram/folder.json"
    saved = json.load(open(memo)) if os.path.exists(memo) else None
    check("/cd: 옮긴 폴더를 적어 둠", saved == {"base": WORK, "folder": other}, str(saved))
    bridge.terminate(); bridge.wait(timeout=10)
    start_bridge()
    time.sleep(3)
    body = command("/status")
    check("다시 띄운 브리지: 옮긴 폴더의 세션에 붙어 있음", fields(body).get("작업 폴더") == f"<code>{other}</code>" and third in text_of(body), text_of(body))
    s = mark(); write("다시 띄운 뒤")
    check("다시 띄운 브리지: 그 세션이 답함", said("받은 글: 다시 띄운 뒤", s))
    move_cases(third, other)


def move_cases(third, other):
    """세션 옮기기(`/move`): 붙어 있는 세션을 다른 폴더로 옮기고, 옮겨진 세션을 끝낸 뒤 옮긴 폴더에서 이어 가는지.
    들어올 때 브리지는 `other`를 보고 거기서 도는 세션 `third`에 붙어 있다."""
    moved = f"{HOME}/other/moved"
    os.makedirs(moved)
    endpoint = lambda folder: f"{folder}/.gjc/state/sdk/{third}.json"
    pid_in = lambda folder: json.load(open(endpoint(folder))).get("pid") if os.path.exists(endpoint(folder)) else None
    memo = lambda: json.load(open(f"{HOME}/.local/state/gjc-bridge/telegram/folder.json"))

    def end_session():
        s = mark(); command("/exit")
        return press(f"exit:{third}", message_id_of(wait(is_card, since=s)))[1]

    check("/move 전: 대기 상태", wait_idle(40))
    body = command("/move")
    check("/move: 폴더를 안 적으면 쓰는 법을 알려 줌", "옮길 폴더를 적으세요" in text_of(body), text_of(body))
    body = command("/move 없는폴더")
    check("/move: 없는 폴더는 거절", "<code>없는폴더</code> 폴더가 없습니다." in text_of(body), text_of(body))
    body = command("/move ../moved")
    check("/move: 세션을 다른 폴더로 옮김", title(body) == "세션을 옮겼습니다" and f"세션이 이제 <code>{moved}</code>에서 일합니다." in text_of(body), text_of(body))
    check("/move: endpoint는 띄운 폴더에 남음(원본 동작)", os.path.exists(endpoint(other)) and not os.path.exists(endpoint(moved)))
    check("/status: 세션이 일하는 폴더를 보여 줌", fields(command("/status")).get("작업 폴더") == f"<code>{moved}</code>")
    s = mark(); write("실행: pwd > where-moved.txt")
    ran = said("도구 결과를 받았습니다", s, 30)
    where = open(f"{moved}/where-moved.txt").read().strip() if os.path.exists(f"{moved}/where-moved.txt") else None
    check("옮긴 세션이 옮긴 폴더에서 일함", ran and where == moved, f"{where}")
    check("옮긴 세션: 그 뒤 대기 상태", wait_idle(40))
    body = command(f"/move {moved}")
    check("/move: 이미 일하는 폴더로는 옮기지 않음", "세션이 이미 그 폴더에서 일합니다." in text_of(body), text_of(body))

    pages = lambda: sorted(f"{d}/{n}" for d in (other, moved) for n in os.listdir(d) if n.endswith(".html"))
    s = mark(); body = command("/export")
    up = wait(lambda e: e in uploads(s), timeout=30, since=s)
    got = up["body"]["_files"] if up else []
    check("/export: 옮긴 세션의 대화를 올리고 파일을 남기지 않음", title(body) == "대화 내보내기" and len(got) == 1 and got[0]["size"] > 10000 and pages() == [], f"{text_of(body)} {got} {pages()}")

    # 옮겨져 있던 세션을 끝내면 옮긴 폴더를 본다(그 세션은 거기서만 이어 띄울 수 있다).
    pid = pid_in(other)
    body = end_session()
    check("/exit: 옮겨져 있던 세션을 끝내면 옮긴 폴더를 봄", title(body) == "세션을 끝냈습니다" and "그 세션이 옮겨 가 있던 폴더를 봅니다" in text_of(body) and f"작업 폴더를 <code>{moved}</code>로 옮겼습니다." in text_of(body) and pid and not alive(pid), f"{text_of(body)} pid={pid}")
    check("/exit: 옮긴 폴더를 적어 둠", memo() == {"base": WORK, "folder": moved}, str(memo()))
    body = command(f"/resume {third}")
    check("/resume: 옮긴 폴더에서 이어 띄움", "연결했습니다" in text_of(body) and os.path.exists(endpoint(moved)), text_of(body))
    time.sleep(1.5)
    s = mark(); write("옮긴 뒤 이어서")
    check("옮긴 폴더에서 이어 띄운 세션이 답함", said("받은 글: 옮긴 뒤 이어서", s) and wait_idle(40))

    # 다른 폴더를 보고 있어도 세션 id로 이어하면 그 세션의 폴더에서 띄우고 그 폴더를 본다.
    pid = pid_in(moved)
    end_session()
    body = command(f"/cd {other}")
    check("옮겨 간 세션은 떠난 폴더의 것이 아님", f"작업 폴더를 <code>{other}</code>로 옮겼습니다." in text_of(body) and "이 폴더에는 세션이 없습니다" in text_of(body) and pid and not alive(pid), text_of(body))
    body = command(f"/resume {third}")
    check("/resume: 다른 폴더의 세션은 그 폴더에서 띄우고 그 폴더를 봄", "연결했습니다" in text_of(body) and f"이 세션의 폴더 <code>{moved}</code>를 봅니다." in text_of(body) and os.path.exists(endpoint(moved)), text_of(body))
    check("/resume: 옮겨 본 폴더를 적어 둠", memo() == {"base": WORK, "folder": moved}, str(memo()))
    time.sleep(1.5)
    s = mark(); write("다른 폴더에서 이어서")
    check("다른 폴더에서 이어 띄운 세션이 답함", said("받은 글: 다른 폴더에서 이어서", s) and wait_idle(40))

    # 옮겨진 세션의 프로세스가 밖에서 끝나도 옮겨 가 있던 폴더를 본다.
    body = command(f"/move {other}")
    check("/move: 전에 있던 폴더로 되돌림", f"세션이 이제 <code>{other}</code>에서 일합니다." in text_of(body), text_of(body))
    pid = pid_in(moved)
    if pid:
        os.kill(pid, 15)
    # 도는 턴이 없을 때 끝난 세션은 채팅 창에 알리지 않는다(로그에만 남긴다). 옮겨 본 폴더는 적어 둔 것으로 확인한다.
    deadline = time.time() + 30
    while time.time() < deadline and memo() != {"base": WORK, "folder": other}:
        time.sleep(0.5)
    check("옮겨진 세션이 밖에서 끝남: 옮겨 가 있던 폴더를 보고 적어 둠", pid and not alive(pid) and memo() == {"base": WORK, "folder": other}, f"{memo()} pid={pid}")

    # 다른 폴더에서 돌고 있는 세션은 또 띄우지 않고 그 폴더를 보고 붙는다(세션 파일은 옮겨 간 폴더에 있다).
    command(f"/resume {third}")
    time.sleep(1.5)
    command(f"/move {moved}")
    pid = pid_in(other)
    command(f"/cd {moved}")
    body = command(f"/resume {third}")
    same = pid and pid_in(other) == pid and alive(pid) and not (pid_in(moved) and alive(pid_in(moved)))
    check("/resume: 다른 폴더에서 도는 세션은 또 띄우지 않고 그 폴더를 보고 붙음", "연결했습니다" in text_of(body) and f"이 세션의 폴더 <code>{other}</code>를 봅니다." in text_of(body) and same, f"{text_of(body)} pid={pid}")
    time.sleep(1.5)
    s = mark(); write("도는 곳에 붙은 뒤")
    check("도는 곳에 붙은 세션이 답함", said("받은 글: 도는 곳에 붙은 뒤", s) and wait_idle(40))
    check("/status: 붙은 세션이 일하는 폴더를 보여 줌", fields(command("/status")).get("작업 폴더") == f"<code>{moved}</code>")

    # 다시 띄우기 버튼: 옮긴 세션을 끝내고 세션이 일하는 폴더에서 이어 띄운다(옮긴 뒤 잃은 이벤트가 돌아온다).
    again = f"{HOME}/other/again"
    os.makedirs(again)
    s = mark(); write("/move ../again")
    card = wait(is_card, since=s)
    body = (card or {}).get("body")
    go = [b["callback_data"] for row in ((body or {}).get("reply_markup") or {}).get("inline_keyboard", []) for b in row]
    check("/move: 다시 띄우기 버튼을 닮", f"세션이 이제 <code>{again}</code>에서 일합니다." in text_of(body) and go == [f"restart:{third}"], f"{text_of(body)} {go}")
    took, body = press("restart:01a1cc85-d33a-778a-8d76-e5ed8f96ca4e", message_id_of(card))
    check("다시 띄우기: 다른 세션의 버튼은 받지 않음", title(body) == "취소했습니다" and "더 이상 연결돼 있지 않습니다" in text_of(body), text_of(body))
    s = mark(); write(f"/move {moved}")
    card = wait(is_card, since=s)
    pid = pid_in(other)
    s = mark(); took, body = press(f"restart:{third}", message_id_of(card))
    fresh = pid_in(moved)
    check("다시 띄우기: 세션을 끝내고 세션이 일하는 폴더에서 이어 띄움", title(body) == "세션 다시 띄우기" and f"<code>{moved}</code>에서 다시 띄워 연결했습니다" in text_of(body) and pid and not alive(pid) and fresh and fresh != pid and alive(fresh), f"{text_of(body)} pid={pid} fresh={fresh}")
    check("다시 띄우기: 세션이 끝났다는 글을 따로 보내지 않음", not said("세션이 끝났습니다", s, 3))
    check("다시 띄우기: 옮긴 폴더를 적어 둠", memo() == {"base": WORK, "folder": moved}, str(memo()))
    time.sleep(1.5)
    s = mark(); write("실행: pwd > where-again.txt")
    ran = said("도구 결과를 받았습니다", s, 30)
    where = open(f"{moved}/where-again.txt").read().strip() if os.path.exists(f"{moved}/where-again.txt") else None
    check("다시 띄운 세션이 그 폴더에서 일함", ran and where == moved and wait_idle(40), f"{where}")
    check("/status: 다시 띄운 세션의 폴더", fields(command("/status")).get("작업 폴더") == f"<code>{moved}</code>")


def is_card(e):
    return e["method"] == "sendMessage" and delivered(e) and "reply_markup" in e["body"] and not is_progress(e)


def command(text, timeout=90):
    """명령을 보내고 답으로 온 카드 본문을 돌려준다."""
    since = mark()
    write(text)
    e = wait(is_card, timeout=timeout, since=since)
    return (e or {}).get("body")


def timed_command(text):
    """명령을 보내고 (답 카드까지 걸린 초, 본문)을 돌려준다."""
    t0 = time.time()
    body = command(text, timeout=30)
    return time.time() - t0, body


def press(data, message_id, user=USER, timeout=90):
    """버튼을 누르고 (누름에 대한 답까지 걸린 초, 고쳐진 메시지 본문)을 돌려준다."""
    global seq
    seq += 1
    since = mark(); t0 = time.time()
    callback = f"cb{seq}"
    http("POST", "/_inject", {"callback_query": {"id": callback, "from": {"id": user}, "message": {"message_id": message_id, "chat": {"id": user, "type": "private"}}, "data": data}})
    answered = wait(lambda e: e["method"] == "answerCallbackQuery" and e["body"].get("callback_query_id") == callback, timeout=20, since=since)
    took = time.time() - t0 if answered else None
    edited = wait(lambda e: e["method"] == "editMessageText" and e["body"].get("message_id") == message_id, timeout=timeout, since=since)
    return took, (edited or {}).get("body")


def text_of(body):
    return (body or {}).get("text", "")


def title(body):
    m = re.match(r"<b>(.*?)</b>", text_of(body))
    return m.group(1) if m else ""


def fields(body):
    return dict(re.findall(r"\n<b>(.+?)</b>  (.*)", text_of(body)))


def buttons(body):
    return [b for row in ((body or {}).get("reply_markup") or {}).get("inline_keyboard", []) for b in row]


def said(fragment, since, timeout=40):
    """세션의 답(카드가 아닌 글)에 fragment가 들어 있는 첫 호출."""
    return wait(lambda e: e["method"] == "sendMessage" and delivered(e) and "reply_markup" not in e["body"] and fragment in e["body"].get("text", ""), timeout=timeout, since=since)


def card_with(pred, since, timeout=40):
    return wait(lambda e: is_card(e) and pred(e["body"]), timeout=timeout, since=since)


def message_id_of(entry):
    """기록 항목이 만든 메시지의 id. 가짜 서버는 받아들인 sendMessage마다 1씩 올려 매긴다."""
    return sum(1 for e in log()[: entry["n"] + 1] if e["method"] == "sendMessage" and delivered(e))


def wait_idle(limit=60):
    deadline = time.time() + limit
    while time.time() < deadline:
        if fields(command("/status", timeout=20)).get("상태") == "대기 중":
            return True
        time.sleep(1)
    return False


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


def bridge_log():
    return open(f"{HOME}/bridge.log").read()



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
    open(models, "w").write(e2e_images.set_models(content, MOCK_PORT))
    spawn([sys.executable, f"{ROOT}/bench/discord_ask_mock.py", str(MOCK_PORT), f"{HOME}/mock.jsonl"])
    spawn([f"{ROOT}/gjcn/target/release/fake-telegram", str(FAKE_PORT)])
    time.sleep(0.5)
    launch = f"env HOME={HOME} GJC_CODING_AGENT_DIR={HOME}/agent GJC_NOTIFY=off {GJC} --model mock/m"
    env = dict(os.environ, HOME=HOME, GJC_CODING_AGENT_DIR=f"{HOME}/agent", TELEGRAM_BOT_TOKEN="1:fake-token", TELEGRAM_USER_ID=str(USER),
               TELEGRAM_API_BASE=API, GJC_LAUNCH=launch, GJC_TMUX_SESSION=TMUX, GJC_BRIDGE_TRACE="1", GJC_PROGRESS_SECS="4")
    global bridge_env
    bridge_env = env
    start_bridge()


def start_bridge():
    """브리지를 띄운다. 로그는 이어 쓴다(다시 띄우는 시험이 있다)."""
    global bridge
    bridge = spawn([f"{ROOT}/gjcn/target/release/gjc-telegram", "--cwd", WORK, "--env", "/dev/null", *FEED], env=bridge_env, out=open(f"{HOME}/bridge.log", "a"))


def run():
    registered = wait(lambda e: e["method"] == "setMyCommands", timeout=15)
    check("시작: 명령 25개 등록", registered and len(registered["body"]["commands"]) == 25)

    s = mark(); write("아무도 없나요")
    check("세션 없음: 글에 안내", wait(lambda e: e["method"] == "sendMessage" and "연결된 세션이 없습니다" in e["body"].get("text", ""), timeout=10, since=s))
    check("세션 없음: /status", title(command("/status")) == "세션 없음")
    body = command("/help")
    check("/help: 명령 안내", title(body) == "gjc" and "/status" in text_of(body) and "/resume" in text_of(body), text_of(body)[:120])
    s = mark(); write("/status", user=999); time.sleep(3)
    check("다른 사용자의 글은 무시", mark() == s and "허용하지 않은 사용자 999" in bridge_log(), str(log()[s:])[:200])

    body = command("/new")
    found = re.search(r"<code>([0-9a-f-]{36})</code>", text_of(body))
    first = found.group(1) if found else ""
    check("/new: 새 세션에 연결", "연결했습니다" in text_of(body) and first, text_of(body))
    time.sleep(1.5)

    body = command("/status")
    f = fields(body)
    check("/status: 모델·상태·세션", f.get("모델") == "<code>mock/m</code>" and f.get("상태") == "대기 중" and first in text_of(body), str(f))

    s = mark(); write("안녕")
    answer = said("받은 글: 안녕", s)
    check("글 → 세션 → 답(HTML 서식)", answer and answer["body"].get("parse_mode") == "HTML")

    body = command("/model nope/x")
    check("/model: 없는 모델은 원본 오류 문구", "Model nope/x was not found." in text_of(body), text_of(body))
    body = command("/model mock/m")
    check("/model: 바꾸기", title(body) == "모델을 바꿨습니다" and "<code>mock/m</code>" in text_of(body), text_of(body))
    s = mark(); body = command("/model")
    picks = [b["callback_data"] for b in buttons(body)]
    check("/model: 현재 모델과 고르는 버튼", title(body) == "모델" and "지금 <code>mock/m</code>" in text_of(body) and picks and all(p.startswith(("model:", "modelgroup:")) for p in picks), f"{text_of(body)[:120]} {picks[:5]}")
    check("/model: 쓸 수 있는 모델만", sorted({p.split(":", 1)[1].split("/")[0] for p in picks}) == ["mock"], str(picks[:8]))
    menu_id = message_id_of(wait(is_card, since=s))
    took, body = press("model:mock/m", menu_id)
    check("/model: 버튼으로 고르면 그 메시지가 바뀜", took is not None and took < 3 and title(body) == "모델을 바꿨습니다" and buttons(body) == [], text_of(body))

    body = command("/effort high")
    check("/effort: 바꾸기", title(body) == "추론 강도를 바꿨습니다", text_of(body))
    s = mark(); body = command("/effort")
    levels = [b["callback_data"] for b in buttons(body)]
    check("/effort: 현재 강도와 버튼", title(body) == "추론 강도" and levels and all(v.startswith("effort:") for v in levels), f"{text_of(body)[:120]} {levels}")
    effort_card = message_id_of(wait(is_card, since=s))
    took, body = press(levels[0] if levels else "effort:off", effort_card)
    check("/effort: 버튼으로 바꿈", took is not None and title(body) == "추론 강도를 바꿨습니다", text_of(body))
    body = command("/skills")
    check("/skills: 목록", title(body).startswith("스킬"), text_of(body)[:200])
    check("/retry: 다시 시도할 턴 없음", title(command("/retry")) == "다시 시도할 턴이 없습니다")
    check("/stop: 진행 중인 작업 없음", "진행 중인 작업이 없습니다." in text_of(command("/stop")))

    # 질문: 버튼으로 답하기
    s = mark(); write("질문 해 줘")
    ask = card_with(lambda b: title(b) == "질문" and buttons(b), s)
    labels = [b["text"] for b in buttons((ask or {}).get("body"))]
    check("질문: 카드와 버튼", labels == ["1. 빠르게", "2. 안전하게", "3. Other (type your own)"], str(labels))
    if ask:
        ask_id = message_id_of(ask)
        choices = buttons(ask["body"])
        s2 = mark(); took, body = press(choices[1]["callback_data"], ask_id)
        check("질문: 버튼 답 → 메시지 닫힘", took is not None and took < 3 and "답: 안전하게" in text_of(body) and buttons(body) == [], text_of(body))
        check("질문: 답이 도구 결과로 들어감", said("User selected: 안전하게", s2))
        took, body = press(choices[0]["callback_data"], ask_id)
        check("질문: 닫힌 질문의 버튼", "이미 닫힌 질문입니다." in text_of(body), text_of(body))

    # 질문: 글로 답하기(Other → 직접 입력)
    s = mark(); write("질문 해 줘")
    ask = card_with(lambda b: title(b) == "질문" and buttons(b), s)
    if ask:
        s2 = mark(); write("9")
        check("질문: 범위 밖 번호는 안내", wait(lambda e: e["method"] == "sendMessage" and "1~3 사이 번호로 답해 주세요." in e["body"].get("text", ""), timeout=10, since=s2))
        s3 = mark(); write("3")
        editor = card_with(lambda b: "답을 글로 써 주세요." in text_of(b), s3)
        check("질문: Other를 고르면 입력형 질문으로 바뀜", editor and buttons(editor["body"]) == [])
        s4 = mark(); write("직접 쓴 답")
        check("질문: 글 답이 도구 결과로 들어감", said("User provided custom input: 직접 쓴 답", s4))
        edits = [e for e in log()[s:] if e["method"] == "editMessageText"]
        check("질문: 지난 질문 메시지의 버튼을 뗌", len(edits) >= 2 and all(buttons(e["body"]) == [] for e in edits), str(len(edits)))
    else:
        check("질문: 두 번째 질문 표시", False)

    # 세션이 작업 중일 때(도구가 15초 도는 턴): 명령에 바로 답하고, 순서 줄을 막는 제어는 보내지 않는다.
    s = mark(); write("실행: sleep 15"); time.sleep(4)
    took, body = timed_command("/status")
    check("작업 중: /status가 3초 안에 응답", took < 3 and fields(body).get("상태") == "작업 중", f"{took:.1f}초 {fields(body)}")
    took, body = timed_command("/model mock/m")
    check("작업 중: /model은 턴이 끝난 뒤로 미룸", took < 3 and "이 턴이 끝나면 <code>mock/m</code>로 바꿉니다" in text_of(body), f"{took:.1f}초 {text_of(body)}")
    took, body = timed_command("/retry")
    check("작업 중: /retry는 거절", took < 3 and "세션이 작업 중입니다" in text_of(body), f"{took:.1f}초 {text_of(body)}")
    took, body = timed_command("/compact")
    check("작업 중: /compact는 거절", took < 3 and "세션이 작업 중입니다" in text_of(body), f"{took:.1f}초 {text_of(body)}")
    took, body = timed_command("/effort off")
    check("작업 중: /effort는 바로 바뀜", took < 3 and title(body) == "추론 강도를 바꿨습니다", f"{took:.1f}초 {text_of(body)}")
    s2 = mark(); took, body = timed_command("/stop")
    check("작업 중: /stop으로 멈춤", took < 3 and "멈췄습니다." in text_of(body), f"{took:.1f}초 {text_of(body)}")
    changed = card_with(lambda b: title(b) == "모델을 바꿨습니다", s2, 30)
    check("작업 중: 턴이 끝나면 미뤄 둔 모델로 바꾸고 알림", changed and "<code>mock/m</code>" in text_of(changed["body"]))
    check("작업 중: 멈춘 뒤 대기 상태", wait_idle(40))

    # 작업 중에 쓴 글은 진행 중인 턴에 넣는다(turn.steer).
    s = mark(); write("실행: sleep 15"); time.sleep(4)
    write("중간에 한마디")
    check("작업 중: 글이 진행 중인 턴에 들어가 답이 옴", said("받은 글: 중간에 한마디", s, 40) and "진행 중인 턴에 넣음" in bridge_log())
    check("작업 중: 끝난 뒤 대기 상태", wait_idle(60))

    # 속도 제한(429): 긴 답의 첫 통이 5초 동안 거절되는 동안에도 버튼 누름에 3초 안에 답하고(본 루프가 살아 있다), 답은 빠짐없이 순서대로 간다.
    s = mark(); body = command("/effort")
    card_id = message_id_of(wait(is_card, since=s))
    s = mark(); http("POST", "/_fail", {"count": 1, "code": 429, "description": "Too Many Requests: retry after 5", "retry_after": 5}); write("긴글")
    refused = wait(lambda e: e.get("status") == 429, since=s, timeout=40)
    took, body = press("effort:off", card_id)
    check("속도 제한: 대기 중에도 버튼 누름에 3초 안에 답함", refused and took is not None and took < 3, f"{took}")
    parts = []
    deadline = time.time() + 30
    while time.time() < deadline and sum(len(p) for p in parts) < 4800:
        parts = [e["body"]["text"] for e in log()[s:] if e["method"] == "sendMessage" and delivered(e) and "reply_markup" not in e["body"]]
        time.sleep(0.3)
    check("속도 제한: 거절된 통을 다시 보내 답이 빠짐없이 감", len(parts) == 2 and sum(len(p) for p in parts) >= 4800 and refused and parts[0] == refused["body"]["text"], f"{[len(p) for p in parts]}")
    check("속도 제한: 미뤄진 버튼 결과도 반영", title(body) == "추론 강도를 바꿨습니다", text_of(body))
    check("속도 제한: 끝난 뒤 대기 상태", wait_idle(40))

    # 텔레그램이 서식(HTML)을 거절하면 글자 그대로 다시 보낸다.
    s = mark(); http("POST", "/_fail", {"count": 1, "code": 400, "description": "Bad Request: can't parse entities"}); write("서식 시험")
    plain = wait(lambda e: e["method"] == "sendMessage" and delivered(e) and "받은 글: 서식 시험" in e["body"].get("text", ""), timeout=40, since=s)
    rejected = [e for e in log()[s:] if e.get("status") == 400]
    check("서식 거절: 글자 그대로 다시 보냄", plain and "parse_mode" not in plain["body"] and len(rejected) == 1 and rejected[0]["body"].get("parse_mode") == "HTML", str(plain)[:200])
    check("서식 거절: 끝난 뒤 대기 상태", wait_idle(40))

    # 터미널(다른 클라이언트)에서 시작한 턴은 대화 창으로 보내지 않는다
    s = mark()
    subprocess.run([f"{ROOT}/gjcn/target/release/examples/control", WORK, "turn.prompt", json.dumps({"text": "터미널에서 온 글"})], stdout=subprocess.DEVNULL)
    time.sleep(5)
    leaked = [e for e in log()[s:] if e["method"] == "sendMessage"]
    check("터미널 턴은 대화 창에 보내지 않음", not leaked and "터미널 턴, 보내지 않음" in bridge_log(), str(leaked)[:200])

    # 다른 연결이 시작한 턴은 호스트가 멈춤을 허용하지 않는다. 멈췄다고 하지 않는다.
    subprocess.run([f"{ROOT}/gjcn/target/release/examples/control", WORK, "turn.prompt", json.dumps({"text": "실행: sleep 10"})], stdout=subprocess.DEVNULL)
    time.sleep(4)
    took, body = timed_command("/stop")
    check("터미널 턴: /stop은 멈출 수 없다고 알림", took < 3 and "이 창에서 시작한 작업이 아니어서" in text_of(body), f"{took:.1f}초 {text_of(body)}")
    check("터미널 턴: 끝난 뒤 대기 상태", wait_idle(60))

    # 16 KiB(턴 결과 조회의 한도)를 넘는 답도 끝까지 간다.
    s = mark(); write("아주긴글")
    tail = said("599번째 줄입니다", s, 60)
    whole = "".join(e["body"]["text"] for e in log()[s:] if e["method"] == "sendMessage" and delivered(e) and "reply_markup" not in e["body"])
    check("아주 긴 답: 잘리지 않고 끝까지 감", tail and whole.count("번째 줄입니다") == 600, f"{whole.count('번째 줄입니다')}줄")
    check("아주 긴 답: 끝난 뒤 대기 상태", wait_idle(40))

    # 프로바이더가 거절한 턴은 그 오류 문구를 알린다.
    s = mark(); write("오류내기")
    failed = said("오류:", s, 60)
    check("실패한 턴: 프로바이더의 오류 문구를 알림", failed and "모의 프로바이더가 거절했습니다" in failed["body"]["text"], str(failed)[:300])
    check("실패한 턴: 끝난 뒤 대기 상태", wait_idle(60))

    # 실패한 턴을 /retry로 다시 돌리면 그 답이 온다.
    s = mark(); write("한번실패 글")
    check("/retry: 먼저 실패를 알림", said("오류:", s, 60) and wait_idle(60))
    s = mark(); body = command("/retry")
    retried = said("받은 글: 한번실패 글", s, 60)
    check("/retry: 다시 돌린 턴의 답이 옴", retried, f"{text_of(body)} / {str(retried)[:200]}")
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

    s = mark(); body = command("/clear")
    go = [b["callback_data"] for b in buttons(body)]
    check("/clear: 확인 버튼", go == [f"clear:{first}", "cancel"], str(go))
    clear_card = message_id_of(wait(is_card, since=s))
    took, body = press("cancel", clear_card)
    check("/clear: 취소", title(body) == "취소했습니다" and buttons(body) == [], text_of(body))
    s = mark(); command("/clear")
    took, body = press(f"clear:{first}", message_id_of(wait(is_card, since=s)))
    check("/clear: 비우기", title(body) == "대화를 비웠습니다", text_of(body))

    body = command("/compact")
    check("/compact: 결과", title(body) in ("요약했습니다", "요약"), text_of(body))

    s = mark(); body = command("/resume")
    rows = buttons(body)
    check("/resume: 목록과 고르는 버튼", any(b["callback_data"] == f"resume:{first}" and "지금 연결됨" in b["text"] for b in rows), str(rows)[:300])
    resume_card = message_id_of(wait(is_card, since=s))

    # 허락 받기를 켠 채 떠나면 그 세션의 명령이 답할 사람 없이 1분 뒤 취소된다. 옮길 때 끈다.
    command("/approve on")
    body = command("/new")
    found = re.search(r"<code>([0-9a-f-]{36})</code>", text_of(body))
    second = found.group(1) if found else ""
    check("/new: 두 번째 세션", second and second != first, text_of(body))
    check("/new: 떠나는 세션에 켜 둔 허락 받기를 끔", "떠난 세션의 허락 받기를 껐습니다" in text_of(body), text_of(body))
    time.sleep(1.5)
    s = mark(); write("둘째에게")
    check("두 번째 세션이 답함", said("받은 글: 둘째에게", s))

    took, body = press(f"resume:{first}", resume_card)
    check("/resume: 실행 중인 세션으로 옮김", "연결했습니다" in text_of(body) and first in text_of(body), text_of(body))
    time.sleep(1.5)
    s = mark(); write("첫째에게")
    check("옮긴 세션이 답함", said("받은 글: 첫째에게", s))
    check("돌아온 세션: 허락 받기가 꺼져 있음", title(command("/approve")) == "허락 받기: 꺼짐")
    s = mark(); write("실행: echo 옮긴뒤 > moved.txt")
    check("돌아온 세션: 묻지 않고 명령이 돎", said("도구 결과를 받았습니다", s, 30) and os.path.exists(f"{WORK}/moved.txt"))
    check("돌아온 세션: 그 뒤 대기 상태", wait_idle(40))

    pid = endpoint_pid(first)
    s = mark(); body = command("/exit")
    go = [b["callback_data"] for b in buttons(body)]
    check("/exit: 확인 버튼", go == [f"exit:{first}", "cancel"], str(go))
    took, body = press(f"exit:{first}", message_id_of(wait(is_card, since=s)))
    check("/exit: 세션 프로세스가 끝남", title(body) == "세션을 끝냈습니다" and pid and not alive(pid), f"{text_of(body)} pid={pid}")
    s = mark(); write("거기 있나요")
    check("/exit 뒤: 세션 없음 안내", wait(lambda e: e["method"] == "sendMessage" and "연결된 세션이 없습니다" in e["body"].get("text", ""), timeout=10, since=s))

    body = command(f"/resume {first}")
    check("/resume: 끝난 세션을 다시 띄워 연결", "연결했습니다" in text_of(body), text_of(body))
    time.sleep(1.5)
    s = mark(); write("이어서")
    check("이어 띄운 세션이 답함", said("받은 글: 이어서", s))
    body = command("/resume $(id)")
    check("/resume: 이상한 세션 id는 거절", "세션 id가 올바르지 않습니다" in text_of(body), text_of(body))

    took, body = press("~999", clear_card)
    check("기억에 없는 줄인 버튼 값은 만료 안내", title(body) == "만료된 버튼", text_of(body))
    folder_cases()


def main():
    setup()
    try:
        run()
    finally:
        # 브리지가 보낸 호출 전체를 남긴다(실제 텔레그램 본문 검증에 다시 쓴다).
        try:
            json.dump(log(), open(f"{HOME}/api-log.json", "w"), ensure_ascii=False)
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
