#!/usr/bin/env python3
"""`-w/--worktree` 대조: 원본(.orig/gjc-0.20.0)·재구현(gjcn debug 복사본)을 /tmp 임시 git 저장소 시나리오마다 `-p --mode json` 모의 모델로 돌려 견준다.

사용:  worktree_probe.py compare <시나리오>…|all     (WT_PROBE_ORIG_ONLY=1 / WT_PROBE_GJCN_ONLY=1)
       worktree_probe.py stability <시나리오>…|all   (원본을 두 번 돌려 흔들림을 가른다. 같으면 비교에 쓸 수 있는 시나리오)
시나리오마다 격리 HOME·임시 저장소(`/tmp/wt-probe/<이름>`)를 새로 만들고, 같은 경로에서 원본→재구현 순으로 돈다(경로 정규화가 필요 없다).
비교 항목: 종료 코드, stderr(예외 첫 메시지만), stdout 사건 종류 순서와 세션 머리 cwd, `git worktree list`, 브랜치 목록, 시작 예약 폴더,
묶음 폴더 안, 세션 파일 목록과 머리 cwd. 결과: parity/out/worktree/<이름>-{orig,gjcn,compare}.txt. 운영 /root/.gjc는 건드리지 않는다.
모델은 bench/discord_ask_mock.py(모의)만 부르고 외부 API·원격 git은 쓰지 않는다.
"""
import difflib, glob, hashlib, json, os, re, shutil, signal, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = f"{ROOT}/.orig/gjc-0.20.0"
GJCN_SRC = f"{ROOT}/gjcn/target/debug/gjcn"
OUT_DIR = f"{ROOT}/parity/out/worktree"
BASE = os.environ.get("WT_PROBE_BASE", "/tmp/wt-probe")
GJCN = f"{BASE}-bin/gjcn"  # 다른 작업의 재빌드와 병렬 실행에 흔들리지 않게 BASE마다 debug 복사본을 둔다
PORT = int(os.environ.get("WT_PROBE_PORT", "18931"))
PY = sys.executable
MODELS = (
    f"providers:\n  mock:\n    baseUrl: http://127.0.0.1:{PORT}/v1\n    apiKey: sk-mock\n    api: openai-completions\n    auth: apiKey\n    models:\n"
    "    - id: m\n      name: mock\n      reasoning: false\n      input: [text]\n      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}\n      contextWindow: 200000\n      maxTokens: 8000\n"
)
GIT_ENV = {"GIT_AUTHOR_NAME": "n", "GIT_AUTHOR_EMAIL": "n@e", "GIT_COMMITTER_NAME": "n", "GIT_COMMITTER_EMAIL": "n@e",
           "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null"}


def git(cwd, *args, check=True):
    p = subprocess.run(["git", *args], cwd=cwd, env={**os.environ, **GIT_ENV}, capture_output=True, text=True)
    if check and p.returncode != 0:
        raise RuntimeError(f"git {args}: {p.stderr}")
    return p.stdout.strip()


def token(value):
    """원본 sanitizePathToken."""
    readable = re.sub(r"^-|-$", "", re.sub(r"-+", "-", re.sub(r"[^a-z0-9]+", "-", value.lower())))
    return f"{readable or 'default'}-{hashlib.sha256(value.encode()).hexdigest()[:8]}"


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


def commit(repo, name="a.txt", text="hi\n", msg="c"):
    write(f"{repo}/{name}", text)
    git(repo, "add", "-A")
    git(repo, "commit", "-qm", msg)
    return git(repo, "rev-parse", "HEAD")


def base_repo(ctx, ignore=True):
    repo = ctx["repo"]
    os.makedirs(repo)
    git(repo, "init", "-q", "-b", "main", ".")
    if ignore:
        write(f"{repo}/.gitignore", ".worktrees/\n")
    commit(repo)
    return repo


def wt_path(ctx, branch=None, name="repo"):
    """묶음 폴더 기본값 아래 worktree 경로(분리 시작이면 원본 브랜치 slug)."""
    return f"{ctx['repo']}/.worktrees/{token(branch if branch else 'main')}"


SC = {}


