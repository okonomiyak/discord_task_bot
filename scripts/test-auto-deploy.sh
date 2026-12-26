#!/usr/bin/env bash
# auto-deploy.sh のテスト。GitHub の API と deploy.sh は偽物を使う。
set -euo pipefail

AUTO=$(realpath "$(dirname "$0")/auto-deploy.sh")
ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT

export GIT_CONFIG_GLOBAL="$ROOT/gitconfig" GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
export CALLS="$ROOT/calls" API="$ROOT/api.json" DEPLOY_RESULT="$ROOT/result"
git config --global "url.$ROOT/origin.insteadOf" https://github.com/owner/repo.git

mkdir "$ROOT/stubs"
cat > "$ROOT/stubs/curl" <<'STUB'
#!/usr/bin/env bash
echo "curl ${*: -1}" >> "$CALLS"
[ -s "$API" ] || exit 22
cat "$API"
STUB
chmod +x "$ROOT/stubs/curl"

git init -q -b master "$ROOT/origin"
mkdir "$ROOT/origin/scripts"
commit() { # コミットごとに違う deploy.sh を入れる
    cat > "$ROOT/origin/scripts/deploy.sh" <<STUB
echo "deploy-$1 \$*" >> "\$CALLS"
[ "\$(cat "\$DEPLOY_RESULT")" = ok ] || exit 1
git -C "\$1" merge -q --ff-only "\$2"
STUB
    git -C "$ROOT/origin" add .
    git -C "$ROOT/origin" commit -qm "$1"
    SHA=$(git -C "$ROOT/origin" rev-parse HEAD)
}
commit first
git clone -q https://github.com/owner/repo.git "$ROOT/bot"

FAILED=0
check() {
    local name=$1; shift
    if "$@"; then echo "  ok   $name"; else echo "  FAIL $name"; FAILED=1; fi
}
api() { # status conclusion [アプリ ID]
    printf '{"check_runs":[{"name":"check","status":"%s","conclusion":%s,"app":{"id":%s}}]}' \
        "$1" "$2" "${3:-15368}" > "$API"
}
run() {
    echo "$1"
    : > "$CALLS"
    STATUS=0
    PATH="$ROOT/stubs:$PATH" "$AUTO" "$ROOT/bot" my-bot > "$ROOT/out" 2>&1 || STATUS=$?
}
status() { [ "$STATUS" -eq "$1" ]; }
silent() { [ ! -s "$CALLS" ]; }
deployed() { grep -qxF "deploy-$1 $ROOT/bot $SHA my-bot" "$CALLS"; }
not_deployed() { ! grep -q '^deploy' "$CALLS"; }

echo ok > "$DEPLOY_RESULT"
api completed '"success"'
run "新しいコミットがない"
check "正常に終わる" status 0
check "API もデプロイも呼ばない" silent

commit second
api in_progress null
run "CI の実行中"
check "正常に終わる" status 0
check "デプロイしない" not_deployed
echo '{"check_runs":[]}' > "$API"
run "CI がまだ始まっていない"
check "デプロイしない" not_deployed
api completed '"failure"'
run "CI が失敗"
check "デプロイしない" not_deployed
api completed '"success"' 1
run "別のアプリが付けた成功"
check "デプロイしない" not_deployed
: > "$API"
run "API につながらない"
check "デプロイしない" not_deployed
check "失敗で終わる" status 22

api completed '"success"'
run "CI が成功"
check "正常に終わる" status 0
check "そのコミットの CI を調べる" \
    grep -qF "https://api.github.com/repos/owner/repo/commits/$SHA/check-runs" "$CALLS"
check "新しいコミットの deploy.sh を使う" deployed second
run "反映したあと"
check "何もしない" silent

commit third
echo ng > "$DEPLOY_RESULT"
run "デプロイに失敗"
check "失敗で終わる" status 1
check "デプロイを試した" deployed third
echo ok > "$DEPLOY_RESULT"
run "失敗したコミットのまま"
check "繰り返さない" silent
commit fourth
run "失敗のあとの新しいコミット"
check "デプロイする" deployed fourth

commit fifth
exec 8> "$ROOT/bot/.git/auto-deploy.lock"
flock 8
run "別のデプロイの実行中"
check "正常に終わる" status 0
check "何もしない" silent
exec 8>&-

if [ "$FAILED" -ne 0 ]; then echo "失敗したテストがあります"; exit 1; fi
echo "すべて成功"
