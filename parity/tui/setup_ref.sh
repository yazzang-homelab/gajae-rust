#!/bin/sh
# 원본 packages/tui를 bun으로 돌리기 위한 참조 작업대(/tmp/tuiref)를 만든다.
# 원본 소스(upstream)는 건드리지 않고 복사본에 의존 패키지(bun 캐시)와 네이티브 애드온(~/.gjc/natives/0.20.0)을 잇는다.
set -e
REF=/tmp/tuiref
UP=/root/tmp/gjc-native/upstream/packages
C=$HOME/.bun/install/cache
rm -rf "$REF"; mkdir -p "$REF/node_modules/@gajae-code" "$REF/node_modules/@xterm" "$REF/home"
cp -r $UP/tui $UP/utils $UP/natives "$REF/"
for p in tui utils natives; do ln -sfn "$REF/$p" "$REF/node_modules/@gajae-code/$p"; done
ln -sfn $C/marked@18.0.6@@@1 "$REF/node_modules/marked"
ln -sfn $C/lru-cache@11.5.3@@@1 "$REF/node_modules/lru-cache"
ln -sfn $C/winston@3.19.0@@@1 "$REF/node_modules/winston"
ln -sfn $C/winston-daily-rotate-file@5.0.0@@@1 "$REF/node_modules/winston-daily-rotate-file"
ln -sfn $C/handlebars@4.7.10@@@1 "$REF/node_modules/handlebars"
ln -sfn $C/chalk@5.6.2@@@1 "$REF/node_modules/chalk"
ln -sfn $C/@xterm/headless@6.0.0@@@1 "$REF/node_modules/@xterm/headless"
ln -sfn $HOME/.gjc/natives/0.20.0/pi_natives.linux-x64-baseline.node "$REF/natives/native/pi_natives.linux-x64-baseline.node"
echo "준비 완료: $REF (실행 시 HOME=$REF/home 으로 운영 ~/.gjc를 건드리지 않는다)"
