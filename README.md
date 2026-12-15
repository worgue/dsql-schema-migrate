# dsql-schema-migrate

Aurora DSQL 向けスキーマ管理ツール（psqldef diff + DSQL 方言変換 + 自前 applier）。

Aurora DSQL は「PostgreSQL 互換」だが、`CREATE INDEX ASYNC`・1 トランザクション 1 DDL・
制約付き `ADD COLUMN` 不可・外部キーの追加は `NOT VALID` + 非同期の検証のみ、など
通常の PG と異なる制約が多く、
既存のマイグレーションツールがそのまま使えない。dsql-schema-migrate は
[psqldef](https://github.com/sqldef/sqldef) を **diff エンジンとしてのみ**使い、
適用は 1 文ずつ autocommit の自前 applier で行うことでこの制約に適合する。

## 仕組み

- 信頼の源は `schema.sql`（素の PG 方言。psqldef export の正規形で管理する）
- **diff 生成**: `migrations/` をローカル PostgreSQL の scratch DB に再生（baseline）し、
  `psqldef --dry-run` の出力を DSQL 方言へ機械変換する。変換できない文
  （制約付き ADD COLUMN、UNIQUE / PRIMARY KEY の ADD CONSTRAINT、列の型の変更・`SET NOT NULL` 等）は
  fail-loud で止まるので手書きに切り替える。外部キーと CHECK の `ADD CONSTRAINT` は `NOT VALID` +
  `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT` の 2 文に変換する（[外部キー](#外部キー)・
  [CHECK と列の変更](#check-と列の変更)）。
  「DSQL がその文を受け付けるか」の判定は AWS 公式の
  [dsql-lint](https://github.com/awslabs/aurora-dsql-tools/tree/main/dsql-lint) に任せている
  （SERIAL・配列型・COLLATE・index の `DESC` / `USING gin` 等はここで止まる）。dsql-lint の
  `--fix` 相当の書き換えは使わず、意味を変えないもの（index の `ASYNC` 化・`USING btree` の除去・
  外部キーと CHECK の `NOT VALID`）だけを psqldef の表記のまま行う
  `DROP CONSTRAINT` は baseline の catalog で制約の種別を確認し、DSQL で drop できると
  実測済みの CHECK / UNIQUE / FOREIGN KEY 制約だけ通す（PRIMARY KEY は DSQL が拒否するため止める）
- **適用**: applier が `migrations/*.sql` を 1 文ずつ autocommit で実行する
  （適用履歴は `schema_migrations` テーブル）。ローカル PG へは `CREATE INDEX ASYNC` を
  同期 `CREATE INDEX` に、`ALTER TABLE ASYNC ... VALIDATE CONSTRAINT` を同期の VALIDATE に変換して
  適用するため、テスト DB 構築と本番適用が同一コードになる
- baseline を「migrations/ の再生結果」にしているため、migrations と schema.sql の
  不整合は diff のたびに検査される

## 導入

lib + bin 両対応。推奨は **git 依存 + 薄い bin**（テストから applier を lib として使う場合、
CLI と lib のバージョンが Cargo.toml の 1 行で常に一致する）:

```toml
# Cargo.toml
[dependencies]
dsql-schema-migrate = { git = "https://github.com/worgue/dsql-schema-migrate.git", rev = "<rev>" }
```

```rust
// src/bin/dsql_schema_migrate.rs
fn main() -> anyhow::Result<()> {
    dsql_schema_migrate::run_cli()
}
```

バイナリだけ欲しい場合は GitHub Releases のビルド済み binary を使う (tag `X.Y.Z` ごとに
`x86_64-unknown-linux-gnu` / `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl` /
`aarch64-apple-darwin` の tar.gz と sha256 を置いている。リリース手順は
[docs/releasing.md](docs/releasing.md)):

```sh
ver=X.Y.Z target=x86_64-unknown-linux-musl
curl -sSL -o /tmp/dsm.tar.gz \
  https://github.com/worgue/dsql-schema-migrate/releases/download/${ver}/dsql-schema-migrate-${target}.tar.gz
tar xzf /tmp/dsm.tar.gz -C /tmp
install -m 755 /tmp/dsql-schema-migrate-${target}/dsql-schema-migrate ~/.local/bin/
```

ソースからビルドする場合は `cargo install` でも導入できる (`--rev` の代わりに `--tag X.Y.Z` も可):

```sh
cargo install --locked --git https://github.com/worgue/dsql-schema-migrate.git --tag X.Y.Z dsql-schema-migrate
```

前提ツール: psqldef（diff / export に使用。version pin での導入を推奨）と
ローカル PostgreSQL（scratch / lab DB 用）:

```sh
version="v3.11.13"
arch=$(uname -m | sed 's/aarch64/arm64/; s/x86_64/amd64/')
curl -sL "https://github.com/sqldef/sqldef/releases/download/${version}/psqldef_linux_${arch}.tar.gz" \
  | tar xz -C ~/.local/bin psqldef
```

lib として使う場合のクレート名は `dsql_schema_migrate`。

## コマンド

| コマンド | 入力 | 出力 |
|---|---|---|
| `diff <name>` | schema.sql + migrations/ + ローカル PG | `migrations/<ts>_<name>.sql`（DSQL 方言） |
| `apply` | migrations/ + 接続先 env | 適用ログ（DB の `schema_migrations` 更新） |
| `lint` | migrations/ | dsql-lint の指摘の一覧（手書きの migration の検査。指摘があれば exit 1） |
| `rename-table <old> <new>` | migrations/ + ローカル PG | `migrations/<ts>_rename_<old>_to_<new>.sql`（RENAME 形） |
| `rebuild-lab` | schema.sql + ローカル PG | lab DB（entity 生成用） |
| `export` | 接続先（lab または `--dsql`） | 正規形スキーマ（`--check` でドリフト検査） |
| `status` | 接続先 env | `schema_migrations` / `sys.jobs`（非同期ジョブ）/ 未検証の外部キー・CHECK |

接続先は環境変数で解決する: `DATABASE_URL`（直接 URL）>
`DSQL_HOST`（IAM 認証。`DSQL_USER` 既定 `admin`、リージョンは `AWS_REGION` 既定
`ap-northeast-1`）。IAM トークンは接続のたびに生成し、キャッシュしない。

## 典型的なワークフロー

1. `schema.sql` を編集する（SERIAL は書かない。DSQL が受け付けない。外部キーの書き方は
   [外部キー](#外部キー)）
2. `dsql-schema-migrate diff <name>` — baseline（migrations/ の再生結果）との差分から
   `migrations/<ts>_<name>.sql` が生成される。機械変換できない変更は fail-loud で
   止まるので、テーブル再作成パターン（新テーブル → データコピー → リネーム）を
   手書きする。破壊的変更（DROP TABLE・列の削除等）は既定でエラー。意図したものだけ `--enable-drop` を付ける
   （CHECK / UNIQUE / FOREIGN KEY 制約の `DROP CONSTRAINT` はデータ喪失がないため、ゲートなしで
   生成される）
3. 生成された migration をレビューする（runner への登録作業は不要。migrations/
   ディレクトリが正）。migration を手書きしたときは `dsql-schema-migrate lint` で、DSQL が
   受け付けない文が無いかを先に確かめられる（[手書きの migration の検査](#手書きの-migration-の検査)）
4. `DSQL_HOST=<endpoint> dsql-schema-migrate apply` で適用（外部キー・CHECK の検証ジョブは完了まで待つ）
   → `status` で ASYNC index ジョブと未検証の制約を確認 → `export --dsql --check` でドリフト検査
5. entity 生成が要るプロジェクトは `rebuild-lab` で lab DB を再構築してから生成する

### 外部キー

DSQL は 2026-08-26 に外部キー、2026-09-17 に partial index に対応した。partial index
（`CREATE [UNIQUE] INDEX ... WHERE ...`）は他の index と同じく `CREATE INDEX ASYNC` になる。
外部キーは次の形で扱う（以下の DSQL の挙動は 2026-12-13 に実測）。

**schema.sql での書き方**: psqldef export の正規形どおり、すべての表・index の後ろに、
名前付きの `ALTER TABLE ONLY` で 1 文ずつ書く（`ON UPDATE` / `ON DELETE` は `NO ACTION` でも書く。
`export --write` の出力がこの形）:

```sql
ALTER TABLE ONLY "public"."child" ADD CONSTRAINT "child_parent_id_fkey" FOREIGN KEY ("parent_id") REFERENCES "public"."parent" ("id") ON UPDATE NO ACTION ON DELETE CASCADE;
```

- 外部キーを末尾に置くのは、`rebuild-lab` が schema.sql を上から実行するため（psqldef の export は
  外部キーを表の直後に出すので、参照先の表より前に来ることがある。正規化が末尾へ移す）
- 新しい表の CREATE TABLE の中に書いた外部キー（列の `REFERENCES` / `CONSTRAINT ... FOREIGN KEY`）も
  変換は通るが、正規形ではないので `export --check` が違いを出す。相互に参照する表は
  CREATE TABLE の中には書けない
- **既存の表**の列に `REFERENCES` を書き足すと、psqldef が名前の無い `ADD FOREIGN KEY` を出すので
  `diff` が止まる。上の名前付きの形で書く（列の追加と同時でもよい。`ADD COLUMN` → 外部キーの順に出る）
- `MATCH FULL` 等と `ON DELETE SET NULL (列)` / `SET DEFAULT (列)` は止める（DSQL では通るが、
  psqldef の export に出ないので `export --check` が違いを検出できない）

**diff の出力**: 外部キー 1 つが 2 文になる。DSQL は `NOT VALID` なしの `ADD CONSTRAINT` と、
`ASYNC` なしの `VALIDATE CONSTRAINT` を拒否する:

```sql
ALTER TABLE ONLY "public"."child" ADD CONSTRAINT "child_parent_id_fkey" FOREIGN KEY ("parent_id") REFERENCES "public"."parent" ("id") ON UPDATE NO ACTION ON DELETE CASCADE NOT VALID;

ALTER TABLE ASYNC "public"."child" VALIDATE CONSTRAINT "child_parent_id_fkey";
```

1 文目の時点から新しい行・更新は検査される。2 文目は既存の行を検証するジョブを投げる。

**apply**:

- `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT`（手書きのものも含む）は、`sys.jobs` を見てジョブの完了まで
  待つ（空の表でも 5〜10 秒。待ち時間に上限は無く、30 秒ごとに stderr に 1 行出す）。index の
  `CREATE INDEX ASYNC` は従来どおり待たない
- 違反する行があるとジョブが失敗し、`sys.jobs.details`（違反の内容）を付けて apply が止まる。
  制約は NOT VALID のまま残る（新しい行は検査される）。行を直して `apply` を再実行すると、
  VALIDATE からやり直す。検証中に中断して再実行しても、検証のジョブがもう 1 つ投げられるだけで害はない
- 同じ migration で作った `CREATE UNIQUE INDEX ASYNC` の列を参照する外部キーは、index のジョブが
  終わるまで DSQL が `42830` で拒否する。このときだけ、未完了の index 作成ジョブをすべて待って
  同じ文を 1 回撃ち直す
- `ADD CONSTRAINT ... NOT VALID` が成功した直後・進捗の記録前にプロセスが落ちると、再実行は
  「制約が既にある」で止まる（1 文だけ再実行されうる既知の制約）。そのときは残った制約を手で
  `ALTER TABLE ... DROP CONSTRAINT <name>` してから `apply` を再実行する
- `status` は未検証（NOT VALID）の外部キーを一覧する（検証済みかどうかは export に出ないので、
  `export --check` では分からない）

**変更と削除**:

- 外部キーの削除は `DROP CONSTRAINT`。参照先だった UNIQUE index を同じ diff で消す場合も、
  外部キーの DROP が先に出る
- 動作（`ON DELETE` 等）の変更は `DROP CONSTRAINT` → `ADD CONSTRAINT ... NOT VALID` → 検証の 3 文になる。
  DROP から ADD までの間は検査が切れる
- 他の表から参照されている表を手書きで再作成（新テーブル → データコピー → リネーム）するときは、
  参照元の外部キーを先に `DROP CONSTRAINT` し、再作成の後で付け直す（参照されている表の
  `DROP TABLE` は DSQL が拒否する）

### CHECK と列の変更

既存の表への次の変更は、`diff` が機械変換する（DSQL の挙動は 2026-12-15 に実測）。

- **CHECK の追加**: 外部キーと同じく `ADD CONSTRAINT <name> CHECK (...) NOT VALID` と
  `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT <name>` の 2 文になり、apply が検証ジョブの完了まで待つ
  （DSQL は `NOT VALID` なしの追加を拒否する）。違反する行があると apply が止まり、制約は NOT VALID の
  まま残る（`status` に出る。`export --dsql --check` でも `NOT VALID` 付きの違いとして出る）。
  CHECK の式の変更は `DROP CONSTRAINT` → 追加 → 検証の 3 文になる。schema.sql には名前付きで書く
  （psqldef の export は、1 列だけを見る CHECK を列の定義の中に
  `"code" text CONSTRAINT child_code_check CHECK (...)` の形で出す。`export --write` の出力に合わせる）。
  名前の無い CHECK（`ADD CHECK`）は止まる
- **既定値の設定・変更・解除**（`ALTER COLUMN ... SET DEFAULT` / `DROP DEFAULT`）と
  **NOT NULL の解除**（`DROP NOT NULL`）: そのまま 1 文で出る。`SET NOT NULL` と列の型の変更は
  DSQL が拒否するので止まる（テーブル再作成パターンで手書きする）
- **列の削除**（`DROP COLUMN`）: データを失うので `--enable-drop` が要る。列に掛かる index は
  `DROP INDEX` が先に出て、列だけを見る CHECK は列と一緒に落ちる。主キーの列は DSQL が落とせない
  （主キーの `DROP CONSTRAINT` で `diff` が止まる）

### 手書きの migration の検査

`dsql-schema-migrate lint` は、`migrations/` のすべての文を dsql-lint にかけ、DSQL が受け付けない
見込みの文（同期の `CREATE INDEX`、`NOT VALID` なしの `ADD CONSTRAINT`、`SET NOT NULL` 等）を一覧する。
DB には接続しない。指摘があれば exit 1 なので CI に入れられる。

- `diff` が生成した文は生成の時点で同じ検査を通っているので、対象は実質、手書きした migration
- `apply` はこの検査を行わない（dsql-lint の誤検知で適用が止まらないようにするため）。誤検知と
  分かっている指摘は、そのまま `apply` してよい
- dsql-lint 0.2.22 は `ALTER INDEX ... RENAME TO` を非対応と判定するが、DSQL は受け付ける
  （`rename-table` が生成する形）。この指摘は `lint` が除いている

### テーブルの rename

psqldef の diff はテーブル rename を DROP TABLE + CREATE TABLE と見るため、rename は
`diff` では作れない（データが失われる）。代わりに `rename-table` が baseline（migrations/ の
再生結果）の catalog から **RENAME 形**の migration を機械生成する:

```sh
dsql-schema-migrate rename-table items things   # --table-schema で public 以外も可
```

生成される文（DSQL で通ることを 2026-11-04 に sandbox クラスターで実測した順）:

1. `ALTER TABLE "public"."items" RENAME TO "things"`
2. PRIMARY KEY / UNIQUE / FOREIGN KEY 制約の
   `ALTER TABLE "public"."things" RENAME CONSTRAINT "items_pkey" TO "things_pkey"`
   （PK / UNIQUE は背後の index 名も追随する。外部キーの RENAME CONSTRAINT は 2026-12-13 に実測）
3. 残る index の `ALTER INDEX "public"."items_status_idx" RENAME TO "things_status_idx"`

名前の追従は「`<old>_` で始まる名前の prefix を `<new>_` に置き換える」規則だけ
（PG / psqldef の自動命名と同じ形）。規則に合わない名前はそのまま残し、ファイル先頭の
コメントに列挙する。**CHECK 制約は名前を変えない**（CHECK の `RENAME CONSTRAINT` は DSQL で
未実測。per-table の名前空間なので衝突しない）。生成する名前が baseline に既にあれば止まる
（ファイルは残さない）。

他の表の外部キーから参照されている表も rename できる（参照は新しい名前に追随する）。参照元の
外部キーには文を出さず、ファイル先頭の注記に「schema.sql の `REFERENCES` を新名に直す」と列挙する。

生成後は schema.sql の該当テーブル・制約・index の名前を新名に直し（注記で「そのまま」と
した名前は旧名のまま）、`diff` で**差分なし**になることを確認してから `apply` する。
列の変更を伴う rename は従来どおり手書き（テーブル再作成パターン）。

途中で apply が失敗しても、文単位チェックポイントにより再実行は失敗した文から再開する
（先頭からのやり直しで `already exists` に詰まらない）。DSQL の OCC 競合（`OC001`
schema has been updated by another transaction 等。新しいクラスターに多数の
`CREATE TABLE` / `CREATE INDEX ASYNC` を続けて流す初回 bootstrap で、ASYNC index ジョブの
schema 更新と次の DDL が衝突して起きる）は、失敗した文だけを指数バックオフで自動再試行する
（最大 6 回・合計約 12 秒。stderr に再試行ログを出す）。それでも解消しなければ再開の案内付きで止まる。

## テストからの利用

テスト DB 構築に applier を lib として使うと、本番適用と同一コードでスキーマが立つ:

```rust
let migrations = dsql_schema_migrate::applier::load_migrations(Path::new("migrations"))?;
dsql_schema_migrate::applier::apply_migrations(
    &db,
    &migrations,
    &dsql_schema_migrate::applier::ApplyOptions { is_dsql: false, record_history: false },
).await?;
```

## 開発

`just fmt` / `just lint` (clippy `-D warnings`) / `just test` を通す。unit test は
ローカル PostgreSQL なしで動く。`diff` の結合テスト（`tests/`）と applier の DB テスト
（チェックポイント再開・OCC 再試行・検証ジョブの待ち）はローカル PG（`diff` は PATH の psqldef も）が要るため、
`DSQL_SCHEMA_TEST_PG_HOST`（例: `127.0.0.1`。ユーザーは `DSQL_SCHEMA_TEST_PG_USER`、
既定 `postgres`）を設定したときだけ走り、未設定なら skip する。CI では PostgreSQL service を立てて
必ず走らせている。ビルドを伴う cargo は just のレシピ（または `scripts/vm-cargo.sh`）経由で回す
（forge VM では 1 本ずつ・メモリと実行時間の上限つきで走る。CI と host ではそのまま cargo を呼ぶ）。

開発 VM（Ubuntu）でローカルに走らせる手順（結合テストと `diff` の実機確認用）:

```sh
# PostgreSQL 16 を入れ、TCP (127.0.0.1) をパスワードなし (trust) で受けるようにする
sudo apt-get install -y postgresql
sudo sed -i 's|^\(host\s\+all\s\+all\s\+127.0.0.1/32\s\+\)scram-sha-256|\1trust|' /etc/postgresql/16/main/pg_hba.conf
sudo pg_ctlcluster 16 main reload   # 停止していれば start

# psqldef (sqldef) のリリース tarball を PATH に置く (version は CI の ci.yml と揃える)
curl -sSL -o /tmp/psqldef.tar.gz \
  https://github.com/sqldef/sqldef/releases/download/v3.11.26/psqldef_linux_amd64.tar.gz
tar xzf /tmp/psqldef.tar.gz -C /tmp psqldef && install -m 755 /tmp/psqldef ~/.local/bin/psqldef

DSQL_SCHEMA_TEST_PG_HOST=127.0.0.1 just test
```

配布 binary（`release.yml` の musl 静的ビルド）をローカルで再現する手順。aws-lc-sys の C ビルドが
入るが、`musl-tools`（musl-gcc）と `cmake` があれば特別な `CC` 指定なしで通る。VM の arch と同じ
target しかリンクできない（arm64 VM なら `aarch64-unknown-linux-musl`。x86_64 向けは GHA 側で確認）:

```sh
sudo apt-get install -y musl-tools cmake
rustup target add aarch64-unknown-linux-musl     # x86_64 の VM なら x86_64-unknown-linux-musl
scripts/vm-cargo.sh build --release --locked --target aarch64-unknown-linux-musl
target/aarch64-unknown-linux-musl/release/dsql-schema-migrate --version
```

DSQL 固有の挙動（DDL が通るか等）は、この repo の dev 環境（AWS）に使い捨てのクラスターを作って
実測し、終わったら消す（`aws dsql create-cluster` / `delete-cluster`）。結果はコード内コメントと
CHANGELOG に「何日に実測」として残す（エンドポイント等の固有情報は書かない）。

## License

MIT
