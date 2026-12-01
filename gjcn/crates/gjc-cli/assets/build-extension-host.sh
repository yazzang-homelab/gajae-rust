#!/bin/sh
# 확장 호스트 번들을 다시 만든다. 소스는 `extension-host/index.ts`, zod 4.4.3(원본 루트 package.json 고정판)을
# 한 파일로 묶어 `extension-host.js`에 둔다. 번들은 커밋하는 생성물이며 gjcn이 `include_str!`로 싣는다.
#
# 쓰기: sh gjcn/crates/gjc-cli/assets/build-extension-host.sh
# zod는 `/root/.bun/install/global/node_modules/zod`에 있다(없으면 ZOD_DIR로 넘긴다).
set -e
here=$(cd "$(dirname "$0")" && pwd)
bun=${GJC_EXTENSION_RUNTIME:-bun}
zod_dir=${ZOD_DIR:-/root/.bun/install/global/node_modules/zod}
if [ ! -d "$zod_dir" ]; then
	echo "zod not found at $zod_dir (set ZOD_DIR)" >&2
	exit 1
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/node_modules"
ln -s "$zod_dir" "$work/node_modules/zod"
cp "$here/extension-host/index.ts" "$work/index.ts"
# 이 폴더를 패키지 경계로 만들어 zod가 링크로 풀린다.
echo '{"type":"module"}' > "$work/package.json"
"$bun" build --target=bun --format=esm "$work/index.ts" --outfile "$here/extension-host.js"
echo "wrote $here/extension-host.js"