def sc(name, args, setup=base_repo, cwd_rel="", env=None, prompt="hi", repeat=1, after=None, model=True, known=(), **kw):
    """known: 이 시나리오에서 알려진 차이 항목(비교에서 가린다): reservations·stdout_header·tmux. 보고서에 따로 적는다."""
    SC[name] = dict(args=args, setup=setup, cwd_rel=cwd_rel, env=env or {}, prompt=prompt, repeat=repeat, after=after, model=model, known=set(known), kw=kw)


def no_repo(ctx):
    os.makedirs(ctx["repo"])


def no_ignore(ctx):
    base_repo(ctx, ignore=False)


def with_branch(ctx):
    repo = base_repo(ctx)
    git(repo, "branch", "feat")


def detached_source(ctx):
    repo = base_repo(ctx)
    git(repo, "checkout", "-q", "--detach")


def subfolder(ctx):
    repo = base_repo(ctx)
    write(f"{repo}/sub/deep/x.txt", "x\n")
    git(repo, "add", "-A"); git(repo, "commit", "-qm", "sub")


def dirty_main(ctx):
    repo = base_repo(ctx)
    write(f"{repo}/a.txt", "changed\n")
    write(f"{repo}/new.txt", "untracked\n")


def existing_detached_dirty(ctx):
    repo = base_repo(ctx)
    first = git(repo, "rev-parse", "HEAD")
    commit(repo, text="two\n", msg="two")
    path = wt_path(ctx)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "--detach", path, first)
    write(f"{path}/dirty.txt", "d\n")


def existing_detached_behind(ctx):
    repo = base_repo(ctx)
    first = git(repo, "rev-parse", "HEAD")
    commit(repo, text="two\n", msg="two")
    path = wt_path(ctx)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "--detach", path, first)


def existing_detached_diverged(ctx):
    repo = base_repo(ctx)
    path = wt_path(ctx)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "--detach", path, "HEAD")
    commit(path, name="side.txt", text="side\n", msg="side")
    commit(repo, text="two\n", msg="two")


def existing_named(ctx):
    repo = base_repo(ctx)
    path = wt_path(ctx, "feat")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "-b", "feat", path)
    write(f"{path}/dirty.txt", "d\n")


def mismatch_named(ctx):
    repo = base_repo(ctx)
    path = wt_path(ctx, "feat")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "-b", "other", path)


def mismatch_detached(ctx):
    repo = base_repo(ctx)
    path = wt_path(ctx)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "-b", "other", path)


def branch_in_use(ctx):
    repo = base_repo(ctx)
    git(repo, "worktree", "add", "-b", "feat", f"{ctx['out']}/elsewhere")


def stale_registration(ctx):
    repo = base_repo(ctx)
    path = wt_path(ctx, "feat")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    git(repo, "worktree", "add", "-b", "feat", path)
    shutil.rmtree(path)


def target_not_empty(ctx):
    base_repo(ctx)
    write(f"{wt_path(ctx, 'feat')}/foo.txt", "x\n")


def target_is_file(ctx):
    base_repo(ctx)
    write(wt_path(ctx, "feat"), "x\n")


def preseeded_gjc(ctx):
    base_repo(ctx)
    write(f"{wt_path(ctx, 'feat')}/.gjc/seed.txt", "seed\n")


def preseeded_gjc_tracked(ctx):
    repo = base_repo(ctx)
    commit(repo, name=".gjc/qa/t.txt", text="tracked\n", msg="gjc")
    write(f"{wt_path(ctx, 'feat')}/.gjc/seed.txt", "seed\n")


def preseeded_gjc_symlink(ctx):
    base_repo(ctx)
    os.makedirs(wt_path(ctx, "feat"))
    os.makedirs(f"{ctx['out']}/outside")
    os.symlink(f"{ctx['out']}/outside", f"{wt_path(ctx, 'feat')}/.gjc")


def stash_occupied(ctx):
    base_repo(ctx)
    write(f"{wt_path(ctx, 'feat')}/.gjc/seed.txt", "seed\n")
    os.makedirs(f"{ctx['repo']}/.worktrees/.gjc-pre-wt-{token('feat')}")


def locked_target(ctx):
    base_repo(ctx)
    write(f"{ctx['repo']}/.worktrees/.gjc-lock-{token('feat')}", "")


