"""모델 관리자 캐시(`models.db`) 대조 프로브: 원본(gjc-0.20.0)과 gjcn이 같은 입력에서 같은 `model_cache` 행을 쓰고,
서로가 쓴 행을 읽는지 본다. 격리 HOME(`/tmp/mc-probe-*`)에서만 돌린다. 운영 /root/.gjc 는 건드리지 않는다.

사용: python3 -B parity/models_cache_probe.py <gjcn 실행 파일> [출력 디렉터리(기본 parity/out/models-cache)]
외부 호출: models.dev GET, api.anthropic.com·api.openai.com·api.groq.com·api.mistral.ai 의 /models (가짜 키 `x`, 401).
결과: 행별 비교표(stdout)와 `<출력>/rows-*.json`.
"""
import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ORIG = os.path.join(ROOT, ".orig", "gjc-0.20.0")
GJCN = sys.argv[1]
OUT = sys.argv[2] if len(sys.argv) > 2 else os.path.join(ROOT, "parity", "out", "models-cache")
BASE_ENV = {"PATH": os.environ["PATH"], "CI": "1", "TERM": "dumb", "GJC_NOTIFY": "off"}
KEYS = {"ANTHROPIC_API_KEY": "x", "OPENAI_API_KEY": "x", "GROQ_API_KEY": "x", "MISTRAL_API_KEY": "x"}
CLOUD = ("anthropic", "openai", "groq", "mistral")


def home(name):
    h = f"/tmp/mc-probe-{name}"
    shutil.rmtree(h, ignore_errors=True)
    os.makedirs(f"{h}/agent")
    return h


def run(exe, h):
    env = dict(BASE_ENV, HOME=h, GJC_CODING_AGENT_DIR=f"{h}/agent", **KEYS)
    p = subprocess.run([exe, "--list-models"], env=env, capture_output=True, text=True, timeout=120)
    return p.returncode, p.stdout


def rows(h):
    con = sqlite3.connect(f"{h}/agent/models.db")
    out = {}
    for r in con.execute(
        "SELECT provider_id,version,updated_at,authoritative,static_fingerprint,dynamic_model_ids,dynamic_model_provenance,discovery_user_agent,models FROM model_cache"
    ):
        pid, ver, upd, auth, fp, ids, prov, ua, models = r
        out[pid] = {
            "version": ver,
            "updated_at": upd,
            "authoritative": auth,
            "static_fingerprint": fp,
            "dynamic_model_ids": ids,
            "provenance": prov if prov and not prov.startswith("gajae:non-cacheable") else ("non-cacheable" if prov else prov),
            "user_agent": ua,
            "models_len": len(models),
            "models_sha": hashlib.sha256(models.encode()).hexdigest()[:16],
            "models": models,
        }
    con.close()
    return out


def compare(a, b, label):
    print(f"== {label}")
    ok = True
    for pid in CLOUD:
        ra, rb = a.get(pid), b.get(pid)
        if ra is None or rb is None:
            print(f"  {pid}: 행 없음 원본={ra is not None} gjcn={rb is not None}")
            ok = False
            continue
        diff = [k for k in ra if k not in ("updated_at", "models") and ra[k] != rb[k]]
        same_models = ra["models"] == rb["models"]
        print(f"  {pid}: 필드차이={diff or '없음'} models바이트동일={same_models} (원본 {ra['models_len']} / gjcn {rb['models_len']})")
        ok &= not diff and same_models
    return ok


