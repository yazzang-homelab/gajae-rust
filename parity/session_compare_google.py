import json,glob,sys,re
root=sys.argv[1]
R={};T={}
for who in ('orig','gjcn'):
    f=glob.glob(f'{root}/{who}/agent/sessions/**/*.jsonl',recursive=True)[0]
    rows=[json.loads(l) for l in open(f,encoding='utf-8') if l.strip()]
    # 도구 호출 id의 시각(`<이름>_<ms>_<번호>`)은 실행마다 다르다.
    norm=lambda o: json.loads(re.sub(r'_\d{13}_(\d+)',r'_<ms>_\1',json.dumps(o)))
    R[who]=[norm(r['message']) for r in rows if r.get('type')=='message' and r['message']['role']=='assistant']
    T[who]=[norm(r['message']) for r in rows if r.get('type')=='message' and r['message']['role']=='toolResult']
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