def bucket_file(ctx):
    base_repo(ctx)
    write(f"{ctx['repo']}/.worktrees", "file\n")


def bucket_dangling(ctx):
    base_repo(ctx)
    os.symlink(f"{ctx['out']}/nowhere", f"{ctx['repo']}/.worktrees")


def bucket_symlink_out(ctx):
    base_repo(ctx)
    os.makedirs(f"{ctx['out']}/realbucket")
    os.symlink(f"{ctx['out']}/realbucket", f"{ctx['repo']}/.worktrees")


def bucket_symlink_ok(ctx):
    base_repo(ctx)
    os.makedirs(f"{ctx['repo']}/real-wt")
    os.symlink("real-wt", f"{ctx['repo']}/.worktrees")


def linked_cwd(ctx):
    repo = base_repo(ctx)
    git(repo, "worktree", "add", "-b", "side", f"{ctx['out']}/side")


def reservation_live(ctx):
    base_repo(ctx)
    path = wt_path(ctx, "feat")
    digest = hashlib.sha256(os.path.realpath(path).encode()).hexdigest()
    lock = f"{ctx['home']}/agent/sdk/sessions/launch-worktree-reservations/{digest}.lock"
    os.makedirs(lock)
    write(f"{lock}/info", json.dumps({"version": 1, "worktreePath": os.path.realpath(path), "pid": 1, "processIncarnation": None, "timestamp": 1, "reservationId": "live"}, separators=(",", ":")))


def reservation_dead(ctx):
    base_repo(ctx)
    path = wt_path(ctx, "feat")
    digest = hashlib.sha256(os.path.realpath(path).encode()).hexdigest()
    lock = f"{ctx['home']}/agent/sdk/sessions/launch-worktree-reservations/{digest}.lock"
    os.makedirs(lock)
    write(f"{lock}/info", json.dumps({"version": 1, "worktreePath": os.path.realpath(path), "pid": 2147483000, "processIncarnation": None, "timestamp": 1, "reservationId": "dead"}, separators=(",", ":")))


def node_modules_source(ctx):
    repo = base_repo(ctx)
    write(f"{repo}/node_modules/pkg/index.js", "x\n")
    write(f"{repo}/.gitignore", ".worktrees/\nnode_modules/\n")
    git(repo, "add", "-A"); git(repo, "commit", "-qm", "ign")


def workspace_nolock(ctx):
    repo = base_repo(ctx)
    commit(repo, name="package.json", text='{"name":"w","workspaces":["a"]}\n', msg="pkg")


def workspace_badmanager(ctx):
    repo = base_repo(ctx)
    commit(repo, name="package.json", text='{"name":"w","workspaces":["a"],"packageManager":"yarn@1.0.0"}\n', msg="pkg")


def workspace_ambiguous(ctx):
    repo = base_repo(ctx)
    write(f"{repo}/package.json", '{"name":"w","workspaces":["a"]}\n')
    write(f"{repo}/bun.lock", "")
    write(f"{repo}/pnpm-lock.yaml", "")
    git(repo, "add", "-A"); git(repo, "commit", "-qm", "pkg")


def continue_after(ctx, run):
    """첫 실행이 만든 worktree 세션을 저장소 루트에서 `-c`로 이어 간다."""
    return run(["-c"], cwd=ctx["repo"], env={})


def session_file(ctx):
    return sorted(glob.glob(f"{ctx['home']}/agent/sessions/**/*.jsonl", recursive=True))[0]


def resume_after(ctx, run):
    """저장소 루트에서 worktree 세션 파일을 `-r <경로>`로 이어 간다(세션 cwd 복원)."""
    return run(["-r", session_file(ctx)], cwd=ctx["repo"], env={})


def resume_removed_after(ctx, run):
    """worktree를 지운 뒤 같은 세션을 이어 간다(세션 cwd가 없어졌다)."""
    git(ctx["repo"], "worktree", "remove", "--force", wt_path(ctx, "feat"))
    return run(["-r", session_file(ctx)], cwd=ctx["repo"], env={})


