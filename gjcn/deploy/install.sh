#!/bin/bash
# gjcn 설치·갱신·되돌리기. gjc와 공존한다(운영 gjc·~/.gjc 설정은 건드리지 않는다).
#
# 사용법:
#   install.sh [--ref <커밋|브랜치>]   커밋된 소스만 깨끗한 worktree에서 release로 빌드해 ~/.local/bin/gjcn에 놓는다(기본 HEAD).
#   install.sh --rollback              바로 앞 판(~/.local/bin/gjcn.prev)으로 되돌린다.
#   install.sh --status                설치된 판의 커밋·빌드 시각·sha256을 보여 준다.
#
# 작업 중인 파일(커밋 안 된 변경)은 빌드에 들어가지 않는다. cargo·zig는 PATH에서 찾는다(zig는 ZIG 환경변수로도 지정).
set -euo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
WT=${GJCN_RELEASE_WORKTREE:-$HOME/.cache/gjcn/release-src}
TARGET=${GJCN_RELEASE_TARGET:-$HOME/.cache/gjcn/release-target}
BIN_DIR=${GJCN_BIN_DIR:-$HOME/.local/bin}
SHARE=${GJCN_SHARE_DIR:-$HOME/.local/share/gjcn}
DEST="$BIN_DIR/gjcn"

status() {
    if [ -f "$SHARE/build.json" ]; then cat "$SHARE/build.json"; else echo "설치 기록 없음"; fi
    if [ -x "$DEST" ]; then echo "실행 파일: $DEST ($("$DEST" --version))"; fi
    if [ -x "$DEST.prev" ]; then echo "되돌릴 판: $DEST.prev"; fi
}

case "${1:-}" in
    --status) status; exit 0 ;;
    --rollback)
        [ -x "$DEST.prev" ] || { echo "되돌릴 판이 없습니다: $DEST.prev" >&2; exit 1; }
        mv -f "$DEST.prev" "$DEST.rollback-tmp"
        [ -x "$DEST" ] && mv -f "$DEST" "$DEST.prev"
        mv -f "$DEST.rollback-tmp" "$DEST"
        [ -f "$SHARE/build.prev.json" ] && { [ -f "$SHARE/build.json" ] && mv -f "$SHARE/build.json" "$SHARE/build.tmp.json"; mv -f "$SHARE/build.prev.json" "$SHARE/build.json"; [ -f "$SHARE/build.tmp.json" ] && mv -f "$SHARE/build.tmp.json" "$SHARE/build.prev.json"; }
        status; exit 0 ;;
esac

REF=HEAD
if [ "${1:-}" = "--ref" ]; then REF=${2:?--ref 뒤에 커밋이 필요합니다}; fi
COMMIT=$(git -C "$REPO" rev-parse --verify "$REF^{commit}")

if [ -d "$WT/.git" ] || [ -f "$WT/.git" ]; then
    git -C "$WT" checkout -q --detach "$COMMIT"
else
    git -C "$REPO" worktree add -q --detach "$WT" "$COMMIT"
fi
[ -z "$(git -C "$WT" status --porcelain --untracked-files=no)" ] || { echo "release worktree에 변경이 있습니다: $WT" >&2; exit 1; }

cd "$WT/gjcn"
CARGO_TARGET_DIR="$TARGET" nice -n 10 cargo build --release -p gjc-cli --bin gjcn
BUILT="$TARGET/release/gjcn"
"$BUILT" --version >/dev/null

mkdir -p "$BIN_DIR" "$SHARE"
install -m 755 "$BUILT" "$DEST.new"
[ -x "$DEST" ] && cp -p "$DEST" "$DEST.prev"
[ -f "$SHARE/build.json" ] && cp -p "$SHARE/build.json" "$SHARE/build.prev.json"
mv -f "$DEST.new" "$DEST"
SUBJECT=$(git -C "$REPO" log -1 --format=%s "$COMMIT")
SHA=$(sha256sum "$DEST" | cut -d' ' -f1)
python3 - "$SHARE/build.json" "$COMMIT" "$SUBJECT" "$SHA" "$DEST" <<'PY'
import json, sys, time
path, commit, subject, sha, dest = sys.argv[1:6]
json.dump({"commit": commit, "subject": subject, "built_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "sha256": sha, "path": dest},
          open(path, "w"), ensure_ascii=False, indent=1)
PY
status
