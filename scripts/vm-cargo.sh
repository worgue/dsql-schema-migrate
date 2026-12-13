#!/usr/bin/env bash
# cargo を、VM の中では 1 本ずつ、メモリの上限と実行時間の上限の中で実行する
# (worgue 標準 rust-vm-build.md「cargo は just 経由」)。
#
# - 同じ project の cargo は 1 本ずつ走る。別の cargo が走っていたら、終わるまで待つ
# - メモリの上限と実行時間の上限は、その実行 (scope) に付く。時間切れで rustc ごと止まる
#   (待った時間も実行時間の上限に含む)
# - CI と、user の systemd が使えない環境 (host など) では、そのまま cargo を呼ぶ
#
# 環境変数:
#   VM_CARGO_MEMORY   メモリの上限 (既定 3600M)
#   VM_CARGO_TIMEOUT  実行時間の上限 (秒。既定 1800)。0 で上限なし・待たない (常駐する
#                     開発サーバーの run 用。ビルドには使わない)
#   VM_CARGO_SCOPE    never で上限を付けない・待たない
#   VM_CARGO_REPORT   1 で、上限と scope の最大メモリを stderr に出す (target-gc が使う)
set -uo pipefail

memory="${VM_CARGO_MEMORY:-3600M}"
limit="${VM_CARGO_TIMEOUT:-1800}"

# VM_CARGO_HELD: この script が起動した cargo の中から呼ばれた (外側の上限の中にいる)
if [ -n "${CI:-}" ] || [ "${VM_CARGO_SCOPE:-}" = "never" ] || [ -n "${VM_CARGO_HELD:-}" ] \
    || ! command -v systemd-run >/dev/null 2>&1 \
    || ! systemctl --user show-environment >/dev/null 2>&1; then
    exec cargo "$@"
fi

props=(-p "MemoryMax=${memory}" -p MemorySwapMax=0)
if [ "$limit" != "0" ]; then
    # ロックはこの script のファイルに取る (project に 1 つ。repo の中の独立 crate も同じ script を
    # 指すので同じロックになる)。fd 9 ごと cargo に引き継ぎ、cargo とその子が全部終わると外れる
    exec 9<"$0"
    if ! flock -n 9; then
        echo "[vm-cargo] 別の cargo の完了を待っています (最大 ${limit} 秒)" >&2
        if ! flock -w "$limit" 9; then
            echo "[vm-cargo] ${limit} 秒待っても別の cargo が終わりません。cargo は起動していません" >&2
            exit 2
        fi
        limit=$((limit - SECONDS))
    fi
    if [ "$limit" -lt 1 ]; then
        echo "[vm-cargo] 待っている間に実行時間の上限に達しました。cargo は起動していません" >&2
        exit 2
    fi
    export VM_CARGO_HELD=1
    props+=(-p "RuntimeMaxSec=${limit}")
fi

if [ "${VM_CARGO_REPORT:-}" != "1" ]; then
    exec systemd-run --user --scope -q "${props[@]}" cargo "$@"
fi
echo "[vm-cargo] メモリの上限 ${memory} / 実行時間の上限 ${limit} 秒" >&2
# 最大メモリは完走したときだけ出る (時間切れでは、この shell も一緒に止まる)
exec systemd-run --user --scope -q "${props[@]}" bash -c '
    cargo "$@"
    rc=$?
    peak=$(cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.peak" 2>/dev/null)
    [ -n "$peak" ] && echo "[vm-cargo] scope の最大メモリ $((peak / 1048576)) MB" >&2
    exit "$rc"' vm-cargo "$@"
