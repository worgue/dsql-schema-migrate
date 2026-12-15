# Changelog

変更を入れたら必ず `[Unreleased]` に書き、破壊的変更は **破壊的** と明記して
Cargo.toml の version を上げること（semver。1.0 未満は minor が breaking の扱い）。
消費側は rev / tag pin なので、進める判断材料はこのファイルと git log になる。
リリース時に `[Unreleased]` を `[X.Y.Z](…/releases/tag/X.Y.Z) - 日付` の節へ確定し、
`release.yml` がその節を GitHub Release の本文にする（手順は docs/releasing.md）。

## [Unreleased]

## [0.5.0](https://github.com/worgue/dsql-schema-migrate/releases/tag/0.5.0) - 2026-12-15

- feature: 既存の表への CHECK の追加・列の削除・既定値と NOT NULL の変更を `diff` が機械変換する
  (DSQL は 2026-07-06 と 2026-08-03 に対応した。これまでは止まり、テーブル再作成パターンの手書きが
  要った)。DSQL の挙動は 2026-12-15 に使い捨てのクラスターで実測し、CLI で diff → apply → status →
  `export --dsql --check` を通しで確かめた (psqldef は v3.11.26)
  - CHECK の追加: `ALTER TABLE ... ADD CONSTRAINT <name> CHECK (...)` を、外部キーと同じく
    `... NOT VALID` と `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT <name>` の 2 文に変換する
    (DSQL は `NOT VALID` なしの追加を拒否する)。apply は検証ジョブの完了まで待ち、違反する行があると
    止まる。名前の無い `ADD CHECK`・`NOT VALID` 付きは止める
  - `ALTER COLUMN ... SET DEFAULT` / `DROP DEFAULT` / `DROP NOT NULL` を通す。`SET NOT NULL` と
    列の型の変更は DSQL が拒否するので、これまでどおり止まる
  - `ALTER TABLE ... DROP COLUMN` を通す。データを失うので `--enable-drop` が要る (psqldef が
    `--enable-drop` なしでは出さない)。主キーの列は DSQL が落とせず、主キーの `DROP CONSTRAINT` で止まる
  - `status`: 未検証 (NOT VALID) の制約の一覧に CHECK も出す
  - lib: `dsqlize::dsqlize` / `dsqlize_with_baseline` の出力は、CHECK の追加 1 文につき 2 文になる
- feature: `lint` サブコマンドを追加。`migrations/` のすべての文を dsql-lint にかけ、DSQL が
  受け付けない見込みの文を一覧する (手書きの migration の検査用。DB に接続しない。指摘があれば exit 1)。
  `apply` はこの検査を行わない (誤検知で適用が止まらないようにするため)。dsql-lint 0.2.22 の誤検知と
  分かっている `ALTER INDEX ... RENAME TO` (DSQL は受け付ける。`rename-table` が生成する形) は除く。
  lib: `dsqlize::lint_migration` / `LintFinding`、`applier::statement_head` を追加

