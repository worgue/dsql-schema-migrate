#!/usr/bin/env bash
# ship (リリース版) — deploy 先を持たない lib / CLI の prod 昇格 (op が host の main worktree で実行する)。
#
# deploy を持たない repo では、昇格の最後は deploy ではなく **リリース** (版の tag X.Y.Z の push →
# release の workflow が GitHub Release などを作る)。標準は docs/standards/rust-lib-project.md §4。
#
# 置き方: 各 project は、このファイルを **中身を変えずに** 自 repo の scripts/ship.sh として置く。
# repo ごとの違いは、同じディレクトリの scripts/ship.conf に書く (下の「repo ごとの値」)。
# justfile のレシピはどの repo でも `bash scripts/ship.sh prod {{sha}}` の 1 行。
#
#   ship.sh prod [sha]  — origin/dev 先端 (sha 省略時) の CI を検証 → origin/main を ff →
#                         版の正本に書かれた version の tag がまだ無ければ、その commit に tag を
#                         打って push し、release の run の完走と asset を確認する。
#                         tag が既にあれば ff だけ (未リリースの変更を main に届ける用途) で、
#                         既存の Release を確かめ直す (昇格するものが無い再実行でも同じ)
#
#   [sha] は hex の commit SHA のみ (短縮可)。origin/dev に含まれる commit に限る。
#   リリースコミットの後ろに変更を積んだ dev から、リリースコミットだけを昇格するときに使う
#
# リリースの準備 (version のバンプ・CHANGELOG の確定・`:bookmark:` のコミット・dev への push) は
# dev で事前に済ませておく。この script は版を決めない: 版の正本に書かれた version を、tag が
# 無ければリリースするだけ。
#
# 実行のたびに変える値 (環境変数):
#   DRY_RUN=1              push を表示のみにする (検証は行う)
#   SHIP_SKIP_CONFIRM=1    確認ゲートを無効にする (既定は ON。レシピに焼き込まない)
#
# repo ごとの値 (scripts/ship.conf に `KEY=value` の代入だけを書く。無ければ全部が既定。
# 環境変数では渡さない = host の古い設定で動くのを、script と同じ「origin/dev の版と同じか」の
# 検査で防ぐため):
#   VERSION_SOURCE         版の正本 (既定 Cargo.toml)。行頭の `version = "…"` の最初の行を読む。
#                          **その行が package の版であるファイルに限る** (節は見分けない。
#                          workspace 継承・動的 version は読めず、X.Y.Z の形でなければ止まる)
#   VERSION_FILES          同じ version を持つほかのファイル (空白区切り。既定は空)。書いたファイルは
#                          対象の commit に在ることが必須で、全部の一致を検査する
#   TEST_WORKFLOW          昇格の前に success を確かめる workflow (空白区切りで複数可。既定 test.yml)
#   RELEASE_WORKFLOW       tag の push で動く workflow (既定 release.yml)
#   VERIFY_RUN_DEADLINE    release の run の完走を待つ上限秒 (既定 1800)
#   TEST_WAIT_DEADLINE     実行中の CI の run を待つ上限秒 (既定 1200)
#   RELEASE_RUN_DEADLINE   tag の push の後、release の run が現れるのを待つ上限秒 (既定 120)
#   EXPECTED_ASSETS        Release の asset の数 (既定 8 = 4 target × 2)。lib だけの project は 0
#                          (Release が在ることだけを確かめる)
#   RELEASE_CONFIRM_NOTE   確認の文言と昇格の表示に足す 1 文 (例: PyPI への publish は取り消せません)
#   CHANGELOG_DENY_PATTERN CHANGELOG にあれば止める拡張正規表現 (例: KN[0-9])
#   RELEASE_DONE_NOTE      リリース完了の表示の後に出す案内
#
# 書き方の決まり:
#   - **pipe の読み手に `grep -q`・`head`・awk の `exit` を使わない** (here-string とファイルの
#     直読みには使ってよい)。読み手が先に終わると、pipefail の下で書き手が SIGPIPE で落ちて
#     pipeline 全体が失敗し、誤判定になるか、`$( )` の中では `set -e` が黙って script を終わらせる。
#     入力が pipe の buffer (Linux は 64KB) を超えるまで起きないので、小さい repo では気づけない。
#     先頭 1 行は `sed -n '1p'`、有無だけなら `grep … >/dev/null` (どちらも最後まで読む)
#   - host の macOS (bash 3.2) で動く書き方に限る (mapfile・連想配列・${var,,} を使わない)
set -euo pipefail