# 인자 형태
sc("bare", ["-w"], prompt="hi")
sc("bare-long", ["--worktree"], prompt="hi")
sc("named", ["-w", "feat"])
sc("named-long", ["--worktree", "feat"])
sc("named-eq", ["--worktree=feat"])
sc("named-short-eq", ["-w=feat"])
sc("named-glued", ["-wfeat"])
sc("empty-eq", ["--worktree="])
sc("empty-short-eq", ["-w="])
sc("space-name", ["-w", "has space"], prompt="x")
sc("flag-after", ["-w", "--no-title"], prompt="hi")
sc("dashdash", ["-w", "--", "hello"], prompt="x")
sc("last-wins", ["-w", "a", "-w", "b"])
sc("slash-name", ["-w", "feature/login"])
sc("upper-name", ["-w", "Feat_X"])
sc("invalid-name-eq", ["-w=bad..name"])
sc("invalid-name-lock", ["-w=bad.lock"])
sc("invalid-name-glued", ["-w@{"])
sc("option-name", ["-w", "-q"], prompt="x")
sc("with-prompt-first", ["hi", "-w"], prompt="there")
# 저장소 판별
sc("not-repo", ["-w", "feat"], setup=no_repo)
sc("not-repo-bare", ["-w"], setup=no_repo)
sc("no-ignore", ["-w", "feat"], setup=no_ignore)
sc("subfolder", ["-w", "feat"], setup=subfolder, cwd_rel="sub/deep")
sc("subfolder-bare", ["-w"], setup=subfolder, cwd_rel="sub")
sc("dirty-main", ["-w", "feat"], setup=dirty_main)
sc("detached-source", ["-w"], setup=detached_source)
sc("detached-source-named", ["-w", "feat"], setup=detached_source)
sc("linked-cwd", ["-w", "feat"], setup=linked_cwd, cwd_rel="../side")
# 만들기·재사용·충돌
sc("existing-branch", ["-w", "feat"], setup=with_branch)
sc("reuse-named", ["-w", "feat"], repeat=2)
sc("reuse-bare", ["-w"], repeat=2)
sc("reuse-dirty-named", ["-w", "feat"], setup=existing_named)
sc("reuse-detached-dirty", ["-w"], setup=existing_detached_dirty)
sc("reuse-detached-behind", ["-w"], setup=existing_detached_behind)
sc("reuse-detached-diverged", ["-w"], setup=existing_detached_diverged)
sc("mismatch-named", ["-w", "feat"], setup=mismatch_named)
sc("mismatch-detached", ["-w"], setup=mismatch_detached)
sc("branch-in-use", ["-w", "feat"], setup=branch_in_use)
sc("stale-registration", ["-w", "feat"], setup=stale_registration)
sc("target-not-empty", ["-w", "feat"], setup=target_not_empty)
sc("target-is-file", ["-w", "feat"], setup=target_is_file)
sc("preseeded-gjc", ["-w", "feat"], setup=preseeded_gjc)
sc("preseeded-gjc-tracked", ["-w", "feat"], setup=preseeded_gjc_tracked)
sc("preseeded-gjc-symlink", ["-w", "feat"], setup=preseeded_gjc_symlink)
sc("stash-occupied", ["-w", "feat"], setup=stash_occupied)
sc("locked-target", ["-w", "feat"], setup=locked_target)
# 묶음 폴더
sc("bucket-file", ["-w", "feat"], setup=bucket_file)
sc("bucket-dangling", ["-w", "feat"], setup=bucket_dangling)
sc("bucket-symlink-out", ["-w", "feat"], setup=bucket_symlink_out)
sc("bucket-symlink-ok", ["-w", "feat"], setup=bucket_symlink_ok)
sc("bucket-env-abs", ["-w", "feat"], env={"GJC_WORKTREE_DIR": "{out}/wtbucket"})
sc("bucket-env-rel", ["-w", "feat"], env={"GJC_WORKTREE_DIR": "sibling-{repo}"})
sc("bucket-env-sibling", ["-w", "feat"], env={"GJC_WORKTREE_DIR": "{repo}.worktrees"})
sc("bucket-env-home", ["-w", "feat"], env={"GJC_WORKTREE_DIR": "~/wtb/{repo}"})
sc("bucket-env-blank", ["-w", "feat"], env={"GJC_WORKTREE_DIR": "  "})
# 예약
sc("reservation-live", ["-w", "feat"], setup=reservation_live)
sc("reservation-dead", ["-w", "feat"], setup=reservation_dead)
# 의존성
sc("node-modules-link", ["-w", "feat"], setup=node_modules_source)
sc("workspace-nolock", ["-w", "feat"], setup=workspace_nolock)
sc("workspace-badmanager", ["-w", "feat"], setup=workspace_badmanager)
sc("workspace-ambiguous", ["-w", "feat"], setup=workspace_ambiguous)
# 다른 플래그와
sc("list-models", ["-w", "feat", "--list-models"], model=False, known=("reservations",))
sc("tmux", ["-w", "feat", "--tmux"], known=("tmux",))
sc("mode-host", ["-w", "feat", "--mode", "host"], model=False, known=("host_extension",), timeout=8)
sc("no-session", ["-w", "feat", "--no-session"], known=("reservations", "stdout_header"))
sc("session-dir", ["-w", "feat", "--session-dir", "{out}/sess"])
sc("continue-from-root", ["-w", "feat"], repeat=1, after=continue_after)
sc("resume-from-root", ["-w", "feat"], after=resume_after)
sc("resume-removed", ["-w", "feat"], after=resume_removed_after, known=("resume_removed_cwd",))
sc("file-arg", ["-w", "feat", "@a.txt"], prompt="read")
sc("text-mode", ["-w", "feat"], prompt="hi", kw_mode="text")


