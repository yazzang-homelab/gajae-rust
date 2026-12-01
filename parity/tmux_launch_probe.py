#!/usr/bin/env python3
"""`--tmux` 시작 대조: 원본(.orig/gjc-0.20.0)·재구현(gjcn debug 복사본)을 시나리오마다 격리 HOME·전용 tmux 소켓에서 돌려 견준다.

실행: source gjcn/env.sh 뒤 반드시
  systemd-run --scope --quiet --collect --slice=gjcn-work.slice --unit=gjc-tmxprobe -- tmux-sandbox python3 parity/tmux_launch_probe.py …
(unit 이름이 gjc*.scope여야 원본·gjcn의 소유자 격리가 cgroup을 "안전"으로 보고 새 세션을 만든다. 맨 `gjcn-run`만 쓰면 cgroup_ownership_unproven으로 실패한다.)
사용:  tmux_launch_probe.py compare <시나리오>…|all
       tmux_launch_probe.py stability <시나리오>…|all   (원본을 두 번 돌려 흔들림을 가른다)
안전: 사용자 기본 tmux 서버를 건드리지 않는다. 자식 환경에서 TMUX를 비우고 TMUX_TMPDIR=/tmp/tmx-sock/<시나리오>로 서버 소켓을 격리한다
(tmux 기본 소켓은 $TMUX_TMPDIR/tmux-<uid>/default). 프로브가 직접 보내는 tmux 명령은 그 소켓을 -S로 고정하고,
소켓이 없으면 보내지 않는다(TMUX_TMPDIR 폴더가 없으면 tmux가 /tmp의 사용자 기본 서버로 넘어가기 때문). 끝나면 그 소켓에 kill-server만 보낸다. 운영 /root/.gjc는 쓰지 않는다(HOME=/tmp/tmx-h/<시나리오>).
대화형 시작은 pty(작은 창)에 붙여 돌리고 일정 시간 뒤 pty를 닫는다. 모델은 호출하지 않는다(세션 안 gjc는 모의 모델이 없어도 시작만 한다).
비교 항목: 종료 코드, stdout/stderr(정규화), 만들어진 세션 이름·창·옵션·환경(GJC_*)·창 시작 명령, .gjc 아래 파일 목록.
결과: parity/out/tmux/<이름>-{orig,gjcn,compare}.txt
"""
import difflib, fcntl, json, os, pty, re, select, shutil, signal, struct, subprocess, sys, termios, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN_SRC = f"{ROOT}/gjcn/target/debug/gjcn"
OUT_DIR = os.environ.get("TMX_OUT", "/tmp/tmx-out")
BASE = "/tmp/tmx-h"
SOCK = "/tmp/tmx-sock"
GJCN = f"{BASE}-bin/gjcn"
SEED = "/tmp/tbfollow/agent"
TMUX = shutil.which("tmux")
SETTLE = float(os.environ.get("TMX_SETTLE", "6"))