VERSION_SOURCE="Cargo.toml"
VERSION_FILES=""
TEST_WORKFLOW="test.yml"
RELEASE_WORKFLOW="release.yml"
VERIFY_RUN_DEADLINE=1800
TEST_WAIT_DEADLINE=1200
RELEASE_RUN_DEADLINE=120
EXPECTED_ASSETS=8
RELEASE_CONFIRM_NOTE=""
CHANGELOG_DENY_PATTERN=""
RELEASE_DONE_NOTE=""

SHIP_CONF="$(dirname "${BASH_SOURCE[0]}")/ship.conf"
if [ -f "$SHIP_CONF" ]; then
  # shellcheck source=/dev/null
  . "$SHIP_CONF"
fi

MODE="${1:?サブコマンドが必要です (prod)}"
SHA_ARG="${2:-}"
# sha 引数は hex の commit SHA のみ。branch / tag 名を黙って解決しない
if [ -n "$SHA_ARG" ] && ! [[ "$SHA_ARG" =~ ^[0-9a-f]{7,40}$ ]]; then
  echo "ship: エラー: sha 引数は hex の commit SHA で指定してください (短縮可 / branch・tag 名は不可): $SHA_ARG" >&2
  exit 1
fi
DRY_RUN="${DRY_RUN:-}"
SHIP_SKIP_CONFIRM="${SHIP_SKIP_CONFIRM:-}"

SHA=""
FF_NEEDED=0
VERSION=""
# RELEASE_ACTION: none (tag は昇格範囲内にある = リリース済み) / tag (tag を打ってリリースする)
RELEASE_ACTION="none"
RUN_CONCLUSION=""

log() { echo "ship: $*"; }
fail() {
  echo "ship: エラー: $*" >&2
  exit 1
}

# 変更系コマンド (DRY_RUN=1 なら表示のみ)
run() {
  if [ -n "$DRY_RUN" ]; then
    echo "ship (dry-run): $*"
  else
    "$@"
  fi
}

short() { git rev-parse --short "$1"; }

# gh の一過性失敗 (token の mint 失敗・API の瞬断) を短い retry で吸収する
gh_retry() {
  local attempt out
  for attempt in 1 2 3; do
    if out="$(gh "$@")"; then
      echo "$out"
      return 0
    fi
    [ "$attempt" -lt 3 ] && sleep 5
  done
  return 1
}

# $1=run_id $2=表示名 $3=待つ上限秒。完走を待って conclusion を RUN_CONCLUSION に入れる。
# `gh run watch` は完走前に戻ることがあり exit code も信用できないので、status が
# completed になるまで再 watch し、success かどうかは呼び元が conclusion で判定する
wait_run() {
  local run_id="$1" name="$2" deadline="$3" status="" waited=0
  log "$name run $run_id の完走を待ちます (gh run watch)"
  while :; do
    gh run watch "$run_id" --exit-status || true
    status="$(gh run view "$run_id" --json status --jq .status || true)"
    [ "$status" = "completed" ] && break
    if [ "$waited" -ge "$deadline" ]; then
      fail "$name の run $run_id が ${deadline} 秒待っても完走しません (status: ${status:-不明})。gh run view $run_id で確認してください"
    fi
    log "$name run $run_id はまだ ${status:-不明} です。30 秒後に再 watch します"
    sleep 30
    waited=$((waited + 30))
  done
  RUN_CONCLUSION="$(gh_retry run view "$run_id" --json conclusion --jq .conclusion)" ||
    fail "$name の run $run_id の conclusion を取得できません (認証・ネットワークを確認して再実行してください)"
}

# $1=workflow $2=commit $3..=gh run list に足す引数。最新の run を "id status conclusion" で返す
# (run が無ければ "null null null")
latest_run() {
  local wf="$1" commit="$2"
  shift 2
  gh_retry run list --workflow="$wf" --commit="$commit" "$@" -L 1 \
    --json databaseId,status,conclusion \
    --jq '.[0] | "\(.databaseId) \(.status) \(.conclusion)"'
}

