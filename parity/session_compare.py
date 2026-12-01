import json,glob,sys
root=sys.argv[1]
R={};T={}
for who in ('orig','gjcn'):
    f=glob.glob(f'{root}/{who}/agent/sessions/**/*.jsonl',recursive=True)[0]
    rows=[json.loads(l) for l in open(f,encoding='utf-8') if l.strip()]
    R[who]=[r['message'] for r in rows if r.get('type')=='message' and r['message']['role']=='assistant']
    T[who]=[r['message'] for r in rows if r.get('type')=='message' and r['message']['role']=='toolResult']
n=0
for i,(a,b) in enumerate(zip(R['orig'],R['gjcn'])):
    for k in sorted(set(a)|set(b)):
        if k in ('timestamp','duration','ttft','promptPrefix'): continue
        if a.get(k)!=b.get(k):
            n+=1
            if n<=6: print(i,k,json.dumps(a.get(k),ensure_ascii=False)[:400],'|',json.dumps(b.get(k),ensure_ascii=False)[:400])
print('assistant 메시지 다른 필드 수', n, '/', len(R['orig']), len(R['gjcn']))
c=d=0
for a,b in zip(T['orig'],T['gjcn']):
    c+= a['content']!=b['content']; d+= a.get('details')!=b.get('details')
print('toolResult content 다름',c,'details 다름',d,'/',len(T['orig']))
