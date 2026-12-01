#!/bin/sh
# eval JS 보조 프로세스(`eval_worker.js`)를 만든다. 원본 `eval/js`의 워커 코드를 그대로 묶고, 원본이 쓰는 호스트 모듈 몇 개만 shims/로 갈아 끼운다.
# 입력: upstream/packages/coding-agent/src/eval/js/{worker-core.ts,worker-protocol.ts,shared/*}(수정하지 않은 사본), @babel/parser 7.29.8(원본 bun.lock과 같은 버전).
# 바뀐 곳은 helpers.ts의 `diff`뿐이다: 원본의 네이티브 `structuredPatchHunks`를 호스트 호출로 바꾼다(아래 sed).
# 사용: build.sh [BABEL_PARSER_DIR]   (기본: ~/.bun/install/cache/@babel/parser@7.29.8@@@1)
set -eu
here=$(cd "$(dirname "$0")" && pwd)
src=$(cd "$here/../../../../../.." && pwd)/upstream/packages/coding-agent/src
babel=${1:-$HOME/.bun/install/cache/@babel/parser@7.29.8@@@1}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/src/eval/js/shared" "$tmp/src/tools" "$tmp/src/internal" "$tmp/node_modules/@babel" "$tmp/node_modules/@gajae-code/utils"
cp "$src"/eval/js/worker-core.ts "$src"/eval/js/worker-protocol.ts "$tmp/src/eval/js/"
cp "$src"/eval/js/shared/*.ts "$src"/eval/js/shared/prelude.txt "$tmp/src/eval/js/shared/"
# 호스트 모듈 대용품.
cp "$here/shims/tool-errors.ts" "$tmp/src/tools/tool-errors.ts"
cp "$here/shims/native-diff.ts" "$tmp/src/internal/native-diff.ts"
cp "$here/shims/logger.ts" "$tmp/node_modules/@gajae-code/utils/logger.ts"
cp "$here/shims/error-classification.ts" "$tmp/node_modules/@gajae-code/utils/error-classification.ts"
printf '{"name":"@gajae-code/utils","version":"0.0.0"}\n' > "$tmp/node_modules/@gajae-code/utils/package.json"
cp -r "$babel" "$tmp/node_modules/@babel/parser"
cp "$here/worker-main.ts" "$tmp/src/eval/js/worker-main.ts"
# 원본 diff 도우미: 네이티브 동기 호출 → 호스트 비동기 호출.
sed -i 's/getNativeDiffBindings().structuredPatchHunks(a, b, 3)/await getNativeDiffBindings().structuredPatchHunks(a, b, 3)/' "$tmp/src/eval/js/shared/helpers.ts"
(cd "$tmp" && bun build --target=bun --minify-whitespace --minify-syntax src/eval/js/worker-main.ts --outfile "$here/../eval_worker.js")
