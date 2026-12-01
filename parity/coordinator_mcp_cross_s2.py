#!/usr/bin/env python3
"""S2a 교차: A가 쓴 상태를 B가 이어받는다(A·B는 환경 변수 orig/gjcn). 사용: A=orig B=gjcn python3 coordinator_mcp_cross_s2.py"""
import sys, json, os
sys.argv = ["x", "--tag", "cm2w"]
sys.path.insert(0, "/root/tmp/gjc-native/parity")
import coordinator_mcp_probe as P
first, second = os.environ["A"], os.environ["B"]   # 먼저 쓰는 쪽, 이어받는 쪽
ctx = P.setup(first, 0)
st=f"{ctx['home']}/coord-state/x"
ENV={"GJC_COORDINATOR_MCP_MUTATIONS":"all","GJC_SDK_BROKER_AUTOSTART":"0"}
def run(mode,calls):
    S=[P.call(i+1,P.tool(n),a) for i,(n,a) in enumerate(calls)]
    res,rc,err,took=P.run_stdio(mode,ctx,S,st,extra_env=ENV)
    return [P.normalize(r[1],ctx)[60:700] for r in res], rc, err[:300]
W=lambda k,s: ("report_status",{"status":s,"summary":"s"+k,"idempotency_key":k,"allow_mutation":True,"evidence_paths":["{WORK}/inner.txt"]})
a=run(first,[W("a1","ok"),W("a2","ok"),("watch_events",{"timeout_ms":0})])
for x in a[0]: print(x)
# 이어받는 쪽: 같은 키 재생, 새 키, 감시
b=run(second,[W("a1","ok"),("report_status",{"status":"zz","idempotency_key":"a1","allow_mutation":True}),W("b1","ok"),("watch_events",{"after_seq":1,"timeout_ms":0})])
print("--- second"); 
for x in b[0]: print(x)
print(b[1],b[2])
# 끊긴 꼬리를 만든 뒤 첫 쪽이 이어 쓴다
import glob
j=glob.glob(f"{st}/v1/*/projections/events/event-journal.jsonl")[0]
open(j,"ab").write(b'{"schema_version":1,"seq":4,"id":"torn')
c=run(first,[W("c1","ok"),("watch_events",{"timeout_ms":0})])
print("--- torn then first")
for x in c[0]: print(x)
print(open(j,"rb").read().count(b"\n"), open(j,"rb").read().endswith(b"\n"))