def sh(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


class Ctx:
    def __init__(self, name, tag):
        self.name = name
        self.home = f"{BASE}/{name}"
        self.sock = f"{SOCK}/{name}"
        self.repo = f"{self.home}/repo"
        self.agent = f"{self.home}/agent"

    def env(self, extra=None, inside_tmux=False):
        e = {"PATH": os.environ["PATH"], "HOME": self.home, "GJC_CODING_AGENT_DIR": self.agent, "GJC_NOTIFY": "off", "CI": "1",
             "TERM": "xterm-256color", "TMUX_TMPDIR": self.sock, "LANG": "C.UTF-8"}
        e.update(extra or {})
        return e

    def tmux(self, *args):
        """이 시나리오의 전용 서버에만 보낸다.

        TMUX_TMPDIR만 주면 안 된다: tmux는 TMUX_TMPDIR 폴더가 없으면 조용히 /tmp로 넘어가
        사용자 기본 서버(/tmp/tmux-<uid>/default)에 붙는다. reset()의 첫 kill-server가 그 길로
        사용자 tmux 전체를 죽였다(2026-11-21 16:38, 11-23 15:04). 그래서 소켓을 -S로 고정하고,
        소켓이 없으면 tmux를 부르지 않는다."""
        path = f"{self.sock}/tmux-{os.getuid()}/default"
        if not os.path.exists(path):
            return subprocess.CompletedProcess([TMUX, *args], 1, "", "no server\n")
        return sh([TMUX, "-S", path, *args], env={"PATH": os.environ["PATH"], "HOME": self.home})

    def kill_server(self):
        self.tmux("kill-server")


def kill_home_procs(ctx):
    """이 시나리오 홈(HOME=<고유 경로>)을 환경에 가진 프로세스만 끝낸다. 서버를 죽여도 남은 원본 gjc가 다음 실행의 새 홈에 파일을 쓰는 것을 막는다."""
    needle = f"HOME={ctx.home}\0".encode()
    for pid in os.listdir("/proc"):
        if not pid.isdigit() or int(pid) == os.getpid():
            continue
        try:
            if needle in open(f"/proc/{pid}/environ", "rb").read():
                os.kill(int(pid), signal.SIGKILL)
        except OSError:
            pass


def reset(ctx):
    ctx.kill_server()
    kill_home_procs(ctx)
    shutil.rmtree(ctx.home, ignore_errors=True)
    shutil.rmtree(ctx.sock, ignore_errors=True)
    os.makedirs(ctx.sock, mode=0o700)
    os.makedirs(ctx.repo)
    shutil.copytree(SEED, ctx.agent, symlinks=True)
    os.makedirs(f"{ctx.home}/.gjc", exist_ok=True)
    os.symlink("/root/.gjc/natives", f"{ctx.home}/.gjc/natives")
    g = {"GIT_AUTHOR_NAME": "n", "GIT_AUTHOR_EMAIL": "n@e", "GIT_COMMITTER_NAME": "n", "GIT_COMMITTER_EMAIL": "n@e", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null", "PATH": os.environ["PATH"]}
    sh(["git", "init", "-q", "-b", "main", "."], cwd=ctx.repo, env=g)
    open(f"{ctx.repo}/a.txt", "w").write("hi\n")
    open(f"{ctx.repo}/.gitignore", "w").write(".worktrees/\n.gjc/\n")
    sh(["git", "add", "-A"], cwd=ctx.repo, env=g)
    sh(["git", "commit", "-qm", "c"], cwd=ctx.repo, env=g)


def run_process(argv, env, cwd, tty, settle, stdin_data=None):
    """argv를 돌려 (종료 코드|None, stdout, stderr)를 돌려준다. tty면 stdin·stdout을 pty로, stderr는 파이프로 둔다."""
    if not tty:
        p = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, text=True, input=stdin_data or "", timeout=60)
        return p.returncode, p.stdout, p.stderr
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    def child():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    p = subprocess.Popen(argv, env=env, cwd=cwd, stdin=slave, stdout=slave, stderr=subprocess.PIPE, preexec_fn=child, close_fds=True)
    os.close(slave)
    out = b""
    end = time.time() + settle
    while time.time() < end and p.poll() is None:
        r, _, _ = select.select([master], [], [], 0.2)
        if r:
            try:
                out += os.read(master, 65536)
            except OSError:
                break
    return p, master, out


def finish_tty(p, master, out):
    code = p.poll()
    return code, out


SC = {}


def sc(name, args, tty=True, env=None, inside_tmux=False, after=None, setup=None, settle=None, direct=False):
    """direct=True: tmux로 다시 띄우지 않고 이 프로세스에서 TUI가 도는 시나리오. 종료 코드(원본은 SIGHUP 129)·세션 파일은 TUI 쪽 차이라 견주지 않고 'TUI가 떠 있었는가'만 본다."""
    SC[name] = dict(args=args, tty=tty, env=env or {}, inside_tmux=inside_tmux, after=after, setup=setup, settle=settle, direct=direct)


# ───────────── 시나리오 ─────────────
sc("version", ["--version", "--tmux"], tty=True)
sc("print_nontty", ["-p", "hi", "--tmux"], tty=False)
sc("nontty", ["--tmux"], tty=False)
sc("list_models", ["--list-models", "--tmux"], tty=True)
sc("policy_direct", ["--tmux"], tty=True, env={"GJC_LAUNCH_POLICY": "direct"}, direct=True)
sc("no_tmux_env", ["--tmux"], tty=True, env={"GJC_NO_TMUX": "1"}, direct=True)
sc("new_session", ["--tmux"], tty=True)
sc("named_session", ["--tmux"], tty=True, env={"GJC_TMUX_SESSION": "probe-named"})
sc("profile_off", ["--tmux"], tty=True, env={"GJC_TMUX_PROFILE": "0"})
sc("inside_tmux", ["--tmux"], tty=True, env={"TMUX": "/nonexistent/sock,1,0"}, direct=True)
sc("already_launched", ["--tmux"], tty=True, env={"GJC_TMUX_LAUNCHED": "1"}, direct=True)
sc("no_tmux_binary", ["--tmux"], tty=True, env={"PATH": "/nonexistent"})
sc("worktree", ["-w", "--tmux"], tty=True)
sc("worktree_branch", ["-w", "feat-x", "--tmux"], tty=True)
sc("reuse_continue", ["--tmux", "--continue"], tty=True, env={"GJC_TMUX_SESSION": "probe-reuse"}, after="again")
sc("reuse_again", ["--tmux"], tty=True, after="again")
sc("bad_mode", ["--tmux", "--mode", "xml"], tty=True)
sc("signing_key", ["--tmux"], tty=True, env={"GJC_COORDINATOR_SESSION_SIGNING_KEY": "k"})

ID_RE = [(re.compile(r"gajae([_-])code(?:\1([a-z0-9-]+?))?\1[0-9a-z]{6,8}\1[0-9a-z]{6,8}(?![0-9a-z])"),
          lambda m: f"gajae{m[1]}code" + (f"{m[1]}{m[2]}" if m[2] else "") + f"{m[1]}<TS>{m[1]}<RAND>"),
         (re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"), "<UUID>"),
         (re.compile(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07|\x1b[()][A-Z0-9]|\x1b[=>]"), ""),
         (re.compile(r"\$\d+"), "$N"), (re.compile(r"\b\d{9,}\b"), "<TS>"), (re.compile(r"\b\d{6,}\b"), "<PID>")]


def norm(text, ctx, exe):
    t = text.replace(ctx.home, "<H>").replace(exe, "<EXE>").replace(f"{BASE}-bin/gjcn", "<EXE>").replace(ORIG, "<EXE>").replace("\r", "")
    t = t.replace(ctx.sock, "<SOCK>")
    for rx, rep in ID_RE:
        t = rx.sub(rep, t)
    return "\n".join(l.rstrip() for l in t.split("\n") if l.strip())


def snapshot(ctx):
    """전용 서버의 상태를 글로 모은다(서버가 없으면 비어 있음)."""
    o = []
    fmt = "#{session_name}|windows=#{session_windows}|attached=#{session_attached}"
    o.append("sessions: " + ctx.tmux("list-sessions", "-F", fmt).stdout.strip())
    o.append("windows: " + ctx.tmux("list-windows", "-a", "-F", "#{session_name}:#{window_name}").stdout.strip())
    o.append("start: " + ctx.tmux("list-panes", "-a", "-F", "#{session_name} #{pane_start_command}").stdout.strip())
    names = ctx.tmux("list-sessions", "-F", "#{session_name}").stdout.split()
    for n in names:
        opts = ctx.tmux("show-options", "-t", f"={n}:").stdout
        o.append(f"options[{n}]:\n" + "\n".join(sorted(l for l in opts.split("\n") if l.startswith("@gjc") or l.startswith("mouse") or l.startswith("set-clip"))))
    return "\n".join(o)


def files(ctx):
    out = []
    for root in (f"{ctx.repo}/.gjc", f"{ctx.home}/.gjc"):
        for dp, dn, fn in os.walk(root):
            dn[:] = [d for d in dn if d not in ("natives", "logs")]  # logs: 원본만 쓰는 일반 로그(tmux와 무관)
            for f in fn:
                out.append(os.path.relpath(os.path.join(dp, f), ctx.home))
    return "\n".join(sorted(out))


def run_one(name, which):
    s = SC[name]
    ctx = Ctx(name, which)
    reset(ctx)
    exe = ORIG if which == "orig" else GJCN
    env = ctx.env(s["env"])
    os.makedirs(env["TMUX_TMPDIR"], mode=0o700, exist_ok=True)  # 자식 실행 전에 반드시 있어야 tmux가 /tmp 기본 서버로 새지 않는다
    if s["inside_tmux"]:
        env["TMUX"] = "x"
    parts = []
    runs = 2 if s["after"] == "again" else 1
    for i in range(runs):
        argv = [exe, *s["args"]]
        if not s["tty"]:
            code, so, se = run_process(argv, env, ctx.repo, False, 0)
            parts.append(f"[run{i}] exit={code}\nstdout:\n{norm(so, ctx, exe)}\nstderr:\n{norm(se, ctx, exe)}")
        else:
            p, master, out = run_process(argv, env, ctx.repo, True, s["settle"] or SETTLE)
            code = p.poll()
            alive = code is None
            if alive:
                os.close(master)  # pty를 닫아 attach를 끊는다(세션은 남는다)
                try:
                    code = p.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    p.kill(); code = "timeout-killed"
            else:
                os.close(master)
            se = p.stderr.read().decode("utf-8", "replace")
            tail = norm(out.decode("utf-8", "replace"), ctx, exe)
            if s["direct"]:
                code = "tui-alive" if alive else f"exited-early-{code}"
            parts.append(f"[run{i}] exit={code}\ntty-out-has-output={bool(tail)}\nstderr:\n{norm(se, ctx, exe)}")
        time.sleep(1)
    parts.append("tmux:\n" + norm(snapshot(ctx), ctx, exe))
    if not s["direct"]:
        parts.append("files:\n" + norm(files(ctx), ctx, exe))
    ctx.kill_server()
    # 안쪽 gjc가 남았으면 이 시나리오 홈을 가진 것만 끝낸다.
    time.sleep(1)
    kill_home_procs(ctx)
    return "\n".join(parts) + "\n"


def prepare_bin():
    os.makedirs(os.path.dirname(GJCN), exist_ok=True)
    shutil.copy2(GJCN_SRC, GJCN)


def refuse_outside_sandbox():
    """샌드박스 밖이면(=사용자 기본 tmux 소켓이 보이면) 바로 거절한다. `gjcn-run tmux-sandbox`가 /tmp/tmux-<uid>를 빈 tmpfs로 가린다."""
    d = f"/tmp/tmux-{os.getuid()}"
    if os.path.exists(f"{d}/default"):
        sys.exit(f"거절: {d}/default(사용자 tmux 서버)가 보인다. `source gjcn/env.sh && gjcn-run tmux-sandbox {sys.argv[0]} …`로 실행하라.")


def main():
    refuse_outside_sandbox()
    if len(sys.argv) < 3 or sys.argv[1] not in ("compare", "stability"):
        sys.exit(__doc__)
    names = list(SC) if sys.argv[2] == "all" else sys.argv[2:]
    os.makedirs(OUT_DIR, exist_ok=True)
    prepare_bin()
    bad = 0
    for n in names:
        o1 = run_one(n, "orig")
        if sys.argv[1] == "stability":
            o2 = run_one(n, "orig")
            st = "STABLE" if o1 == o2 else "UNSTABLE"
            open(f"{OUT_DIR}/{n}-stab.txt", "w").write("".join(difflib.unified_diff(o1.splitlines(True), o2.splitlines(True), "orig0", "orig1")))
            print(f"{n}: {st}")
            continue
        g = run_one(n, "gjcn")
        open(f"{OUT_DIR}/{n}-orig.txt", "w").write(o1)
        open(f"{OUT_DIR}/{n}-gjcn.txt", "w").write(g)
        d = "".join(difflib.unified_diff(o1.splitlines(True), g.splitlines(True), "orig", "gjcn"))
        open(f"{OUT_DIR}/{n}-compare.txt", "w").write(d)
        print(f"{n}: {'SAME' if not d else 'DIFF'}")
        bad += bool(d)
    print(f"diff {bad}/{len(names)}")


if __name__ == "__main__":
    main()
