"""read 도구 비파일 입력(SQLite·아카이브·URL·문서 변환) 대조(원본 대 gjcn).

`tool_details.py`의 실행·대조 기계(모의 Anthropic 서버, 격리 HOME/에이전트 디렉터리, 세션 JSONL의 도구 결과)를 그대로 쓰고
작업 폴더 픽스처와 호출 목록만 바꾼다. 픽스처는 이 스크립트가 만든다(sqlite3 CLI·python zipfile/tarfile).
URL 사례는 127.0.0.1 로컬 서버를 쓴다(원본은 localhost를 막으므로 막는 동작 자체를 견준다).

사용:
  python3 parity/read_ext_probe.py <출력 폴더> <바이너리>
  python3 parity/read_ext_probe.py --compare <원본 폴더> <재구현 폴더>
환경 변수: READ_EXT_KINDS=sqlite,archive,url,doc  이름이 맞는 종류만 돌린다(기본 전부).
격리: HOME·GJC_CODING_AGENT_DIR는 /tmp/gjc-parity-read-ext 아래다(운영 ~/.gjc 미사용).
"""
import os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
src = open(os.path.join(HERE, "tool_details.py"), encoding="utf-8").read()
src = src[: src.index('if sys.argv[1] == "--compare":')]
G = {"__name__": "tool_details_core", "__file__": os.path.join(HERE, "tool_details.py")}
exec(compile(src, "tool_details.py", "exec"), G)

G["PORT"] = 18774
G["D"] = "/tmp/gjc-parity-read-ext"
G["WORK"] = G["D"] + "/work"

import json, subprocess, io, zipfile, tarfile, gzip, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HTTP_PORT = 18775
KINDS = [k for k in os.environ.get("READ_EXT_KINDS", "sqlite,archive,url,doc").split(",") if k]


def sqlite_fixtures(w):
    def mk(name, sql):
        p = f"{w}/{name}"
        if os.path.exists(p):
            os.remove(p)
        subprocess.run(["sqlite3", p], input=sql.encode(), check=True)
    mk("t.db", """
CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, score REAL, data BLOB, note TEXT);
INSERT INTO users VALUES(1,'alice',1.5,x'0102','plain'),(2,'밥 bob',5.0,NULL,'tab	and
newline'),(3,NULL,0.1,zeroblob(2048),'it''s');
CREATE TABLE "Mixed Case"(a, b);
INSERT INTO "Mixed Case" VALUES(1,'x'),(2,'y');
CREATE TABLE comp(a INTEGER, b INTEGER, c TEXT, PRIMARY KEY(a,b));
INSERT INTO comp VALUES(1,2,'p'),(1,3,'q');
CREATE TABLE nr(k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
INSERT INTO nr VALUES('a','1');
CREATE TABLE plain(x, y);
INSERT INTO plain VALUES(10,'ten'),(20,'twenty');
CREATE TABLE empty_t(id INTEGER PRIMARY KEY, v TEXT);
CREATE TABLE wide(c1,c2,c3,c4,c5);
INSERT INTO wide VALUES('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','ccccccccccccccccccccccccccccccccccccccc','dddddddddddddddddddddddddddddddddd','eeeeeeeeeeeeeeeeeeeeeeeee');
CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT);
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<1500) INSERT INTO big SELECT i,'row'||i FROM c;
CREATE TABLE nums(k INTEGER PRIMARY KEY, big INTEGER, r REAL);
INSERT INTO nums VALUES(1,9007199254740993,1e100),(2,-5,0.30000000000000004),(3,123456789012,1e-7);
CREATE TABLE fk(id TEXT PRIMARY KEY, n REAL);
INSERT INTO fk VALUES('1','2.5'),('abc',1);
CREATE TABLE uniq(id INTEGER PRIMARY KEY, a TEXT);
CREATE VIEW vw AS SELECT * FROM users;
""")
    mk("empty.sqlite", "")
    open(f"{w}/notdb.db", "w").write("this is not a database\n")
    mk("many.sqlite3", "".join(f"CREATE TABLE t{i:03d}(x);" for i in range(520)))
    os.makedirs(f"{w}/sub/dir", exist_ok=True)
    mk("sub/dir/inner.db", "CREATE TABLE z(q); INSERT INTO z VALUES(1);")


def dbp(sel, **kw):
    return ("read", dict({"path": "t.db" + sel}, **kw))


