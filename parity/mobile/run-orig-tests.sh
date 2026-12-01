#!/bin/bash
# 원본 브리지(gjcm-bridge)의 시험을 Rust 바이너리(gjc-mobile)에 돌린다.
#
# 사용법: run-orig-tests.sh [원본 bridge 디렉터리] [결과 파일]
#   기본: /root/gajae-mobile-deploy/bridge, parity/out/mobile-orig-tests.txt
# 원본 디렉터리는 읽기만 한다. /tmp/gm-orig에 사본을 만들고 test/helpers.ts만 고친다(helpers.patch):
# GJCM_RUST_BIN이 있으면 시험용 브리지 대신 `<바이너리> fixture`를 띄운다. 시험 본문과 클라이언트는 원본 그대로다.
# GJCM_E2E=1인 13개(실제 모델과 호스트의 gjc 로그인이 필요)는 건너뛴다.
# 환경 변수 GJCM_PATCHES=<디렉터리>: 그 안의 *.patch(원본 저장소 뿌리 기준 경로)를 사본에 차례로 건다. 원본 브리지에 낸
#   패치(appclone/patches/gajae-mobile)가 더한 시험을 Rust 바이너리에 돌릴 때 쓴다. 이때 결과 파일을 따로 준다.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
src="${1:-/root/gajae-mobile-deploy/bridge}"
out="$(realpath -m "${2:-$root/parity/out/mobile-orig-tests.txt}")"
bin="$root/gjcn/target/release/gjc-mobile"
bun="${BUN:-/root/.bun/bin/bun}"
copy=/tmp/gm-orig
[ -x "$bin" ] || { echo "먼저 빌드: cargo build --release -p gjc-mobile" >&2; exit 2; }
rm -rf "$copy"
cp -a "$src" "$copy"
patch -s -d "$copy" -p1 < "$here/helpers.patch"
applied=""
if [ -n "${GJCM_PATCHES:-}" ]; then
  for p in "$GJCM_PATCHES"/*.patch; do
    patch -s -d "$copy" -p2 < "$p"
    applied="$applied $(basename "$p")"
  done
fi
{
  echo "# 원본 커밋: $(git -C "$src" rev-parse HEAD)"
  [ -z "$applied" ] || echo "# 사본에 건 패치:$applied"
  echo "# 바이너리: $(sha256sum "$bin" | cut -c1-16) ($(stat -c %s "$bin")바이트)"
  cd "$copy"
  GJCM_RUST_BIN="$bin" "$bun" test 2>&1 | grep -E '^\(fail\)|^\(skip\)|^ *[0-9]+ (pass|skip|fail)|^Ran ' || true
} > "$out"
tail -4 "$out"
grep -qE '^ *0 fail' "$out"
