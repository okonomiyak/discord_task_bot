#!/usr/bin/env bash
# origin/master に新しいコミットがあり、その CI が成功していたらデプロイする。
# systemd のタイマー（systemd/task-bot-deploy.timer）から定期的に呼ばれる。
#
#   scripts/auto-deploy.sh <ボットのディレクトリ> [サービス名（省略時は task-bot）]
#
# - CI の結果は GitHub の公開 API で確認する（公開リポジトリならトークンは不要）
# - デプロイに失敗したコミットは記録し、繰り返さない（次のコミットか、手での deploy.sh を待つ）
set -euo pipefail

BOT_DIR=${1:?ボットのディレクトリを指定してください}
SERVICE=${2:-task-bot}

cd "$BOT_DIR"
FAILED_FILE=$(git rev-parse --absolute-git-dir)/auto-deploy-failed

# 前回のデプロイや手動の実行と重ならないようにする
exec 9> "$(git rev-parse --absolute-git-dir)/auto-deploy.lock"
flock -n 9 || exit 0

git fetch --quiet origin master
SHA=$(git rev-parse FETCH_HEAD)
if [ "$SHA" = "$(git rev-parse HEAD)" ]; then exit 0; fi
if [ "$(cat "$FAILED_FILE" 2>/dev/null)" = "$SHA" ]; then exit 0; fi

# --- CI の確認 ----------------------------------------------------------
REPO=$(git config remote.origin.url | sed -E 's#^(https://github\.com/|git@github\.com:)##; s#\.git$##')
RUNS=$(curl -fsS --max-time 30 "https://api.github.com/repos/$REPO/commits/$SHA/check-runs?check_name=check")
# GitHub Actions（アプリ ID 15368）が付けた結果だけを見る
CI=$(python3 -c '
import json, sys
runs = [r for r in json.load(sys.stdin)["check_runs"]
        if r["name"] == "check" and r["app"]["id"] == 15368]
if not runs or any(r["status"] != "completed" for r in runs):
    print("pending")
elif all(r["conclusion"] == "success" for r in runs):
    print("success")
else:
    print("failed")
' <<< "$RUNS")
if [ "$CI" != success ]; then
    echo "$(git log -1 --format='%h' "$SHA") の CI が成功していないので待ちます（$CI）"
    exit 0
fi

# --- デプロイ -----------------------------------------------------------
# 新しいコミットの deploy.sh を使う。実行中に書き換わらないように別の場所へ取り出す
SCRIPT=$(mktemp)
trap 'rm -f "$SCRIPT"' EXIT
git show "$SHA:scripts/deploy.sh" > "$SCRIPT"
if ! bash "$SCRIPT" "$BOT_DIR" "$SHA" "$SERVICE" 9>&-; then
    echo "$SHA" > "$FAILED_FILE"
    echo "デプロイに失敗しました。このコミットは自動では再実行しません" >&2
    exit 1
fi
rm -f "$FAILED_FILE"