- feature: `diff` の「DSQL がその文を受け付けるか」の判定を、AWS 公式の
  [dsql-lint](https://github.com/awslabs/aurora-dsql-tools/tree/main/dsql-lint) (0.2.22 に固定) に移した。
  dsql-lint の判定が DSQL の実機と合うことは 2026-12-14 に使い捨てのクラスターで実測した
  - **これまで通っていた形の変換結果は変わらない** (index の `ASYNC` 化・`USING btree` の除去・外部キーの
    `NOT VALID` + 検証の 2 文。psqldef の表記のまま文字列で置換する)。dsql-lint の `--fix` 相当の
    書き換えは使わない (文を書き出し直すので表記が変わり、`DESC` を黙って外すなど意味の変わる書き換えも
    行うため)
  - 新しく `diff` で止まる形 (どれも DSQL が拒否する。これまでは migration に出て `apply` で失敗していた):
    index の `DESC` / `ASC`・`USING gin` などの btree 以外・`CONCURRENTLY`、CREATE TABLE の配列型・
    COLLATE・一時表・パーティションなど dsql-lint が指摘するもの、ADD COLUMN の COLLATE。
    dsql-lint が解釈できない文も止まる (誤検知なら migration を手書きする)
  - `CREATE INDEX ASYNC` と書かれた文に `ASYNC` を重ねて付けなくなった
  - SERIAL と、NOT NULL / DEFAULT / REFERENCES 付きの ADD COLUMN は、自前の検査から dsql-lint の判定に
    替わった (止まることは同じ。エラーの文面は dsql-lint の英文 + 誘導になる)。dsql-lint が見逃す
    UNIQUE / PRIMARY KEY / CHECK 付きの ADD COLUMN (DSQL は拒否する。同日に実測) と、nextval() の
    既定値は自前の検査で止め続ける
  - lib: 公開 API の型は変わらない。依存に `dsql-lint` が増える

- feature: 外部キーと partial index に対応 (消費側プロジェクトからの依頼。DSQL は 2026-08-26 に外部キー、
  2026-09-17 に partial index に対応した)。DSQL の挙動は 2026-12-13 に使い捨てのクラスターで実測し、
  CLI で apply → status → `export --dsql --check` → 変更・削除 → rename-table を通しで確かめた
  (psqldef は v3.11.26)
  - `diff`: 名前付きの `ALTER TABLE ONLY ... ADD CONSTRAINT <name> FOREIGN KEY ...` を、
    `... NOT VALID` と `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT <name>` の 2 文に変換する
    (DSQL は `NOT VALID` なしの追加と `ASYNC` なしの検証を拒否する)。新しい表の CREATE TABLE の中の
    外部キーも通す。外部キーの `DROP CONSTRAINT` を通す。止める形: 名前の無い `ADD FOREIGN KEY`
    (既存の表の列に `REFERENCES` を書き足した場合)、`NOT VALID` 付き、`MATCH ...`、
    `SET NULL (列)` / `SET DEFAULT (列)` (後の 2 つは psqldef の export に出ない)
  - `apply`: DSQL では `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT` のジョブを完了まで待つ。失敗は
    `sys.jobs.details` を付けて止まり、行を直して再実行すると VALIDATE からやり直す。作成中の
    `CREATE UNIQUE INDEX ASYNC` を参照して `42830` で拒否された文は、index 作成ジョブの完了を待って
    1 回だけ撃ち直す。ローカル PG への再生では `ALTER TABLE ASYNC` の `ASYNC` を外す
  - `export`: 正規形で外部キーをすべての表・index の後ろへ移す (schema.sql を上から実行できる順。
    `rebuild-lab` が通る)。**外部キーの無い schema の出力は変わらない**
  - `rename-table`: 外部キーの名前も `<old>_` → `<new>_` で追従する。他の表から参照されている表は、
    参照元の外部キーを注記に出す (参照は rename に追随する)
  - `status`: `sys.jobs` をジョブの種類ごとに出し、未検証 (NOT VALID) の外部キーを一覧する
  - lib: `dsqlize::dsqlize` / `dsqlize_with_baseline` の出力は、外部キー 1 文につき 2 文になる
    (型は同じ)。`dsqlize::check_drop_constraint_type` が `f` を通す。`applier::is_async_validate` /
    `wait_for_job`、`rename::load_referencing_foreign_keys` / `referencing_notes` を追加
  - 既知の制約: `ADD CONSTRAINT ... NOT VALID` の成功直後・進捗の記録前にプロセスが落ちると、
    再実行は「制約が既にある」で止まる (残った制約を手で DROP して再実行する。README の「外部キー」)

- chore: この repo の開発環境から DSQL の実機を使えるようにした。DDL の可否などの実測は、使い捨ての
  クラスターで行う。crate と CLI の挙動に変更はない
- chore: 開発用のビルドの回し方を変更。just のレシピ (`build` / `test` / `lint` / `target-gc`) は
  cargo を `scripts/vm-cargo.sh` 経由で呼び、forge VM の中では 1 本ずつ・メモリと実行時間の上限つきで
  走らせる (CI と host ではそのまま cargo を呼ぶ)。`scripts/ship.sh` を共通の参照実装の写しに
  置き換え、repo 固有の値を `scripts/ship.conf` に移した (`just ship-prod` の挙動は同じ)。
  crate と CLI の挙動に変更はない
- chore: リリースの流れを変更。main の ff と tag の push を、op が host で実行する
  `just ship-prod` (`scripts/ship.sh`) にまとめた (deploy の代わりにリリースする prod 昇格)。
  今後の tag は main の先端と同じ commit に付く。crate と CLI の挙動に変更はない
- chore: 過去の commit の文言を直すため、dev と tag `0.1.0`〜`0.4.1` の履歴を書き換えた
  (2026-11-25)。コードの内容は同じだが commit hash が変わったので、git 依存を `rev` で pin
  している消費側は、書き換え後の hash か `tag` に付け替える必要がある。Releases の binary は
  変えていない
- chore: CI に gitleaks による secret 混入の検査を追加 (全履歴を毎回見る)。消費側の API・CLI は
  変わらない
- chore: この repo の開発用の指示書を、agent 共通の正本 `AGENTS_COMMON.md` と、それを import する
  `CLAUDE.md` / `CODEX.md` に分けた。crate と CLI の挙動に変更はない
- chore: commit 時の軽量な検査 (空白・改行の整形と `cargo fmt --check`) を pre-commit で導入
  (`.pre-commit-config.yaml`)。clippy と test は今までどおり CI で回す。crate と CLI の挙動に
  変更はない
- ci: Dependabot (cargo / github-actions。週次) と、その PR を検証して自動 merge する workflow を追加
  (`.github/dependabot.yml` / `.github/workflows/dependabot-auto-merge.yml`)。patch と 1.0 以上の
  minor は `just test` (結合テストを含む) と `just lint` が通れば自動で merge し、major・0.x の
  minor・0.0.x の変更は人が見て merge する。あわせて CI の Rust の cache を workflow の間で共有する
  ようにした。crate の API・CLI・出力に変更はない (自動 merge で `Cargo.lock` が進む)

## [0.4.1](https://github.com/worgue/dsql-schema-migrate/releases/tag/0.4.1) - 2026-11-05

- fix: psqldef v3.11.29 以降で DSQL から export すると、全テーブルの主キーに
  `INCLUDE (<主キー以外の全列>)` が付き `export --dsql --check` が偽ドリフトになる問題を修正
  (kadai からの報告)。DSQL の catalog が主キーを全列 INCLUDE の index として報告するのを、
  新しい psqldef がそのまま書き出すようになったため。`--dsql` の正規化で、INCLUDE が
  ちょうど「主キー以外の全列」の場合だけ除去する (それ以外の INCLUDE はドリフトとして残す。
  ローカル PG からの export には触らない)。旧版 psqldef の出力とも同じ正規形になる

## [0.4.0](https://github.com/worgue/dsql-schema-migrate/releases/tag/0.4.0) - 2026-11-04

- feature: CLI に `rename-table <old> <new>` を追加 (worgue からの依頼。psqldef の diff は
  テーブル rename を DROP + CREATE と見るため、rename は手書きに落ちていた)。baseline
  (migrations/ の再生結果) の catalog から対象テーブルの PK / UNIQUE 制約と index を読み、
  DSQL で通ることが実測済みの RENAME 形 (`ALTER TABLE ... RENAME TO` → PK / UNIQUE の
  `RENAME CONSTRAINT` → 残る index の `ALTER INDEX ... RENAME TO`) だけで
  `migrations/<ts>_rename_<old>_to_<new>.sql` を生成する。名前の追従は `<old>_` prefix の
  置き換え規則のみで、規則外の名前と CHECK 制約 (CHECK の RENAME CONSTRAINT は DSQL で未実測)
  はそのまま残して先頭コメントに注記する。生成名が baseline と衝突する・テーブルが baseline に
  無い・識別子が 63 バイトを超える場合はファイルを残さず止まる。受け入れ条件「出力を
  migrations/ に置き schema.sql を新名に直した `diff` が差分なし」は結合テスト
  (`tests/rename_table.rs`) で担保。公開 API は追加のみ (`rename` module: `plan` / `render` /
  `load_catalog` / `existing_relations` / `quote_ident`)。`--table-schema` で public 以外の
  schema も指定できる

## [0.3.0](https://github.com/worgue/dsql-schema-migrate/releases/tag/0.3.0) - 2026-10-27

- feature: applier が DSQL の OCC 競合 (SQLSTATE `OC000` / `OC001` / `40001`) で失敗した文を
  指数バックオフ (250ms から倍々、上限 4s、最大 6 回 = 合計約 12 秒) で自動再試行する
  (利用 project からの依頼。新しいクラスターへの初回 bootstrap で `CREATE INDEX ASYNC` のジョブが
  schema を更新している最中に次の DDL を出すと `OC001` schema has been updated by another
  transaction で止まっていた)。1 文 1 autocommit なので失敗文は巻き戻っており、同じ文の
  再実行は安全。再試行のたびに stderr へ 1 行出す。上限まで解消しなければ「少し待って再実行
  すると失敗した文から再開する」旨をエラーに含めて止まる。CLI の `apply` は OCC 以外の失敗でも
  同じ再開の案内を付ける。公開 API は追加のみ (`applier::OCC_SQLSTATES` / `OCC_MAX_RETRIES` /
  `occ_backoff` / `is_occ_conflict` / `sqlstate_of`)。`ApplyOptions` は変えていない
- test: applier の DB テストが `DSQL_SCHEMA_TEST_PG_HOST` (+ `_USER`) からも接続先を組めるように
  し、CI の結合テスト job で `cargo test` 全体を走らせる (従来は `diff` の結合テストだけで、
  applier のチェックポイント再開テストは CI で走っていなかった)

## [0.2.0](https://github.com/worgue/dsql-schema-migrate/releases/tag/0.2.0) - 2026-10-23

- feature: CLI に `--version` / `-V` を追加 (Cargo.toml の version を表示)。配布 binary の
  導入確認 (`dsql-schema-migrate --version` が tag と一致するか) に使う

## [0.1.0](https://github.com/worgue/dsql-schema-migrate/releases/tag/0.1.0) - 2026-10-23

- feature: `ALTER TABLE ... DROP CONSTRAINT` を機械変換の対象に追加 (kadai からの依頼。
  CHECK 制約を落としてアプリ層 enum に一本化する定型変更が diff → apply の通常サイクルに乗る)。
  文の形は素通しだが、`diff` が baseline (migrations/ の再生結果) の `pg_constraint` で
  制約の種別を引き、**CHECK (`contype = 'c'`) だけ**通す。PRIMARY KEY / UNIQUE は DSQL で
  drop が通るか未実測のため fail-loud (実測後に allowlist を広げる予定)。baseline に無い
  制約名も fail-loud (migrations と schema.sql の不整合の検出)。`ADD CONSTRAINT` は従来どおり
  fail-loud。`--enable-drop` のゲートには載せない (データ喪失がない)。
  公開 API は追加のみ: `dsqlize::dsqlize_with_baseline(db, statements)` (変換 + catalog 検証) /
  `parse_drop_constraint` / `check_drop_constraint_type`。DB を触らない `dsqlize::dsqlize` は
  従来どおり DROP CONSTRAINT を Err にする (種別を検証できない経路で通さない。lib 利用者は
  `dsqlize_with_baseline` に乗り換えると通る)。機械変換する DROP CONSTRAINT はテーブル名の
  schema 修飾が必須 (psqldef は常に付ける。無修飾を public と見なすと search_path 次第で
  別スキーマの同名制約を落としうるため)
- test: `diff` の結合テスト (`tests/diff_drop_constraint.rs`) を追加。ローカル PG + psqldef が
  要るため `DSQL_SCHEMA_TEST_PG_HOST` を設定したときだけ走る (未設定なら skip)

- 運用: 開発体制を「消費側 VM からの共同編集」から「この repo 専用環境で feedback を
  受けて開発する」形に変更。変更依頼は kadai の dsql-schema-migrate 宛 feedback へ。
  crate の API / CLI には変更なし

- release: tag `X.Y.Z` の push で GitHub Releases にビルド済み binary
  (`x86_64-unknown-linux-gnu` / `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl` /
  `aarch64-apple-darwin` の tar.gz + sha256) を置く `release.yml` を追加 (worgue からの依頼。
  消費側の GHA で `cargo install --git` に 5 分近くかかっていたのを curl 1 本にする)。
  手順は docs/releasing.md。lib として使う側は git 依存を `tag = "X.Y.Z"` で pin できる
- **deps (破壊的)**: `sea-orm` を 1 系から **2 系** (2.0.4) に更新 (利用 project からの依頼。
  消費側の Dependabot が sea-orm 2.0 へ上げると、`applier::apply_migrations(db: &DatabaseConnection, ..)`
  に渡す消費側の `DatabaseConnection` と型が食い違ってコンパイルできなくなるため)。
  公開 API の型は `sea_orm::DatabaseConnection` のまま変わらないが、**sea-orm 1 系に留まる
  消費側はこの rev に進めない** (逆に 2 系へ上げた消費側は進める必要がある)。
  内部では `query_all` / `query_one` に素の `Statement` を渡していた箇所を sea-orm 2.0 の
  `query_all_raw` / `query_one_raw` に改名しただけで、挙動の変更はない。
  同時に sqlx が 0.8 → 0.9 に上がる (Cargo.lock)
- deps: `aws-sdk-dsql` を `default-features = false` + `default-https-client` / `rt-tokio`
  に変更。default の `rustls` feature が legacy TLS スタック (rustls 0.21 /
  rustls-webpki 0.101、既知の脆弱性 advisory あり) を依存に持ち込んでいた。
  消費側も同じ指定にしないと feature unification で legacy スタックが残る点に注意
- **CLI 挙動変更**: `--pg-user` の env を汎用の `USER` から crate 固有の
  `DSQL_SCHEMA_PG_USER` に変更。旧実装は `USER` (VM のログイン名 = `forge` 等) を
  PG ユーザーとして採用してしまい、既定値 `postgres` が事実上機能しなかった
  (消費側が全レシピで `--pg-user postgres` を渡す必要があった)。**`$USER` と PG
  ユーザーが一致する運用に依存していた場合は挙動が変わる** (以後は `postgres` が
  既定。従来どおりログイン名で繋ぐなら `DSQL_SCHEMA_PG_USER=$USER` か `--pg-user`)。
  この変更で消費側の justfile から `--pg-user postgres` の引き回しを外せる
- refactor: 文の分類 (CREATE TABLE / CREATE INDEX / …) を `StatementKind` に一元化。
  transform / normalize_export / target_table が個別に prefix 判定しており、
  判定のズレがそのままバグになる構造だった (上記の偽陰性バグがこの型)
- refactor: `export --check` のドリフトを `std::process::exit(2)` の直呼びから
  `DriftDetected` エラーに変更し、exit code への変換をエントリポイント
  (`run_cli`) に集約。lib のコードがプロセスを殺さなくなる
  (**exit 2 の契約は維持** = CI はそのまま)
- fix: `normalize_export` の運用テーブル除去を「文の対象テーブル名の一致」に修正。
  旧実装は文全体の substring 判定だったため、名前に `schema_migrations` を含むだけの
  別テーブル (例: `user_schema_migrations_log`) や同名カラムを持つテーブルまで黙って
  除去され、ドリフト検査が偽陰性 (ドリフト見逃し) になり得た
- fix: applier が SQL に埋め込む version (ファイル名) をエスケープするように
  (`'` を含むファイル名で文が壊れていた)
- fix: 「履歴の記録 → 進捗行の削除」の境界でクラッシュすると
  `schema_migration_progress` に stale 行が残り続けていた。次回の apply で掃除する
- 防御強化: `dsqlize` の serial 検出を大文字小文字非依存にし、シーケンス展開形
  `nextval()` も fail-loud の対象に追加 (手書き schema.sql の書式が psqldef を
  素通りするケース向け)
- 防御強化: `rebuild-lab` / `diff` の DB 名を識別子 (英字/_ 始まり + 英数字/_) に
  制限 (DROP/CREATE DATABASE への埋め込みのため)
- fix: psqldef 起動失敗のメッセージが消費側に存在しない `just setup-psqldef` を
  案内していた (README の導入手順への案内に変更)
- fix: `normalize_export` が運用テーブル `schema_migration_progress` を除去して
  いなかった (apply 実行済みクラスタへの `export --dsql --check` が必ず偽ドリフトに
  なる。kadai の sandbox 実機で発見)
- 初版。kikiwake の workspace crate からの切り出し
  - `diff`: schema.sql と「migrations/ の再生結果 (baseline)」の差分から
    DSQL 方言の migration を生成 (psqldef --dry-run を機械変換。変換不能は fail-loud)
  - `apply`: migrations/*.sql を 1 文ずつ autocommit で適用。文単位チェックポイント
    (`schema_migration_progress`) により部分失敗から再開できる
  - `rebuild-lab` / `export` (--check でドリフト検査) / `status`
  - lib + bin 両対応。`run_cli()` を呼ぶ薄い bin を消費側に置く想定
