#!/usr/bin/env python3
"""기능표 각 기능의 oh-my-pi 계보를 판정해 features.csv의 `lineage` 열을 채운다.

입력: appclone/recon/omp-lineage.csv(`omp_lineage.py` 결과). 기능마다 gjc 0.20.0의 주요 소스 경로(M)를 정해
겹친 줄 비율 share=Σomp줄/Σgjc줄, kept=Σomp줄/Σomp파일줄을 낸다.
  omp: share ≥ 0.5 / omp+gjc: share ≥ 0.15 또는 kept ≥ 0.5 / gjc: 그 밖.
쓰기: 각 줄 끝에 `,값`을 덧붙이거나(열이 없을 때) 마지막 칸을 바꾼다. 다른 칸의 원문 바이트는 그대로 둔다.
사용: python3 -B parity/omp_feature_lineage.py [--write]
"""
import csv, io, sys
P='packages/'; CA=P+'coding-agent/src/'; AI=P+'ai/src/'; AG=P+'agent/src/'
M={
1:[AI+'types.ts',CA+'session/messages.ts'],2:[AI+'stream.ts',AI+'utils/event-stream.ts'],3:[AG+'agent-loop.ts',AG+'agent.ts'],
4:[AG+'agent-loop.ts',AG+'tool-dispatch-identity.ts'],5:[AG+'agent-loop.ts'],6:[AG+'agent-loop.ts',CA+'session/yield-queue.ts'],
7:[CA+'session/terminal-abort.ts',AG+'agent-loop.ts'],8:[AG+'agent-loop.ts'],9:[AG+'agent-loop.ts'],10:[AG+'agent-loop.ts'],11:[AG+'agent-loop.ts'],
12:[AG+'compaction',AG+'compaction.ts',CA+'session/volatile-context-pruning.ts'],13:[CA+'session/fallback-chain-controller.ts',AG+'attempt-scope.ts'],
14:[AI+'providers/anthropic.ts'],15:[AI+'providers/anthropic.ts'],16:[AI+'providers/openai-completions.ts'],17:[AI+'providers/openai-completions.ts'],
18:[AI+'providers/openai-responses.ts',AI+'providers/openai-responses-shared.ts'],19:[AI+'providers/openai-responses-shared.ts'],20:[AI+'utils/event-stream.ts',AI+'utils/sse-debug.ts'],
21:[AI+'providers/transform-messages.ts'],22:[AI+'rate-limit-utils.ts',AI+'utils/retry.ts',AI+'utils/retry-after.ts',AI+'utils/retry-budget.ts'],23:[AI+'utils/overflow.ts'],24:[AI+'utils/idle-iterator.ts'],25:[AI+'model-pricing.ts',AI+'models.ts'],
26:[AI+'providers/amazon-bedrock.ts',AI+'providers/azure-openai-responses.ts',AI+'providers/google',AI+'providers/ollama.ts',AI+'providers/cursor',AI+'providers/devin-acp.ts',AI+'providers/kiro',AI+'providers/openai-codex'],
27:[AI+'utils/oauth',CA+'session/auth-storage.ts',AI+'auth-storage.ts'],28:[CA+'runtime-api-key.ts',CA+'config/model-auth.ts',CA+'config/resolve-config-value.ts'],
29:[AI+'auth-broker',AI+'auth-gateway',CA+'session/account-inventory.ts'],30:[CA+'session/session-manager.ts',CA+'session/session-storage.ts'],
31:[CA+'session/session-manager.ts',CA+'session/history-storage.ts'],32:[AG+'compaction',CA+'session/session-manager.ts'],33:[CA+'config/settings.ts',CA+'config/settings-schema.ts'],
34:[CA+'config/model-registry.ts',CA+'config/model-resolver.ts',CA+'config/models-config-schema.ts'],35:[AI+'model-cache.ts',CA+'config/model-discovery-manager.ts',AI+'provider-models'],
36:[CA+'system-prompt.ts',CA+'prompts'],37:[CA+'discovery'],38:[CA+'extensibility',CA+'skills'],39:[CA+'tools/read.ts',CA+'tools/read-internals.ts'],
40:[CA+'tools/archive-reader.ts',CA+'tools/sqlite-reader.ts',CA+'tools/fetch.ts'],41:[CA+'tools/bash.ts'],42:[CA+'tools/bash-interactive.ts',CA+'tools/job.ts','crates/brush-core-vendored','crates/pi-shell'],
43:[CA+'edit','crates/pi-edit'],44:[CA+'tools/write.ts'],45:[CA+'tools/find.ts'],46:[CA+'tools/search.ts'],47:[CA+'tools/todo-write.ts'],48:[CA+'task',CA+'tools/subagent.ts'],
49:[CA+'lsp',CA+'tools/ast-grep.ts',CA+'tools/browser.ts',CA+'web',CA+'tools/eval.ts',CA+'tools/ask.ts'],50:[CA+'runtime-mcp'],51:[CA+'cli/args.ts',CA+'cli/root-flags.ts'],
52:[CA+'main.ts',CA+'cli-main.ts'],53:[CA+'modes/print-mode.ts'],54:[CA+'modes/print-mode.ts'],55:[CA+'cli/fast-help.ts',CA+'cli/public-command-help.ts'],56:[CA+'cli/list-models.ts'],
57:[CA+'cli/file-processor.ts',CA+'cli/initial-message.ts'],58:[CA+'cli/',CA+'commands'],59:[P+'tui/src',CA+'modes/interactive-mode.ts',CA+'modes/components',CA+'modes/controllers'],
60:[CA+'slash-commands'],61:[CA+'modes/acp'],62:[CA+'sdk'],63:['crates/gjc-sdk'],64:[CA+'coordinator-mcp',CA+'coordinator',CA+'daemon'],65:[CA+'gjc-runtime'],66:[CA+'gjc-runtime'],67:[CA+'gjc-runtime'],
68:[CA+'gjc-runtime'],69:[CA+'skill-state',CA+'deep-interview',CA+'autoresearch',CA+'workflow'],70:[CA+'cli/notify-cli.ts'],71:[CA+'cli/worktree-cli.ts',CA+'modes/tmux-scroll.ts'],72:[P+'stats/src'],
73:[CA+'session/session-transcript-header.ts',CA+'runtime'],
}
L=list(csv.DictReader(open('appclone/recon/omp-lineage.csv')))
F=list(csv.reader(open('appclone/features.csv')))
out={}
for i,pre in M.items():
    rs=[r for r in L if r['gjc_path'].endswith(('.ts','.rs')) and '.test.' not in r['gjc_path'] and any(r['gjc_path']==p or r['gjc_path'].startswith(p.rstrip('/')+('/' if not p.endswith(('.ts','.rs')) else '')) for p in pre)]
    n=sum(int(r['lines']) for r in rs); o=sum(int(r['omp_lines']) for r in rs)
    def ompn(r):
        k=float(r[r['origin']+'_kept']) if r['origin'] else 0
        return int(r['omp_lines'])/k if k else 0
    on=sum(ompn(r) for r in rs)
    s=o/n if n else -1; kp=o/on if on else 0
    lin='omp' if s>=0.5 else 'omp+gjc' if (s>=0.15 or kp>=0.5) else 'gjc'
    out[i]=(lin,round(s,3),round(kp,3),n,len(rs))
    print(i,F[i][0][:28],len(rs),n,f'{s:.2f}',f'{kp:.2f}',lin)

if "--write" in sys.argv:
    path = 'appclone/features.csv'
    raw = open(path, encoding='utf-8').read().split('\n')
    assert raw[-1] == ''
    lines = raw[:-1]
    has = lines[0].endswith(',lineage')
    new = []
    for i, line in enumerate(lines):
        val = 'lineage' if i == 0 else out[i][0]
        if has:
            line = line.rsplit(',', 1)[0]
        new.append(line + ',' + val)
    text = '\n'.join(new) + '\n'
    rows = list(csv.reader(io.StringIO(text)))
    assert set(len(r) for r in rows) == {7}, set(len(r) for r in rows)
    old = list(csv.reader(io.StringIO('\n'.join(lines) + '\n')))
    assert all(r[:6] == o[:6] for r, o in zip(rows, old))
    open(path, 'w', encoding='utf-8').write(text)
    print('written', len(rows))
