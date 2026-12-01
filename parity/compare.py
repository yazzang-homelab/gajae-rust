#!/usr/bin/env python3
"""capture.py 결과 두 벌(out/orig, out/gjcn)을 비교한다."""
import json
rd=lambda p: open(p,"rb").read()
a=json.load(open("out/orig/requests.json")); b=json.load(open("out/gjcn/requests.json"))
print("stdout same:", rd("out/orig/stdout.txt")==rd("out/gjcn/stdout.txt"), rd("out/orig/stdout.txt"))
print("exit:", rd("out/orig/exit.txt"), rd("out/gjcn/exit.txt"))
print("stderr orig:",rd("out/orig/stderr.txt")[:300]); print("stderr gjcn:",rd("out/gjcn/stderr.txt")[:300])
la,lb=a[-1]["body"],b[-1]["body"]
print("keys orig:",sorted(la.keys())); print("keys gjcn:",sorted(lb.keys()))
for k in set(la)|set(lb):
    if k not in("messages","tools") and la.get(k)!=lb.get(k): print("diff",k,la.get(k),lb.get(k))
print("hdr orig:",a[0]["headers"]); print("hdr gjcn:",b[0]["headers"])
ma,mb=la["messages"],lb["messages"]; print(len(ma),len(mb),[m["role"] for m in ma],[m["role"] for m in mb])
for i,(x,y) in enumerate(zip(ma,mb)):
    if x["role"]=="system": print(i,"system","same" if x==y else "DIFF"); continue
    if i==1: print(i,"reminder(시각 의존) 길이",len(str(x)),len(str(y))); continue
    if x!=y:
        print(i,x["role"],"DIFF"); print("  O:",json.dumps(x,ensure_ascii=False)[-700:]); print("  N:",json.dumps(y,ensure_ascii=False)[-700:])
    else: print(i,x["role"],"same")
ta={t["function"]["name"]:t for t in la["tools"]}; tb={t["function"]["name"]:t for t in lb["tools"]}
print("tools orig:",list(ta)); print("tools gjcn:",list(tb))
for n in tb:
    if n in ta: print(" tool",n,"same" if ta[n]==tb[n] else "DIFF desc_same=%s params_same=%s"%(ta[n]["function"]["description"]==tb[n]["function"]["description"], ta[n]["function"]["parameters"]==tb[n]["function"]["parameters"]))
