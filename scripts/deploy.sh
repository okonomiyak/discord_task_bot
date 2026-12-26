#!/usr/bin/env bash
# 自宅 PC のボットを指定したコミットに更新し、ビルドして再起動する。
# GitHub Actions（.github/workflows/deploy.yml）から呼ばれるが、手で実行してもよい。
#
#   scripts/deploy.sh <ボットのディレクトリ> [コミット（省略時は origin/master）] [サービス名（省略時は task-bot）]
#
# - ビルドに失敗したら再起動せず、今動いているボットはそのまま
# - 再起動後にボットが動いていなければ、前のコミットとバイナリに戻して再起動する
set -euo pipefail

BOT_DIR=${1:?ボットのディレクトリを指定してください}
TARGET=${2:-}
SERVICE=${3:-task-bot}
HEALTH_SECONDS=${HEALTH_SECONDS:-20}
BIN=target/release/discord_task_bot

log() { echo "==> $*"; }
fail() { echo "::error::$*" >&2; exit 1; }

# root でなければ sudo -n（パスワードなし sudo が必要）で systemctl を呼ぶ
SUDO=()
if [ "$(id -u)" -ne 0 ]; then SUDO=(sudo -n); fi
sctl() { "${SUDO[@]}" systemctl "$@"; }

cd "$BOT_DIR" || fail "$BOT_DIR が見つかりません"
[ -d .git ] || fail "$BOT_DIR は git のチェックアウトではありません"

branch=$(git rev-parse --abbrev-ref HEAD)
[ "$branch" = master ] || fail "$BOT_DIR が master ブランチではありません（今は $branch）"
if ! git diff --quiet HEAD --; then
    git status --short --untracked-files=no
    fail "$BOT_DIR に追跡中のファイルの変更があります。git stash などで片付けてから再実行してください"
fi

# --- 更新 ---------------------------------------------------------------
PREV=$(git rev-parse HEAD)
log "取得: origin/master"
git fetch --quiet origin master
TARGET=${TARGET:-$(git rev-parse FETCH_HEAD)}
git cat-file -e "$TARGET^{commit}" 2>/dev/null || fail "コミット $TARGET が見つかりません"

if [ "$(git rev-parse "$TARGET^{commit}")" = "$PREV" ]; then
    log "すでに $(git log -1 --format='%h %s' "$PREV") です"
else
    git merge --ff-only --quiet "$TARGET" \
        || fail "$TARGET に早送りできません（$BOT_DIR に master にないコミットがあるかもしれません）"
    log "更新: $(git log -1 --format='%h' "$PREV") → $(git log -1 --format='%h %s' HEAD)"
fi

# --- ビルド -------------------------------------------------------------
# systemd や Actions のランナーからだと PATH / HOME に cargo が無いことがあるので探す（start.sh と同じ）
if ! command -v cargo >/dev/null 2>&1; then
    for dir in "${HOME:-}/.cargo/bin" /root/.cargo/bin; do
        if [ -x "$dir/cargo" ]; then
            PATH="$dir:$PATH"
            if [ ! -d "${HOME:-}/.rustup" ]; then HOME="${dir%/.cargo/bin}"; fi
            export PATH HOME
            break
        fi
    done
fi
command -v cargo >/dev/null 2>&1 || fail "cargo が見つかりません"

if [ -x "$BIN" ]; then cp -p "$BIN" "$BIN.prev"; fi

rollback_source() {
    if [ "$(git rev-parse HEAD)" != "$PREV" ]; then
        git reset --quiet --keep "$PREV" || return 1
        log "ソースを $(git log -1 --format='%h' "$PREV") に戻しました"
    fi
}

# 実行中のバイナリに cp で上書きすると Text file busy で失敗するので、別名で置いてから差し替える
restore_binary() {
    [ -f "$BIN.prev" ] || return 1
    cp -p "$BIN.prev" "$BIN.tmp" && mv -f "$BIN.tmp" "$BIN"
}

log "ビルド: cargo build --release --locked"
if ! cargo build --release --locked; then
    rollback_source || echo "::warning::ソースを前のコミットに戻せませんでした" >&2
    restore_binary || echo "::warning::前のバイナリを戻せませんでした" >&2
    fail "ビルドに失敗しました。ボットは再起動していません（前のバージョンのまま動いています）"
fi

# --- 再起動と確認 -------------------------------------------------------
# 起動直後に落ちる（トークンの間違い、パニックなど）と Restart=on-failure で
# activating と failed を行き来するので、しばらく active のままか見張る
healthy() {
    local i state
    for ((i = 0; i < HEALTH_SECONDS; i++)); do
        sleep 1
        state=$(sctl is-active "$SERVICE" || true)
        if [ "$state" != active ]; then
            echo "  $SERVICE: $state（$((i + 1)) 秒後）" >&2
            return 1
        fi
    done
}

log "再起動: $SERVICE"
if sctl restart "$SERVICE" && healthy; then
    log "デプロイ完了: $(git log -1 --format='%h %s')"
    exit 0
fi

# 公開リポジトリでは Actions のログを誰でも読めるので、ボットのログはここに出さない
log "起動しなかったので前のバージョンに戻します（原因はサーバーの journalctl -u $SERVICE で確認してください）"
sctl stop "$SERVICE" || true
restored=yes
rollback_source || restored=no
# start.sh は起動時にもビルドし、その間も active に見える。先にビルドを済ませて、
# 下の healthy がボット本体を確認できるようにする
if [ "$restored" = no ] || ! cargo build --release --locked; then
    restore_binary || restored=no
fi
sctl reset-failed "$SERVICE" || true
if sctl restart "$SERVICE" && healthy && [ "$restored" = yes ]; then
    fail "新しいバージョンが起動しなかったため、前のバージョン（$(git log -1 --format='%h' "$PREV")）に戻しました"
fi
fail "新しいバージョンが起動せず、前のバージョンにも戻せませんでした。サーバーの journalctl -u $SERVICE を確認してください"
