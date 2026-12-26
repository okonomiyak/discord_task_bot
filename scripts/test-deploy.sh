#!/usr/bin/env bash
# deploy.sh のテスト。偽の cargo / systemctl / journalctl を使い、本物のサービスには触らない。
#
#   scripts/test-deploy.sh [テストする deploy.sh（省略時は同じディレクトリのもの）]
set -euo pipefail

DEPLOY=$(realpath "${1:-$(dirname "$0")/deploy.sh}")
ROOT=$(mktemp -d)
RUNNING_PID=
cleanup() {
    if [ -n "$RUNNING_PID" ]; then kill "$RUNNING_PID" 2>/dev/null || true; fi
    rm -rf "$ROOT"
}
trap cleanup EXIT

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com

# --- 偽のコマンド -------------------------------------------------------
mkdir "$ROOT/stubs"
cat > "$ROOT/stubs/sudo" <<'STUB'
#!/usr/bin/env bash
[ "$1" = -n ] && shift
exec "$@"
STUB
# version の中身が nobuild ならビルド失敗。それ以外は version を末尾に付けたバイナリを作る
cat > "$ROOT/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $(cat version)" >> "$STATE/calls"
[ "$(cat version)" != nobuild ] || exit 1
if [ -e "$STATE/rebuild-fails" ] && [ "$(cat version)" = old ]; then exit 1; fi
bin=target/release/discord_task_bot
rm -f "$bin"
cp "$(command -v bash)" "$bin"
printf '\n%s' "$(cat version)" >> "$bin"
STUB
# 動いているのはバイナリ末尾の version。crash なら起動してもすぐ落ちる
cat > "$ROOT/stubs/systemctl" <<'STUB'
#!/usr/bin/env bash
version=$(tail -n 1 "$BOT/target/release/discord_task_bot" | tr -d '\0')
echo "systemctl $1 $version" >> "$STATE/calls"
case $1 in
    restart)
        if [ "$version" = norestart ]; then exit 1; fi
        echo "$version" > "$STATE/running" ;;
    stop) echo stopped > "$STATE/running" ;;
    is-active)
        case $(cat "$STATE/running") in
            crash) echo activating; exit 3 ;;
            stopped) echo inactive; exit 3 ;;
            *) echo active ;;
        esac ;;
esac
STUB
cat > "$ROOT/stubs/journalctl" <<'STUB'
#!/usr/bin/env bash
echo PRIVATE-LOG
STUB
chmod +x "$ROOT"/stubs/*

# --- 道具 ---------------------------------------------------------------
FAILED=0
check() { # 説明 コマンド...
    local name=$1; shift
    if "$@"; then echo "  ok   $name"; else echo "  FAIL $name"; FAILED=1; fi
}
contains() { grep -qF -- "$1" "$STATE/out"; }
lacks() { ! grep -qF -- "$1" "$STATE/out"; }
running() { [ "$(cat "$STATE/running")" = "$1" ]; }
binary() { [ "$(tail -n 1 "$BIN" | tr -d '\0')" = "$1" ]; }
source_is() { [ "$(cat "$BOT/version")" = "$1" ]; }
exited() { if [ "$1" = ok ]; then [ "$STATUS" -eq 0 ]; else [ "$STATUS" -ne 0 ]; fi; }

# old が動いているところに、version が $2 のコミットをデプロイする
deploy() {
    echo "$1"
    local dir="$ROOT/$2${3:+-$3}"
    export BOT="$dir/bot" STATE="$dir/state"
    BIN="$BOT/target/release/discord_task_bot"
    mkdir -p "$STATE"
    git init -q -b master "$dir/origin"
    echo old > "$dir/origin/version"
    echo target > "$dir/origin/.gitignore"
    git -C "$dir/origin" add .
    git -C "$dir/origin" commit -qm old
    git clone -q "$dir/origin" "$BOT"
    mkdir -p "$BOT/target/release"
    (cd "$BOT" && "$ROOT/stubs/cargo")
    echo old > "$STATE/running"
    : > "$STATE/calls"
    if [ -n "${3:-}" ]; then touch "$STATE/$3"; fi
    echo "$2" > "$dir/origin/version"
    git -C "$dir/origin" commit -qam "$2"

    # 本番と同じく、デプロイ中は今のバイナリが実行中（上書きすると Text file busy になる）
    mkfifo "$STATE/fifo"
    # shellcheck disable=SC2016
    "$BIN" -c 'read -rt 60 _ <> "$0"' "$STATE/fifo" &
    RUNNING_PID=$!
    STATUS=0
    PATH="$ROOT/stubs:$PATH" HEALTH_SECONDS=1 \
        bash "$DEPLOY" "$BOT" > "$STATE/out" 2>&1 || STATUS=$?
    kill "$RUNNING_PID" 2>/dev/null || true
    wait "$RUNNING_PID" 2>/dev/null || true
    RUNNING_PID=
}

# --- テスト -------------------------------------------------------------
deploy "成功" new
check "成功で終わる" exited ok
check "新しいバージョンが動く" running new

deploy "ビルド失敗" nobuild
check "失敗で終わる" exited ng
check "理由を表示する" contains "ビルドに失敗しました"
check "再起動しない" running old
check "ソースが前に戻る" source_is old
check "バイナリが前のまま" binary old

deploy "起動してすぐ落ちる" crash
check "失敗で終わる" exited ng
check "戻したと表示する" contains "に戻しました"
check "前のバージョンが動く" running old
check "ソースが前に戻る" source_is old
check "再起動の前に前のバージョンをビルドする" \
    grep -qzP 'cargo old\n(.*\n)*systemctl restart old' "$STATE/calls"
check "ボットのログを出さない" lacks PRIVATE-LOG

deploy "起動せず、前のバージョンのビルドも失敗" crash rebuild-fails
check "失敗で終わる" exited ng
check "保存したバイナリで前のバージョンが動く" running old

deploy "systemctl restart が失敗" norestart
check "失敗で終わる" exited ng
check "前のバージョンが動く" running old
check "ソースが前に戻る" source_is old

if [ "$FAILED" -ne 0 ]; then echo "失敗したテストがあります"; exit 1; fi
echo "すべて成功"