def run_cmd(binary, ctx, args, cwd, env_extra, mode="json", model=True, prompt="hi", timeout=int(os.environ.get("WT_PROBE_TIMEOUT", "60"))):
    env = {"PATH": os.environ["PATH"], "HOME": ctx["home"], "GJC_CODING_AGENT_DIR": f"{ctx['home']}/agent", "GJC_NOTIFY": "off", "CI": "1", "TERM": "dumb"}
    env.update({k: v.replace("{out}", ctx["out"]).replace("{repo}", "repo") for k, v in env_extra.items()})
    extra = [a.replace("{out}", ctx["out"]) for a in args]
    if "--mode" in args or "--list-models" in args:
        argv = [binary] + extra
    else:
        # 프롬프트를 앞에 둔다: `-w` 바로 뒤의 유효한 ref 이름은 브랜치 이름으로 먹히기 때문이다.
        argv = [binary, "-p", "--mode", mode] + (["--model", "mock/m"] if model else []) + [prompt] + extra
    try:
        p = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired as e:
        return 124, (e.stdout or b"").decode("utf-8", "replace"), (e.stderr or b"").decode("utf-8", "replace") + "[시간 초과]"


UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
STAMP = re.compile(r"\d{4}-\d{2}-\d{2}T[\d:.\-]+Z?")
SHA = re.compile(r"\b[0-9a-f]{7,40}\b")


def norm(text, ctx):
    text = text.replace(ctx["out"], "<OUT>")
    text = re.sub(r"\bgjcn\b", "gjc", text)  # 실행 파일 이름(도움말)
    text = UUID.sub("<uuid>", text)
    text = STAMP.sub("<ts>", text)
    return text


def err_summary(stderr, ctx):
    """예외 메시지만 남긴다(스택·crash 경로 줄 제외, 원본이 되풀이하는 메시지 꼬리는 접는다)."""
    lines = norm(stderr, ctx).splitlines()
    kept = [l for l in lines if not l.startswith("    at ") and "crash recorded at" not in l]
    n = len(kept)
    for i, l in enumerate(kept):
        if l.startswith("[Uncaught Exception] Error: "):
            tail = kept[i + 1:]
            half = len(tail) // 2
            if len(tail) % 2 == 0 and half > 0 and tail[:half] == tail[half:]:
                kept = kept[:i + 1] + tail[:half]
                break
            if len(tail) > 1 and len(tail) % 2 == 1:
                pass
    return "\n".join(kept)


