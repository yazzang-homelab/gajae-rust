#!/bin/sh
# 코딩 에이전트 UI 층(theme·status-line·components)을 bun으로 돌리기 위한 참조 작업대 확장.
# setup_ref.sh로 만든 /tmp/tuiref 위에 coding-agent·ai·agent 소스 복사본과 의존 패키지(bun 캐시) 링크를 더한다.
# 기존 /tmp/tuiref 내용은 지우지 않는다(다른 구역 생성기와 공유).
set -e
REF=/tmp/tuiref
UP=/root/tmp/gjc-native/upstream/packages
C=$HOME/.bun/install/cache
[ -d "$REF/tui" ] || { echo "먼저 parity/tui/setup_ref.sh를 실행하세요"; exit 1; }
mkdir -p "$REF/ca" "$REF/node_modules/@gajae-code" "$REF/node_modules/@opentelemetry" "$REF/node_modules/@anthropic-ai"
for p in coding-agent ai agent; do rm -rf "$REF/ca/$p"; cp -r "$UP/$p" "$REF/ca/$p"; done
ln -sfn "$REF/ca/coding-agent" "$REF/node_modules/@gajae-code/coding-agent"
ln -sfn "$REF/ca/ai" "$REF/node_modules/@gajae-code/ai"
ln -sfn "$REF/ca/agent" "$REF/node_modules/@gajae-code/agent-core"
ln -sfn "$C/zod@4.6.7@@@1" "$REF/node_modules/zod"
ln -sfn "$C/@opentelemetry/api@1.9.1@@@1" "$REF/node_modules/@opentelemetry/api"
ln -sfn "$C/partial-json@0.1.7@@@1" "$REF/node_modules/partial-json"
ln -sfn "$C/openai@6.49.0@@@1" "$REF/node_modules/openai"
ln -sfn "$C/@anthropic-ai/sdk@0.94.0@@@1" "$REF/node_modules/@anthropic-ai/sdk"
ln -sfn "$C/diff@9.0.0@@@1" "$REF/node_modules/diff"
echo "준비 완료: $REF/ca (UI 층 참조)"