# --- 確認ゲート --------------------------------------------------------------

# リリース (tag の push) は消費側が参照する版を増やし、取り消しにくい操作なので、
# リリースするときだけ既定で人の確認を挟む (main の ff だけなら聞かない)。
# 非対話では黙って通さない
ship_confirm() {
  local answer
  if [ -n "$SHIP_SKIP_CONFIRM" ]; then
    log "確認ゲート: SHIP_SKIP_CONFIRM が設定されているためスキップします"
    return 0
  fi
  if [ -n "$DRY_RUN" ]; then
    log "(dry-run) 確認ゲートは省略します"
    return 0
  fi
  [ -t 0 ] || fail "確認ゲート: 対話端末で実行してください (確認を省くなら SHIP_SKIP_CONFIRM=1)"
  printf 'ship: %s をリリースしますか?%s [y/N] ' "$VERSION" "${RELEASE_CONFIRM_NOTE:+ ($RELEASE_CONFIRM_NOTE)}"
  read -r answer
  case "$answer" in
  y | Y | yes) ;;
  *) fail "中止しました (何も変更していません)" ;;
  esac
}

# --- 前提の検査 --------------------------------------------------------------

require_main_worktree() {
  local branch
  branch="$(git rev-parse --abbrev-ref HEAD)"
  [ "$branch" = "main" ] ||
    fail "main worktree で実行してください (現在のブランチ: $branch)。昇格は op が host で行います"
}

# $1=repo 内のパス $2=手元のファイル。手元の中身が origin/dev の版と同じか (どちらにも無いのは同じ扱い)
same_as_dev() {
  local dev_blob="" local_blob=""
  dev_blob="$(git rev-parse --verify --quiet "origin/dev:$1" || true)"
  if [ -f "$2" ]; then
    local_blob="$(git hash-object "$2")"
  fi
  [ "$dev_blob" = "$local_blob" ]
}

