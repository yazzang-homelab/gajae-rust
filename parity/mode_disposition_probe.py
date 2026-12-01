"""모드 결정(launch-disposition.ts) 원본 대 재구현 대조: stdin(TTY·파이프·null)×인자×-p/--mode 조합의 종료 코드·출력·오류·요청 수.

실행: python3 -B parity/mode_disposition_probe.py (transform_switch_probe의 모의 서버·격리 환경을 빌려 쓴다)."""
import sys, os, pty, json, subprocess, threading; sys.argv=['x']; sys.path.insert(0,'parity'); import transform_switch_probe as t
from http.server import ThreadingHTTPServer
srv=ThreadingHTTPServer(('127.0.0.1',t.PORT),t.H); threading.Thread(target=srv.serve_forever,daemon=True).start()
def run(b, args, stdin):
    agent,work,env=t.fresh(); t.STATE.update(reply=t.comp_reply('답'),bodies=[])
    s=None
    if stdin=='tty':
        m,s=pty.openpty(); inp=s
    elif stdin=='null': inp=subprocess.DEVNULL
    else: inp=subprocess.PIPE
    p=subprocess.Popen([b]+args,stdin=inp,stdout=subprocess.PIPE,stderr=subprocess.PIPE,cwd=work,env=env)
    try:
        out,err=p.communicate(input=(stdin.encode() if stdin not in ('tty','null') else None),timeout=60)
    except subprocess.TimeoutExpired:
        p.kill(); out,err=p.communicate(); return ('hang',)
    o=out.decode(errors='replace')
    if '--mode' in args: o=[json.loads(l).get('type') for l in o.splitlines() if l.startswith('{')]
    return (p.returncode, o, err.decode(errors='replace')[-200:], len(t.STATE['bodies']))
S=[('pipe-prompt',['--model','comp/c'],'파이프 질문'),('null+arg',['--model','comp/c','인자 질문'],'null'),('pipe+arg',['--model','comp/c','인자'],'파이프'),
   ('tty-json',['--model','comp/c','--mode','json','질문'],'tty'),('tty-print',['--model','comp/c','-p','질문'],'tty'),('pipe-empty',['--model','comp/c'],''),
   ('null-noarg',['--model','comp/c'],'null'),('tty-p-noarg',['--model','comp/c','-p'],'tty'),('mode-text-pipe',['--model','comp/c','--mode','text'],'파이프만')]
for name,args,stdin in S:
    a=run(t.ORIG,args,stdin); b=run(t.RUST,args,stdin)
    print(name,'같음' if a==b else '다름'); 
    if a!=b: print('  O',a); print('  R',b)
srv.shutdown()