def sqlite_calls():
    R = dbp
    q = lambda s: ("read", {"path": "t.db?q=" + s})
    return [
        R(""), ("read", {"path": "empty.sqlite"}), ("read", {"path": "many.sqlite3"}), ("read", {"path": "many.sqlite3", "truncation": "last"}),
        ("read", {"path": "many.sqlite3", "truncation": "both"}), ("read", {"path": "notdb.db"}), ("read", {"path": "inner.db"}),
        ("read", {"path": "sub/dir/inner.db:z"}), ("read", {"path": "nonexist.db"}),
        R(":users"), R(":plain"), R(":empty_t"), R(":wide"), R(":big"), R(":Mixed Case"), R(":nums"), R(":nope"), R(":vw"),
        R(":users:1"), R(":users:2"), R(":users:99"), R(":users:abc"), R(":users:-1"), R(":comp:1"), R(":nr:a"), R(":plain:1"), R(":plain:abc"), R(":plain:-0"),
        R(":fk:1"), R(":fk:abc"), R(":nums:1"), R(":nums:3"), R(":nums:9007199254740993"), R(":Mixed Case:1"), R(":big:1500"),
        R(":users?limit=2"), R(":users?limit=2&offset=1"), R(":users?offset=2"), R(":users?limit=0"), R(":users?limit=-3"), R(":users?limit=abc"), R(":users?limit=9999"), R(":users?limit=%202%20"),
        R(":users?offset=-1"), R(":users?offset=x"), R(":users?order=name"), R(":users?order=score:desc"), R(":users?order=score:down"), R(":users?order=nope"),
        R(":users?where=score%3E1"), R(":users?where=name%20IS%20NULL"), R(":users?where=id%3D1%3B"), R(":users?where=id%3D1%20--x"), R(":users?where=id%3D1%20LIMIT%201"),
        R(":users?where=name%3D%27a%3B%27"), R(":users?where=id%20IN%20(SELECT%20id%20FROM%20users)"), R(":users?where=id%3D%3F"), R(":users?where=zzz%3D1"),
        R(":users?where=name%20LIKE%20%27%25b%27&order=id:desc&limit=1"), R(":users?foo=1"), R(":users?limit=1&foo=1"), R(":big?limit=500&offset=1400"), R(":big?limit=20&offset=1490"),
        R(":big?limit=3&order=id%3Adesc"), R(":wide?limit=1"), R(":users:1?limit=1"), R("?limit=1"), R("::users"), R(":?limit=1"),
        q("SELECT%20*%20FROM%20users"), q("SELECT%20id,name%20FROM%20users%20WHERE%20id%3E1"), q("SELECT%201%20AS%20a,2%20AS%20a"), q("SELECT%20*%20FROM%20users%3B"),
        q("select%20count(*)%20as%20n%20from%20big"), q("SELECT%20*%20FROM%20big"), q("SELECT%20*%20FROM%20big%20LIMIT%203"), q("SELECT%20*%20FROM%20users%20WHERE%20id%3E99"),
        q("SELECT%20name%20FROM%20nope"), q("SELEC%201"), q("DELETE%20FROM%20users"), q("SELECT%201%3B%20SELECT%202"), q("SELECT%201%20--c"), q("SELECT%20%27a%3Bb%27"),
        q("SELECT%20%3F"), q("WITH%20x%20AS%20(SELECT%201)%20SELECT%20*%20FROM%20x"), q("SELECT%20%20%20"), q("SELECT%20x%27ff%27%20AS%20b,NULL%20AS%20n,1.0%20AS%20f"),
        q("SELECT%20name%20AS%20%22a%20very%20long%20column%20name%20that%20goes%20on%22%20FROM%20users"),
        ("read", {"path": "t.db?q=SELECT%201&limit=1"}), ("read", {"path": "t.db:users?q=SELECT%201"}),
        ("read", {"path": "t.db:users", "truncation": "last"}), ("read", {"path": "t.db", "truncation": "both"}),
        ("read", {"path": "T.DB"}), ("read", {"path": "t.db/users"}),
    ]


def make_archives(w):
    files = {"a.txt": "alpha\nbeta\ngamma\n", "dir/b.txt": "".join(f"b line {i}\n" for i in range(1, 401)), "dir/sub/c.md": "# c\n", "bin.dat": bytes(range(256)), "empty.txt": "", "한글.txt": "한글 내용\n",
             "wide.txt": "x" * 3000 + "\n"}
    def blob(v):
        return v if isinstance(v, bytes) else v.encode()
    with zipfile.ZipFile(f"{w}/t.zip", "w", zipfile.ZIP_DEFLATED) as z:
        for k, v in files.items():
            z.writestr(k, blob(v))
        z.writestr("emptydir/", b"")
    with zipfile.ZipFile(f"{w}/stored.zip", "w", zipfile.ZIP_STORED) as z:
        z.writestr("s.txt", b"stored\n")
    for name, mode in (("t.tar", "w"), ("t.tar.gz", "w:gz"), ("t.tgz", "w:gz")):
        with tarfile.open(f"{w}/{name}", mode) as t:
            for k, v in files.items():
                info = tarfile.TarInfo(k)
                data = blob(v)
                info.size = len(data)
                info.mtime = 0
                t.addfile(info, io.BytesIO(data))
            d = tarfile.TarInfo("emptydir")
            d.type = tarfile.DIRTYPE
            t.addfile(d)
    with zipfile.ZipFile(f"{w}/many.zip", "w") as z:
        for i in range(620):
            z.writestr(f"f{i:04d}.txt", f"x{i}\n")
    open(f"{w}/bad.zip", "wb").write(b"PK\x03\x04garbage not a zip")
    open(f"{w}/plain.txt", "w").write("p\n")