def out_summary(stdout, ctx):
    rows = []
    for line in stdout.splitlines():
        try:
            e = json.loads(line)
        except ValueError:
            rows.append("text: " + norm(line, ctx)[:200])
            continue
        if e.get("type") == "session":
            rows.append(f"session cwd={norm(str(e.get('cwd')), ctx)}")
        elif e.get("type") in ("message_end",):
            m = e.get("message", {})
            c = m.get("content")
            text = c if isinstance(c, str) else "".join(x.get("text", "") for x in c if isinstance(x, dict)) if isinstance(c, list) else ""
            rows.append(f"message_end role={m.get('role')} text={norm(text, ctx)[:60] if m.get('role') == 'user' else '…'}")
        else:
            rows.append(str(e.get("type")))
    return "\n".join(rows)


def tree(root, ctx, skip=()):
    out = []
    for dirpath, dirs, files in os.walk(root):
        dirs.sort()
        rel = os.path.relpath(dirpath, root)
        if rel == ".git" or rel.startswith(".git" + os.sep):
            dirs[:] = []
            continue
        for d in list(dirs):
            if os.path.islink(os.path.join(dirpath, d)):
                out.append(f"{os.path.normpath(os.path.join(rel, d))} -> {os.readlink(os.path.join(dirpath, d))}")
                dirs.remove(d)
        for f in sorted(files):
            p = os.path.join(dirpath, f)
            suffix = f" -> {os.readlink(p)}" if os.path.islink(p) else ""
            out.append(os.path.normpath(os.path.join(rel, f)) + suffix)
    return [norm(l, ctx) for l in out if not any(s in l for s in skip)]


def snapshot(ctx, label, known=()):
    repo = ctx["repo"]
    rows = [f"## {label}"]
    if os.path.isdir(f"{repo}/.git") or os.path.isfile(f"{repo}/.git"):
        wl = git(repo, "worktree", "list", check=False)
        rows += ["git worktree list:"] + ["  " + SHA.sub("<sha>", norm(l, ctx)) for l in wl.splitlines()]
        rows += ["branches:"] + ["  " + norm(l, ctx) for l in git(repo, "branch", "--list", check=False).splitlines()]
        rows += ["status:"] + ["  " + norm(l, ctx) for l in git(repo, "status", "--porcelain", check=False).splitlines()]
    res = f"{ctx['home']}/agent/sdk/sessions/launch-worktree-reservations"
    rows.append("reservations: " + ("(알려진 차이로 가림)" if "reservations" in known else ", ".join(sorted(os.path.basename(p) if "pending" not in p else "<pending>" for p in glob.glob(res + "/*"))) or "(없음)"))
    for bucket in sorted(set(glob.glob(f"{repo}/.worktrees") + glob.glob(f"{ctx['out']}/wtbucket") + glob.glob(f"{ctx['out']}/sibling-repo") + glob.glob(f"{ctx['out']}/repo.worktrees") + glob.glob(f"{ctx['home']}/wtb/repo"))):
        rows.append(f"bucket {norm(bucket, ctx)}:")
        for l in tree(bucket, ctx):
            if "/.git" in l or l.endswith("/.git"):
                continue
            rows.append("  " + l)
    seen = []
    try:
        for line in open(f"{ctx['out']}/requests.jsonl"):
            seen += re.findall(r"current working directory is '([^']*)'", line)
    except OSError:
        pass
    rows.append("model saw cwd: " + (", ".join(norm(c, ctx) for c in dict.fromkeys(seen)) or "(없음)"))
    sess = sorted(glob.glob(f"{ctx['home']}/agent/sessions/**/*.jsonl", recursive=True) + glob.glob(f"{ctx['out']}/sess/*.jsonl"))
    rows.append(f"session files: {len(sess)}")
    for f in sess:
        first = open(f).readline()
        try:
            cwd = json.loads(first).get("cwd")
        except ValueError:
            cwd = "?"
        rows.append(f"  {norm(os.path.relpath(f, ctx['out']), ctx)} header cwd={norm(str(cwd), ctx)}")
    return rows