# 新しい ship.sh / ship.conf を dev に入れた直後の初回は、main worktree の checkout (= 古い main) の
# 版で動いてしまう。どちらかが origin/dev の版と違い、かつ HEAD が origin/dev を含まないなら、
# 手元の main だけを進めてから再実行するよう案内して止める
require_current_ship() {
  local self rel conf_rel
  self="${BASH_SOURCE[0]}"
  rel="$(git ls-files --full-name -- "$self" 2>/dev/null | sed -n '1p')"
  [ -n "$rel" ] || return 0
  git merge-base --is-ancestor origin/dev HEAD && return 0
  case "$rel" in
  */*) conf_rel="${rel%/*}/ship.conf" ;;
  *) conf_rel="ship.conf" ;;
  esac
  if same_as_dev "$rel" "$self" && same_as_dev "$conf_rel" "$SHIP_CONF"; then
    return 0
  fi
  fail "この ship.sh ($rel) か $conf_rel が origin/dev の版と違います。手元の main だけを進めて、新しい版で実行し直してください (origin/main への push は再実行した ship-prod が検証を経て行います):
    git merge --ff-only origin/dev
    just ship-prod"
}

# ローカル dev (VM で commit された未 push 分も共有の .git で host から見える) が origin/dev に
# 押し切られているか。未 push があると「古い版を昇格する」事故になるので止める
require_dev_pushed() {
  local local_dev
  local_dev="$(git rev-parse --verify --quiet 'refs/heads/dev^{commit}')" || return 0
  git merge-base --is-ancestor "$local_dev" origin/dev ||
    fail "ローカル dev に origin/dev へ未 push の commit があります:
$(git log --oneline origin/dev..dev | sed 's/^/    /')
  dev worktree (VM) で \`git push origin dev\` を先に行ってください (未 push 分を含めず過去の commit を昇格するなら sha を明示します)"
}

# 昇格対象 SHA の解決。origin/main との位置関係で FF_NEEDED を決める:
#   - SHA が origin/main の祖先 (同位置を含む) → ff は不要 (Release の確かめ直しだけがありうる)
#   - origin/main が SHA の祖先 → ff する
#   - 分岐 → 止める (ff-only の運用が壊れている。force push で直さない)
resolve_prod_sha() {
  local main
  main="$(git rev-parse origin/main)"
  if [ -n "$SHA_ARG" ]; then
    SHA="$(git rev-parse --verify --quiet "${SHA_ARG}^{commit}")" ||
      fail "commit が見つかりません: $SHA_ARG"
    git merge-base --is-ancestor "$SHA" origin/dev ||
      fail "$SHA が origin/dev に含まれません (昇格は dev へ push 済みの範囲から)"
  else
    require_dev_pushed
    SHA="$(git rev-parse origin/dev)"
  fi
  if git merge-base --is-ancestor "$SHA" "$main"; then
    FF_NEEDED=0
  elif git merge-base --is-ancestor "$main" "$SHA"; then
    FF_NEEDED=1
  else
    fail "origin/main ($(short "$main")) と $(short "$SHA") が分岐しています (dev を経ない commit が main に入った?)。force push せず \`git log --oneline $(short "$SHA")..origin/main\` で中身を確認してください"
  fi
  if ! git merge-base --is-ancestor HEAD "$SHA"; then
    git merge-base --is-ancestor "$SHA" HEAD ||
      fail "main worktree の HEAD と $(short "$SHA") が分岐しています。\`git status\` と \`git log --oneline $(short "$SHA")..HEAD\` で確認してください"
    # origin/main へは SHA:main を push するので、HEAD にだけある commit は main に載らない
    log "注意: main worktree の HEAD には $(short "$SHA") より先の commit があります (昇格対象には含めません):"
    git log --oneline "$SHA..HEAD" | sed 's/^/ship:     /'
  fi
}

# $1=ファイル (SHA 時点)。行頭の `version = "..."` の最初の行の値を返す (無ければ空)。
# ファイルが SHA に無ければ止める
version_of() {
  local content
  content="$(git show "$SHA:$1" 2>/dev/null)" ||
    fail "$1 が $(short "$SHA") にありません (scripts/ship.conf の VERSION_SOURCE / VERSION_FILES を確認してください)"
  sed -n 's/^version = "\([^"]*\)".*/\1/p' <<<"$content" | sed -n '1p'
}