def archive_calls():
    r = lambda p, **kw: ("read", dict({"path": p}, **kw))
    out = []
    for a in ("t.zip", "t.tar", "t.tar.gz", "t.tgz"):
        out += [r(a), r(a + ":a.txt"), r(a + ":dir"), r(a + ":dir/"), r(a + ":dir/sub"), r(a + ":dir/b.txt"), r(a + ":dir/b.txt:5-8"), r(a + ":dir/b.txt:raw"), r(a + ":dir/b.txt:3-4,10-11"),
                r(a + ":dir/b.txt:900"), r(a + ":bin.dat"), r(a + ":empty.txt"), r(a + ":한글.txt"), r(a + ":nope.txt"), r(a + ":a.txt:2"), r(a + ":wide.txt"), r(a + ":dir:3"),
                r(a + ":dir/b.txt", truncation="last"), r(a + ":dir/b.txt", truncation="both"), r(a + ":bin.dat", truncation="last"), r(a + ":emptydir")]
    out += [r("stored.zip:s.txt"), r("many.zip"), r("many.zip", truncation="last"), r("many.zip:"), r("bad.zip"), r("bad.zip:x"), r("nope.zip"), r("t.zip:dir/b.txt:1-"), r("t.zip:dir/b.txt:+5"),
            r("t.zip:dir/b.txt:5+3"), r("t.zip:dir:1-2,5-6"), r("plain.txt:x.zip"), r("T.ZIP"), r("t.zip:./a.txt"), r("t.zip:/a.txt"), r("t.zip:a.txt/")]
    return out


def url_calls():
    base = f"http://127.0.0.1:{HTTP_PORT}"
    r = lambda p, **kw: ("read", dict({"path": p}, **kw))
    return [r(base + "/page.html"), r(base + "/page.html:raw"), r(base + "/data.json"), r(base + "/page.html:1-3"), r("http://localhost:1/x"), r("https://10.0.0.1/x"),
            r("http://[::1]/x"), r("http://user:pw@example.com/x"), r("http://foo.internal/x"), r("http://192.168.1.1/"), r("http://169.254.169.254/latest"),
            r("http://127.0.0.1:1/x:5"), r("https://example.com/:0"), r("https://example.com/:5-2"), r("https://example.com/:5+0")]


def doc_calls():
    r = lambda p, **kw: ("read", dict({"path": p}, **kw))
    return [r("d.docx"), r("d.docx:1-5"), r("d.docx:raw"), r("d.pptx"), r("d.xlsx"), r("d.xlsx:2-3"), r("d.epub"), r("d.rtf"), r("d.pdf"), r("n.ipynb"), r("n.ipynb:1-6"), r("n.ipynb:raw"),
            r("bad.docx"), r("empty.docx"), r("d.doc"), r("d.docx", truncation="last"), r("d.docx", truncation="both"), r("n.ipynb", truncation="last")]


def docs_fixtures(w):
    import docs_fixtures_impl as d  # parity/docs_fixtures_impl.py(문서 픽스처 생성)
    d.make(w)


def fixtures():
    w = G["WORK"]
    os.makedirs(w, exist_ok=True)
    if "sqlite" in KINDS:
        sqlite_fixtures(w)
    if "archive" in KINDS:
        make_archives(w)
    if "doc" in KINDS:
        sys.path.insert(0, HERE)
        docs_fixtures(w)
    if os.environ.get("RS_SETTINGS"):
        open(G["D"] + "/agent/config.yml", "w", encoding="utf-8").write(os.environ["RS_SETTINGS"])


PAGE = """<html><head><title>Hi</title><style>p{}</style></head><body><h1>Head 1</h1><p>para <b>bold</b> and <a href="/x">link</a></p><ul><li>one</li><li>two</li></ul>
<table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table><pre><code>code()
</code></pre><script>x()</script></body></html>"""


class Web(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        if self.path.startswith("/data.json"):
            body, ct = b'{"a":1,"b":[1,2]}', "application/json"
        else:
            body, ct = PAGE.encode(), "text/html; charset=utf-8"
        self.send_response(200); self.send_header("content-type", ct); self.send_header("content-length", str(len(body))); self.end_headers(); self.wfile.write(body)


G["fixtures"] = fixtures
CALLS = []
if "sqlite" in KINDS:
    CALLS += sqlite_calls()
if "archive" in KINDS:
    CALLS += archive_calls()
if "url" in KINDS:
    CALLS += url_calls()
if "doc" in KINDS:
    CALLS += doc_calls()
G["CALLS"] = CALLS

if __name__ == "__main__" or True:
    if sys.argv[1] == "--compare":
        G["compare"](sys.argv[2], sys.argv[3])
    else:
        if "url" in KINDS:
            srv = ThreadingHTTPServer(("127.0.0.1", HTTP_PORT), Web)
            threading.Thread(target=srv.serve_forever, daemon=True).start()
        G["run"](sys.argv[1], os.path.abspath(sys.argv[2]))