def run_scenario(binary, name, label):
    spec = SC[name]
    out = f"{BASE}/{name}"
    shutil.rmtree(out, ignore_errors=True)
    ctx = {"out": out, "home": f"{out}/home", "repo": f"{out}/repo"}
    os.makedirs(f"{ctx['home']}/agent")
    os.makedirs(f"{ctx['home']}/.gjc")
    if not os.path.exists(f"{ctx['home']}/.gjc/natives"):
        os.symlink("/root/.gjc/natives", f"{ctx['home']}/.gjc/natives")
    write(f"{ctx['home']}/agent/models.yml", MODELS)
    spec["setup"](ctx)
    write(f"{out}/mock.log", "")
    mock = subprocess.Popen([PY, f"{ROOT}/bench/discord_ask_mock.py", str(PORT), f"{out}/mock.jsonl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=dict(os.environ, MOCK_REQUEST_DUMP=f"{out}/requests.jsonl"))
    time.sleep(0.6)
    rows = [f"# 시나리오 {name}"]
    try:
        cwd = os.path.normpath(os.path.join(ctx["repo"], spec["cwd_rel"]))
        mode = spec["kw"].get("kw_mode", "json")
        for i in range(spec["repeat"]):
            code, stdout, stderr = run_cmd(binary, ctx, spec["args"], cwd, spec["env"], mode=mode, model=spec["model"], prompt=spec["prompt"], timeout=spec["kw"].get("timeout", 60))
            rows += [f"## 실행 {i + 1}", f"exit: {code}", "stderr:", *["  " + l for l in err_summary(stderr, ctx).splitlines()], "stdout:", *["  " + l for l in (out_summary(stdout, ctx) if mode == "json" else norm(stdout, ctx)).splitlines() if not ("stdout_header" in spec["known"] and l.lstrip().startswith("session cwd="))]]
            rows += snapshot(ctx, f"실행 {i + 1} 뒤", spec["known"])
        if spec["after"]:
            def again(args, cwd, env):
                code, stdout, stderr = run_cmd(binary, ctx, args, cwd, env, mode=mode, model=spec["model"], prompt="again")
                rows.extend([f"## 이어 실행 {norm(str(args), ctx)}", f"exit: {code}", "stderr:", *["  " + l for l in err_summary(stderr, ctx).splitlines()], "stdout:", *["  " + l for l in out_summary(stdout, ctx).splitlines()]])
                rows.extend(snapshot(ctx, "이어 실행 뒤", spec["known"]))
            spec["after"](ctx, again)
    finally:
        time.sleep(0.3)
        mock.send_signal(signal.SIGTERM)
        mock.wait(timeout=10)
    return "\n".join(rows) + "\n"


def compare(names, orig_twice=False):
    os.makedirs(OUT_DIR, exist_ok=True)
    os.makedirs(os.path.dirname(GJCN), exist_ok=True)
    shutil.copy2(GJCN_SRC, GJCN)
    only_orig, only_gjcn = os.environ.get("WT_PROBE_ORIG_ONLY"), os.environ.get("WT_PROBE_GJCN_ONLY")
    bad = 0
    for name in names:
        texts = {}
        for label, binary, skip in (("orig", ORIG, only_gjcn), ("orig2", ORIG, only_gjcn or not orig_twice), ("gjcn", GJCN, only_orig or orig_twice)):
            if skip:
                continue
            texts[label] = run_scenario(binary, name, label)
            open(f"{OUT_DIR}/{name}-{label}.txt", "w").write(texts[label])
        a, b = texts.get("orig"), texts.get("orig2" if orig_twice else "gjcn")
        if a is None or b is None:
            continue
        diff = list(difflib.unified_diff(a.splitlines(), b.splitlines(), "orig", "orig2" if orig_twice else "gjcn", lineterm="", n=2))
        known = bool(SC[name]["known"]) and not orig_twice
        result = "\n".join(diff) + f"\n{'흔들림 있음' if orig_twice else ('알려진 차이 ' + ','.join(sorted(SC[name]['known'])) if known else '다름')}: {len(diff)}줄\n" if diff else ("원본 두 번 같음\n" if orig_twice else "같음\n")
        open(f"{OUT_DIR}/{name}-compare.txt", "w").write(result)
        print(f"== {name}: {result.splitlines()[-1]}")
        bad += bool(diff) and not known
    print(f"차이 있는 시나리오 {bad}/{len(names)}")


if __name__ == "__main__":
    if sys.argv[1:2] in (["compare"], ["stability"]):
        names = list(SC) if sys.argv[2:] == ["all"] else sys.argv[2:]
        compare(names, orig_twice=sys.argv[1] == "stability")
    else:
        sys.exit(__doc__)
