#!/usr/bin/env python3
"""`gjc contribute-pr` / `contribution-prep` 대조: 원본 0.20.0과 gjcn을 같은 격리 홈·작업 폴더 모양에서 돌려
stdout·stderr(첫 줄)·종료 코드와 산출물 파일(이름·내용)을 비교한다. 시각 폴더명·created_at은 <TS>로,
environment.md의 런타임 판 줄(`bun:`/`gjcn:`)은 <RUNTIME>으로 바꾼다(재구현에 Bun이 없다)."""
import json, os, re, shutil, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig/gjc-0.20.0")
RUST = os.path.join(ROOT, "gjcn/target/debug/gjcn")
SECRET = "sk-ant-api03-" + "a1B2c3D4e5F6g7H8i9J0" * 3

CASES = [
    ("help", ["contribute-pr", "--help"], None),
    ("help-alias", ["contribution-prep", "-h"], None),
    ("plain-nogit", ["contribute-pr"], None),
    ("alias-extra", ["contribution-prep", "extra", "--bogus=1", "--source-session-id", "abc"], None),
    ("relative-root", ["contribute-pr", "--artifact-root", "./out/../o2/"], None),
    ("abs-root", ["contribute-pr", "--artifact-root", "<HOME>/arts"], None),
    ("secret-root", ["contribute-pr", "--artifact-root", "<HOME>/" + SECRET], None),
    ("secret-session", ["contribute-pr", "--source-session-id", "token=" + SECRET], None),
    ("git-repo", ["contribute-pr"], "git"),
    ("git-repo-secret-diff", ["contribute-pr", "--source-session-id=s1"], "git-secret"),
]


def git(cwd, *args):
    subprocess.run(["git", "-c", "user.email=a@b.c", "-c", "user.name=t", *args], cwd=cwd, check=True, capture_output=True,
                   env={**os.environ, "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z"})


def setup(home, kind):
    w = f"{home}/w"
    os.makedirs(w)
    if kind:
        git(w, "init", "-q", "-b", "main")
        open(f"{w}/a.txt", "w").write("one\n")
        git(w, "add", ".")
        git(w, "commit", "-qm", "init")
        open(f"{w}/a.txt", "w").write("two\n" + (f"key = {SECRET}\nAuthorization: Bearer abcdefghijklmnopqrstuv\n" if kind == "git-secret" else ""))
        open(f"{w}/new file.md", "w").write("x\n")
    return w


def run(label, exe, args, kind):
    home = f"/tmp/cpr-probe-{label}"
    shutil.rmtree(home, ignore_errors=True)
    os.makedirs(f"{home}/agent")
    if label == "orig":
        os.makedirs(f"{home}/.gjc")
        os.symlink("/root/.gjc/natives", f"{home}/.gjc/natives")
    w = setup(home, kind)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GJC", "PI_"))}
    env.update(HOME=home, GJC_CODING_AGENT_DIR=f"{home}/agent", CI="1", GJC_NOTIFY="off", TERM="xterm-256color")
    args = [a.replace("<HOME>", home) for a in args]
    p = subprocess.run([exe, *args], env=env, cwd=w, capture_output=True, text=True, timeout=120)
    def norm(s):
        s = s.replace(home, "<HOME>").replace("gjcn", "gjc")
        s = re.sub(r"\d{4}-\d\d-\d\dT\d\d[-:]\d\d[-:]\d\d[-.]\d{3}Z", "<TS>", s)
        return re.sub(r"^(bun|gjc): .*$", "<RUNTIME>", s, flags=re.M)
    files = {}
    for base, _, names in os.walk(home):
        if "/.gjc/natives" in base or base.startswith(f"{home}/agent") or "/.git" in base:
            continue
        for n in names:
            path = os.path.join(base, n)
            if path.startswith(f"{w}/") and os.path.relpath(path, w) in ("a.txt", "new file.md"):
                continue
            files[norm(path)] = norm(open(path, errors="replace").read())
    err = "\n".join(norm(p.stderr).splitlines()[:2])
    return norm(p.stdout), err, p.returncode, files


def main():
    only = sys.argv[1:]
    cases = [c for c in CASES if not only or c[0] in only]
    same = 0
    for name, args, kind in cases:
        o = run("orig", ORIG, args, kind)
        r = run("rust", RUST, args, kind)
        ok = o == r
        same += ok
        print(f"{name}: {'일치' if ok else '다름'}")
        if not ok:
            for i, tag in enumerate(("stdout", "stderr", "code")):
                if o[i] != r[i]:
                    print(f"  {tag}\n    orig: {o[i]!r}\n    rust: {r[i]!r}")
            for k in sorted(set(o[3]) | set(r[3])):
                if o[3].get(k) != r[3].get(k):
                    print(f"  file {k}\n    orig: {o[3].get(k)!r}\n    rust: {r[3].get(k)!r}")
    print(f"합계 일치 {same}/{len(cases)}")


if __name__ == "__main__":
    main()