def main():
    os.makedirs(OUT, exist_ok=True)
    ho, hn = home("orig"), home("gjcn")
    run(ORIG, ho)
    run(GJCN, hn)
    ro, rn = rows(ho), rows(hn)
    json.dump({"orig": ro, "gjcn": rn}, open(f"{OUT}/rows-fresh.json", "w"), ensure_ascii=False, indent=1)
    ok = compare(ro, rn, "새 HOME: 원본 대 gjcn 행")
    print("  gjcn 전체 행:", sorted(rn), "/ 원본 전체 행:", sorted(ro))

    # 교차 읽기: 한쪽이 쓴 models.db 위에서 다른 쪽이 돌아도 행이 깨지지 않고 갱신된다(읽어야 낙관적 갱신이 맞는다).
    xo, xn = home("x-orig-then-gjcn"), home("x-gjcn-then-orig")
    shutil.copy(f"{ho}/agent/models.db", f"{xo}/agent/models.db")
    shutil.copy(f"{hn}/agent/models.db", f"{xn}/agent/models.db")
    before_o = rows(xo)
    run(GJCN, xo)
    after_o = rows(xo)
    before_n = rows(xn)
    run(ORIG, xn)
    after_n = rows(xn)
    for label, b, a in (("원본 행 위에서 gjcn 실행", before_o, after_o), ("gjcn 행 위에서 원본 실행", before_n, after_n)):
        print(f"== {label}")
        for pid in CLOUD:
            moved = a[pid]["updated_at"] > b[pid]["updated_at"]
            keep = all(a[pid][k] == b[pid][k] for k in ("version", "authoritative", "static_fingerprint", "dynamic_model_ids", "provenance"))
            print(f"  {pid}: 갱신됨={moved} 메타유지={keep} models동일={a[pid]['models'] == b[pid]['models']}")
            ok &= keep
    # 같은 시작 행에서 두 번째 실행 결과가 두 구현에서 같은가(원본→원본 대 원본→gjcn, gjcn→gjcn 대 gjcn→원본).
    oo, nn = home("x-orig-then-orig"), home("x-gjcn-then-gjcn")
    shutil.copy(f"{ho}/agent/models.db", f"{oo}/agent/models.db")
    shutil.copy(f"{hn}/agent/models.db", f"{nn}/agent/models.db")
    run(ORIG, oo)
    run(GJCN, nn)
    after_oo, after_nn = rows(oo), rows(nn)
    for label, x, y in (("원본 행 위에서: 원본 재실행 대 gjcn 실행", after_oo, after_o), ("gjcn 행 위에서: gjcn 재실행 대 원본 실행", after_nn, after_n)):
        print(f"== {label}")
        for pid in CLOUD:
            same = x[pid]["models"] == y[pid]["models"]
            meta = all(x[pid][k] == y[pid][k] for k in ("version", "authoritative", "static_fingerprint", "dynamic_model_ids", "provenance"))
            print(f"  {pid}: models바이트동일={same} 메타동일={meta}")
            ok &= same and meta

    # 저장된 리터럴 API 키(agent.db): 출처 지문의 `stored-literal` 갈래가 두 구현에서 같은가.
    so, sn = home("stored-orig"), home("stored-gjcn")
    for h in (so, sn):
        con = sqlite3.connect(f"{h}/agent/agent.db")
        con.execute(
            "CREATE TABLE IF NOT EXISTS auth_credentials(id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT NOT NULL, credential_type TEXT NOT NULL, data TEXT NOT NULL, disabled_cause TEXT, identity_key TEXT, revision INTEGER NOT NULL DEFAULT 1, created_at INTEGER, updated_at INTEGER)"
        )
        con.execute("INSERT INTO auth_credentials(provider,credential_type,data,created_at,updated_at) VALUES('anthropic','api_key','{\"type\":\"api_key\",\"key\":\"sk-stored\"}',1700000000,1700000000)")
        con.commit()
        con.close()
    for exe, h in ((ORIG, so), (GJCN, sn)):
        env = dict(BASE_ENV, HOME=h, GJC_CODING_AGENT_DIR=f"{h}/agent")
        subprocess.run([exe, "--list-models"], env=env, capture_output=True, text=True, timeout=120)
    rso, rsn = rows(so), rows(sn)
    print("== 저장된 anthropic 키")
    for k in ("version", "authoritative", "static_fingerprint", "dynamic_model_ids", "provenance"):
        print(f"  {k}: 원본={rso['anthropic'][k]} gjcn={rsn['anthropic'][k]}")
    print("  provenance 문자열(원본/gjcn):", sqlite3.connect(f"{so}/agent/models.db").execute("select dynamic_model_provenance from model_cache where provider_id='anthropic'").fetchone()[0][:16], sqlite3.connect(f"{sn}/agent/models.db").execute("select dynamic_model_provenance from model_cache where provider_id='anthropic'").fetchone()[0][:16])
    ok &= all(rso["anthropic"][k] == rsn["anthropic"][k] for k in ("version", "authoritative", "static_fingerprint", "dynamic_model_ids", "provenance")) and rso["anthropic"]["models"] == rsn["anthropic"]["models"]
    json.dump({"orig_then_gjcn": after_o, "gjcn_then_orig": after_n}, open(f"{OUT}/rows-cross.json", "w"), ensure_ascii=False, indent=1)
    print("결과:", "일치" if ok else "차이 있음")
    sys.exit(0 if ok else 1)


main()