# リリースの要否を決める。版は VERSION_SOURCE (SHA 時点) の version で、この script は版を選ばない。
#   - tag X.Y.Z が origin にあり、その commit が SHA に含まれる → リリース済み (none)
#   - tag X.Y.Z が origin にあるのに SHA に含まれない → 止める (version の上げ忘れか、
#     tag より前の commit を指定した)
#   - tag が無い → リリースする (tag)。CHANGELOG に確定済みの節があり、[Unreleased] が空で
#     あること (リリースコミットの後ろに積んだ変更を、節に載らないまま同じ版で出さない)
resolve_release() {
  local tag_commit unreleased remote_tag file other changelog
  VERSION="$(version_of "$VERSION_SOURCE")"
  [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    fail "$VERSION_SOURCE ($(short "$SHA")) の version が X.Y.Z の形ではありません: ${VERSION:-(空)}"
  for file in $VERSION_FILES; do
    other="$(version_of "$file")"
    [ "$other" = "$VERSION" ] ||
      fail "version が一致しません ($(short "$SHA")): $VERSION_SOURCE は $VERSION、$file は ${other:-(空)}"
  done
  # tag の有無は origin で見る (手元にだけある tag = 前回 push に失敗した分は、未リリース扱い)
  remote_tag="$(git ls-remote --tags origin "refs/tags/$VERSION")" ||
    fail "origin の tag を取得できません (ネットワーク・認証を確認して再実行してください)"
  if [ -n "$remote_tag" ]; then
    tag_commit="$(git rev-parse --verify --quiet "refs/tags/$VERSION^{commit}")" ||
      fail "tag $VERSION が origin にありますが手元にありません。\`git fetch --tags origin\` の結果を確認してください"
    git merge-base --is-ancestor "$tag_commit" "$SHA" ||
      fail "tag $VERSION ($(short "$tag_commit")) が既にありますが、昇格対象 $(short "$SHA") に含まれません。$VERSION_SOURCE の version を上げ忘れていないか確認してください"
    RELEASE_ACTION="none"
    return 0
  fi
  # CHANGELOG は大きくなる。変数に読んでから here-string で調べる (冒頭の「書き方の決まり」)
  changelog="$(git show "$SHA:CHANGELOG.md" 2>/dev/null)" ||
    fail "CHANGELOG.md を $(short "$SHA") から読めません"
  [ -n "$(grep "^## \[${VERSION//./\\.}\]" <<<"$changelog" || true)" ] ||
    fail "CHANGELOG.md ($(short "$SHA")) に '## [$VERSION]' の節がありません。リリースの準備 (version のバンプ・CHANGELOG の確定) を dev で済ませてから再実行してください"
  if [ -n "$CHANGELOG_DENY_PATTERN" ]; then
    # CHANGELOG の節は公開の Release の本文に載る
    [ -z "$(grep -E "$CHANGELOG_DENY_PATTERN" <<<"$changelog" || true)" ] ||
      fail "CHANGELOG.md ($(short "$SHA")) に、載せない決まりの文字列があります (CHANGELOG_DENY_PATTERN: $CHANGELOG_DENY_PATTERN)。消してから再実行してください"
  fi
  unreleased="$(awk '
    /^## \[Unreleased\]/ { on = 1; next }
    /^## / { on = 0 }
    on && NF { print }
  ' <<<"$changelog")"
  [ -z "$unreleased" ] ||
    fail "CHANGELOG.md ($(short "$SHA")) の [Unreleased] に未確定の変更があります。$VERSION のリリースコミットより後の変更です。リリースコミットの sha を明示して昇格する (just ship-prod <sha>) か、次の版としてリリースの準備をし直してください"
  RELEASE_ACTION="tag"
}

# 昇格の内容を表示する (確認ゲートの判断材料)。読むだけ
prod_announce() {
  if [ "$FF_NEEDED" = 1 ]; then
    log "origin/main..$(short "$SHA") を昇格します:"
    git log --oneline "$(git rev-parse origin/main)..$SHA" | sed 's/^/ship:     /'
  else
    log "origin/main は既に $(short "$SHA") を含みます (ff は不要)"
  fi
  if [ "$RELEASE_ACTION" = "tag" ]; then
    log "リリース: $VERSION を $(short "$SHA") に tag を打って出します ($RELEASE_WORKFLOW が動きます${RELEASE_CONFIRM_NOTE:+。$RELEASE_CONFIRM_NOTE})"
  else
    log "リリース: なし ($VERSION は tag 済み。$VERSION_SOURCE の version が変わっていないので main の ff だけです)"
  fi
}

# --- 検証 --------------------------------------------------------------------

# SHA の CI (TEST_WORKFLOW) が success であることを確かめる。実行中なら完走を待つ。
# run が無い・success でないなら止める (検証していない commit を main に上げない。
# required check の有無に頼らない)
verify_ci() {
  local wf name out run_id status conclusion
  for wf in $TEST_WORKFLOW; do
    name="${wf%.yml}"
    out="$(latest_run "$wf" "$SHA")" ||
      fail "$name run の取得に失敗しました (gh が 3 回続けて失敗。host の gh 認証を確認してください)"
    read -r run_id status conclusion <<EOF
$out
EOF
    if [ -z "$run_id" ] || [ "$run_id" = "null" ]; then
      fail "$name の run が $(short "$SHA") にありません。dev へ push すると $wf が動きます (push 直後なら少し待って再実行。dev の途中の commit を sha で指定した場合は、その commit が push の先端だったときしか run がありません)"
    fi
    if [ "$status" != "completed" ]; then
      log "$name (run $run_id) が ${status:-不明} です。完走を待ちます (上限 ${TEST_WAIT_DEADLINE} 秒)"
      wait_run "$run_id" "$name" "$TEST_WAIT_DEADLINE"
      conclusion="$RUN_CONCLUSION"
    fi
    [ "$conclusion" = "success" ] ||
      fail "$name (run $run_id) が success ではありません: ${conclusion:-不明}。gh run view $run_id --log-failed で確認し、dev で直してから再実行してください"
    log "$name (run $run_id) は success です"
  done
}

# $1=run_id。release の run の conclusion (RUN_CONCLUSION) が success でなければ、回し直しの
# 案内を出して止める (script は run を回し直さない)
require_release_success() {
  local run_id="$1"
  [ "$RUN_CONCLUSION" != "cancelled" ] ||
    fail "release の run $run_id が cancelled です (main の ff と tag $VERSION の push は済んでいます)。\`gh run rerun $run_id\` で回し直し、完走後に \`just ship-prod\` を再実行すると Release を確かめ直します"
  [ "$RUN_CONCLUSION" = "success" ] ||
    fail "release の run $run_id が success ではありません: ${RUN_CONCLUSION:-不明} (main の ff と tag $VERSION の push は済んでいます)。gh run view $run_id --log-failed で確認してください。一部の job だけの失敗は \`gh run rerun $run_id --failed\` で再実行できます (成功した job は回し直しません)。完走後に \`just ship-prod\` を再実行すると Release を確かめ直します"
}

# asset の数を確かめる (release の job が Release を作り終えたことの確認)
verify_release_assets() {
  local count
  count="$(gh_retry release view "$VERSION" --json assets --jq '.assets | length')" ||
    fail "Release $VERSION を取得できません。gh release view $VERSION で確認してください"
  [ "$count" = "$EXPECTED_ASSETS" ] ||
    fail "Release $VERSION の asset が $count 個です (期待は $EXPECTED_ASSETS 個)。release の run の失敗 job を \`gh run rerun <run-id> --failed\` で再実行してください"
  log "Release $VERSION はあり、asset は $EXPECTED_ASSETS 個です"
}

# tag 済みの版の Release を確かめ直す。asset の数だけでは、asset が出来た後の job (publish 等) の
# 失敗を見落とすので、tag の commit の release の run の結果も見る。run が残っていない
# (保持期限切れ) ときだけ、asset の確認だけにする
verify_release() {
  local tag_commit out run_id status
  tag_commit="$(git rev-parse --verify --quiet "refs/tags/$VERSION^{commit}")" ||
    fail "tag $VERSION が手元にありません。\`git fetch --tags origin\` の結果を確認してください"
  out="$(latest_run "$RELEASE_WORKFLOW" "$tag_commit" --event=push)" ||
    fail "release の run の取得に失敗しました (gh が 3 回続けて失敗。host の gh 認証を確認してください)"
  read -r run_id status RUN_CONCLUSION <<EOF
$out
EOF
  if [ -z "$run_id" ] || [ "$run_id" = "null" ]; then
    log "release の run が $(short "$tag_commit") に残っていません (保持期限切れ)。asset の確認だけ行います"
  else
    if [ "$status" != "completed" ]; then
      wait_run "$run_id" "release" "$VERIFY_RUN_DEADLINE"
    fi
    require_release_success "$run_id"
    log "release (run $run_id) は success です"
  fi
  verify_release_assets
}

# --- 昇格 --------------------------------------------------------------------

# origin/main を SHA へ ff する。.git は host と VM で共有なので、VM 向けの pre-push hook が
# host でも走りうる。押す SHA は dev への push 時に hook を通り CI も検証済みなので --no-verify
main_ff() {
  if [ "$FF_NEEDED" != 1 ]; then
    return 0
  fi
  run git push --no-verify origin "$SHA:refs/heads/main" ||
    fail "origin/main への ff push が失敗しました。CI は green で、未了なのは main の ff (とリリース) です。原因を直したら \`just ship-prod\` を再実行してください ('cannot lock ref' は別の push と重なっただけなので、そのまま再実行で通ります)"
  [ -n "$DRY_RUN" ] || log "origin/main を $(short "$SHA") へ ff しました"
}

# main worktree の checkout を SHA へ追随させる。HEAD が SHA を既に含むなら何もしない
checkout_follow() {
  git merge-base --is-ancestor "$SHA" HEAD && return 0
  run git merge --ff-only "$SHA" >/dev/null
  [ -n "$DRY_RUN" ] || log "main worktree の checkout を $(short "$SHA") へ進めました"
}

# SHA の release の run の id を並べる (取得できなければ空)
release_run_ids() {
  gh run list --workflow="$RELEASE_WORKFLOW" --commit="$SHA" --event=push -L 10 \
    --json databaseId --jq '.[].databaseId' 2>/dev/null || true
}

# $1=tag の push より前からある release の run の id (空白・改行区切り)。新しい run の id を返す
find_release_run() {
  local existing="$1" id old known
  for id in $(release_run_ids); do
    known=0
    for old in $existing; do
      [ "$old" = "$id" ] && known=1
    done
    if [ "$known" = 0 ]; then
      echo "$id"
      return 0
    fi
  done
}

# tag を打って push し、release の run の完走と asset を確認する。tag が手元にだけある
# (前回の push が失敗した) 場合は、SHA を指していることを確かめて push からやり直す
release() {
  local existing run_id="" waited=0 local_tag url
  if local_tag="$(git rev-parse --verify --quiet "refs/tags/$VERSION^{commit}")"; then
    [ "$local_tag" = "$SHA" ] ||
      fail "手元の tag $VERSION が $(short "$local_tag") を指しています (昇格対象は $(short "$SHA"))。origin には無い tag です。\`git tag -d $VERSION\` で消すか、対象の sha を確認してください"
    log "手元にある tag $VERSION ($(short "$SHA")) を使います (前回の push のやり直し)"
  else
    run git tag -a "$VERSION" -m "$VERSION" "$SHA"
  fi
  existing="$(release_run_ids)"
  run git push --no-verify origin "refs/tags/$VERSION" ||
    fail "tag $VERSION の push が失敗しました。main の ff は済んでいます。原因を直して \`just ship-prod\` を再実行してください (手元の tag はそのまま使われます)"
  if [ -n "$DRY_RUN" ]; then
    log "(dry-run) release の run の完走と asset $EXPECTED_ASSETS 個を確認します"
    return 0
  fi
  log "tag $VERSION を push しました"
  while :; do
    run_id="$(find_release_run "$existing")"
    [ -n "$run_id" ] && break
    [ "$waited" -lt "$RELEASE_RUN_DEADLINE" ] || break
    sleep 5
    waited=$((waited + 5))
  done
  [ -n "$run_id" ] ||
    fail "release の run が見つかりません (main の ff と tag $VERSION の push は済んでいます)。gh run list --workflow $RELEASE_WORKFLOW で確認してください (workflow が無効になっていないか: gh workflow list --all)。run が完走した後に \`just ship-prod\` を再実行すると Release を確かめ直します"
  wait_run "$run_id" "release" "$VERIFY_RUN_DEADLINE"
  require_release_success "$run_id"
  verify_release_assets
  url="$(gh_retry release view "$VERSION" --json url --jq .url || true)"
  log "リリース完了: $VERSION ($(short "$SHA"))${url:+  $url}"
  if [ -n "$RELEASE_DONE_NOTE" ]; then
    log "$RELEASE_DONE_NOTE"
  fi
}

prod_phase() {
  resolve_prod_sha
  resolve_release
  prod_announce
  if [ "$FF_NEEDED" != 1 ] && [ "$RELEASE_ACTION" = "none" ]; then
    checkout_follow
    log "昇格するものはありません (origin/main は $(short "$SHA") を含み、$VERSION は tag 済みです)。Release を確かめ直します"
    verify_release
    return 0
  fi
  if [ "$RELEASE_ACTION" = "tag" ]; then
    ship_confirm
  fi
  # ff が要らないリリース (main に入っている commit に tag を打つ) でも CI を検証する。
  # main に入っていることは、その commit 自体の CI の成功を意味しない (まとめて昇格した途中の commit)
  verify_ci
  main_ff
  checkout_follow
  # tag 済みの版は、ff だけの昇格でも Release を確かめ直す (release の run が落ちたまま
  # dev が進んだ後の再実行で、失敗を見落とさない)
  if [ "$RELEASE_ACTION" = "tag" ]; then
    release
  else
    verify_release
  fi
  log "昇格完了: $(short "$SHA") (main$([ "$RELEASE_ACTION" = "tag" ] && echo " / リリース $VERSION" || true))"
}

case "$MODE" in
prod)
  require_main_worktree
  git fetch --quiet --tags origin
  require_current_ship
  prod_phase
  ;;
*)
  fail "未知のサブコマンドです: $MODE (prod)"
  ;;
esac
