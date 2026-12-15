//! psqldef の出力（素の PG 方言）を DSQL 方言へ機械変換する。
//!
//! 変換できるのは DSQL がサポートする形の DDL だけ。それ以外（制約付き ADD COLUMN、
//! SERIAL 等）は fail-loud でエラーにし、手書き migration
//! （新テーブル作成 → データコピー → リネームのテーブル再作成パターン等）へ切り替えてもらう。
//! 判定は保守的で、疑わしい文は誤検知側に倒す（誤検知なら手書きで通せる）。
//!
//! 「DSQL がその文を受け付けるか」と「どの書き換えが要るか」の判定は、AWS 公式の
//! [dsql-lint](https://github.com/awslabs/aurora-dsql-tools/tree/main/dsql-lint) に任せる
//! （[`lint_gate`]）。この crate が持つのは次だけ:
//!
//! - 機械変換する文の種別の allowlist（[`StatementKind`]。dsql-lint が通す文でも、種別が
//!   allowlist の外なら止める）
//! - 書き換えそのもの。dsql-lint の `fix_sql` は使わない。`fix_sql` は文を AST から書き出し直すので
//!   psqldef の表記が変わり、`DESC` を黙って外すなど意味の変わる書き換えも行うため。dsql-lint が
//!   求めた書き換えのうち、意味を変えないもの（index の `ASYNC` 化・`USING btree` の除去・外部キーの
//!   `NOT VALID`）だけを文字列の置換で行い、それ以外の指摘は Err にする
//! - dsql-lint が見ないもの（psqldef の export に出ない形の外部キー、baseline の catalog が要る
//!   DROP CONSTRAINT、dsql-lint が見逃す制約付き ADD COLUMN）
//! - 変換後の文を dsql-lint にもう一度通し、指摘が残らないことの確認
//!
//! 外部キーと CHECK の `ALTER TABLE ... ADD CONSTRAINT <name> ...` は 2 文に変換する:
//! `... NOT VALID`（この時点から新しい行が検査される）と
//! `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT <name>`（既存の行を検証するジョブ。
//! applier が完了まで待つ）。DSQL は `NOT VALID` なしの ADD CONSTRAINT と、`ASYNC` なしの
//! VALIDATE CONSTRAINT を拒否する（外部キーは 2026-12-13、CHECK は 2026-12-15 に実測）。
//!
//! 列の `DROP COLUMN` と `ALTER COLUMN ... SET DEFAULT` / `DROP DEFAULT` / `DROP NOT NULL` は
//! そのまま通す（DSQL で通ることを 2026-12-15 に実測。`SET NOT NULL` は DSQL が拒否する）。
//!
//! `ALTER TABLE ... DROP CONSTRAINT` は文の形だけでは DSQL で通るか決まらない
//! （制約の種別による）ため、DB を触らない [`dsqlize`] では変換せず Err にし、
//! baseline DB の catalog で種別を確認する [`dsqlize_with_baseline`] だけが通す。

use anyhow::{Context, bail};
use dsql_lint::{Diagnostic, FixResult, LintRule, lint_sql};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

use crate::applier::split_statements;

/// `psqldef --dry-run` の出力を分解した結果。
pub struct DryRun {
    /// 適用対象の文（素の PG 方言、`;` なし）
    pub statements: Vec<String>,
    /// `--enable-drop` なしのため psqldef がスキップした破壊的変更（`-- Skipped:` 行）
    pub skipped: Vec<String>,
}

/// `psqldef --dry-run` の出力からラッパー（`-- dry run --` / BEGIN / COMMIT）を剥がす。
pub fn parse_dry_run(output: &str) -> DryRun {
    let mut skipped = Vec::new();
    let mut body = String::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed == "-- dry run --"
            || trimmed == "-- Nothing is modified --"
            || trimmed == "BEGIN;"
            || trimmed == "COMMIT;"
        {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("-- Skipped: ") {
            skipped.push(rest.to_owned());
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    DryRun {
        statements: split_statements(&body),
        skipped,
    }
}

/// 素の PG 方言の文リストを DSQL 方言へ変換する。変換不能な文があればエラー。
///
/// DB を触らない純関数。`ALTER TABLE ... DROP CONSTRAINT` は制約の種別（PRIMARY KEY は不可）を
/// baseline の catalog で確認しないと DSQL で通るか決まらないため、ここでは Err にする。
/// 通したい場合は [`dsqlize_with_baseline`] を使う（CLI の `diff` はそうしている）。
///
/// 外部キーと CHECK の ADD CONSTRAINT は 2 文（`NOT VALID` + `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT`）に
/// なるため、出力の文数は入力より増えうる。
pub fn dsqlize(statements: &[String]) -> anyhow::Result<Vec<String>> {
    transform_all(statements, false)
}

fn transform_all(statements: &[String], with_baseline: bool) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::with_capacity(statements.len());
    for stmt in statements {
        out.extend(transform(stmt, with_baseline)?);
    }
    Ok(out)
}

/// [`dsqlize`] に加えて、`DROP CONSTRAINT` を baseline DB の catalog で検証してから通す。
///
/// `db` は migrations/ を再生した baseline（CLI の `diff` では scratch DB）。
/// 対象文の解析失敗・catalog に無い・CHECK 以外の種別はすべて Err（skip しない）。
/// 検証は文の実行前の baseline に対して行うが、psqldef の 1 回の差分では同じテーブルの
/// DROP TABLE / CREATE TABLE と DROP CONSTRAINT が同時に出ない（テーブルが落ちるなら
/// その制約の DROP は出ず、新規テーブルは CREATE TABLE に制約を含めて出る）ため、
/// 判定時点と実行時点の制約は一致する。
pub async fn dsqlize_with_baseline(
    db: &DatabaseConnection,
    statements: &[String],
) -> anyhow::Result<Vec<String>> {
    let out = transform_all(statements, true)?;
    verify_drop_constraints(db, &out).await?;
    Ok(out)
}

/// 文の種別。
///
/// 分類はここに一元化する。transform（方言変換）・normalize_export（正規形化）・
/// target_table（対象テーブル抽出）がそれぞれ独自に prefix 判定すると、判定のズレが
/// そのままバグになる（運用テーブル除去が substring 判定でドリフト検査を偽陰性に
/// していた事例がある）。
///
/// 判定が大文字小文字を区別するのは、psqldef が生成する DDL が常にこの表記の
/// ためで、それ以外（手書きの小文字 DDL 等）は Other = fail-loud に倒す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatementKind {
    CreateTable,
    /// `CREATE INDEX` / `CREATE UNIQUE INDEX`
    CreateIndex,
    Drop,
    AlterTableAddColumn,
    /// `ALTER TABLE ... DROP CONSTRAINT`。文の形は素通しだが、制約の種別を
    /// baseline の catalog で検証する必要があるため [`dsqlize_with_baseline`] だけが通す
    AlterTableDropConstraint,
    /// `ALTER TABLE [ONLY] ... ADD CONSTRAINT <name> FOREIGN KEY` / 名前の無い
    /// `ADD FOREIGN KEY`（後者は変換時に止める）
    AlterTableAddForeignKey,
    /// `ALTER TABLE [ONLY] ... ADD CONSTRAINT <name> CHECK` / 名前の無い `ADD CHECK`
    /// （後者は変換時に止める）
    AlterTableAddCheck,
    /// `ALTER TABLE <table> DROP COLUMN <column>`（この形だけ。`IF EXISTS` / `CASCADE` は Other）
    AlterTableDropColumn,
    /// `ALTER TABLE <table> ALTER COLUMN <column>` の `SET DEFAULT <式>` / `DROP DEFAULT` /
    /// `DROP NOT NULL`（`SET NOT NULL` / `TYPE` は DSQL が拒否するので Other）
    AlterTableAlterColumn,
    /// 機械変換の対象外（手書きへ誘導する）
    Other,
}

impl StatementKind {
    fn of(stmt: &str) -> Self {
        if stmt.starts_with("CREATE TABLE") {
            Self::CreateTable
        } else if stmt.starts_with("CREATE INDEX") || stmt.starts_with("CREATE UNIQUE INDEX") {
            Self::CreateIndex
        } else if stmt.starts_with("DROP TABLE") || stmt.starts_with("DROP INDEX") {
            Self::Drop
        } else if is_alter_table_drop_constraint(stmt) {
            Self::AlterTableDropConstraint
        } else if is_alter_table_add_foreign_key(stmt) {
            // ADD COLUMN より先に見る（外部キーの定義に `ADD COLUMN` という文字列が
            // 入っていても ADD COLUMN と取り違えない）
            Self::AlterTableAddForeignKey
        } else if is_alter_table_add_check(stmt) {
            Self::AlterTableAddCheck
        } else if is_alter_table_drop_column(stmt) {
            Self::AlterTableDropColumn
        } else if is_alter_table_alter_column(stmt) {
            Self::AlterTableAlterColumn
        } else if stmt.starts_with("ALTER TABLE") && stmt.contains("ADD COLUMN") {
            Self::AlterTableAddColumn
        } else {
            Self::Other
        }
    }
}

/// `ALTER TABLE <table> DROP CONSTRAINT ` で始まる文か。テーブル識別子を読み飛ばしてから
/// 判定するので、引用識別子の中に ` DROP CONSTRAINT ` が入っていても反応しない
/// （`contains` 判定だと正当な ADD COLUMN を誤分類しうる）。
fn is_alter_table_drop_constraint(stmt: &str) -> bool {
    alter_table_action(stmt).is_some_and(|a| !a.only && a.action.starts_with(" DROP CONSTRAINT "))
}

/// 外部キーを足す ALTER TABLE か（名前付きの `ADD CONSTRAINT <name> FOREIGN KEY` と、
/// 名前の無い `ADD FOREIGN KEY`）。psqldef は `ALTER TABLE ONLY` で出す。
fn is_alter_table_add_foreign_key(stmt: &str) -> bool {
    let Some(a) = alter_table_action(stmt) else {
        return false;
    };
    if a.action.starts_with(" ADD FOREIGN KEY") {
        return true;
    }
    a.action
        .strip_prefix(" ADD CONSTRAINT ")
        .and_then(take_identifier)
        .is_some_and(|(_, rest)| rest.starts_with(" FOREIGN KEY"))
}

/// CHECK を足す ALTER TABLE か（名前付きの `ADD CONSTRAINT <name> CHECK` と、名前の無い `ADD CHECK`）。
fn is_alter_table_add_check(stmt: &str) -> bool {
    let Some(a) = alter_table_action(stmt) else {
        return false;
    };
    if a.action.starts_with(" ADD CHECK") {
        return true;
    }
    a.action
        .strip_prefix(" ADD CONSTRAINT ")
        .and_then(take_identifier)
        .is_some_and(|(_, rest)| rest.starts_with(" CHECK"))
}

/// `ALTER TABLE <table> DROP COLUMN <column>` ちょうどの形か（psqldef の表記。`IF EXISTS` /
/// `CASCADE` / 複数アクションは当てはまらず Other になる）。
fn is_alter_table_drop_column(stmt: &str) -> bool {
    alter_table_action(stmt)
        .filter(|a| !a.only)
        .and_then(|a| a.action.strip_prefix(" DROP COLUMN "))
        .and_then(take_identifier)
        .is_some_and(|(_, rest)| rest.is_empty())
}

/// `ALTER TABLE <table> ALTER COLUMN <column>` に `SET DEFAULT <式>` / `DROP DEFAULT` /
/// `DROP NOT NULL` が続く形か（psqldef の表記）。
fn is_alter_table_alter_column(stmt: &str) -> bool {
    alter_table_action(stmt)
        .filter(|a| !a.only)
        .and_then(|a| a.action.strip_prefix(" ALTER COLUMN "))
        .and_then(take_identifier)
        .is_some_and(|(_, rest)| {
            rest.starts_with(" SET DEFAULT ") || rest == " DROP DEFAULT" || rest == " DROP NOT NULL"
        })
}

/// `ALTER TABLE [ONLY] <table>` を読み飛ばした結果。
struct AlterTable<'a> {
    /// `ONLY` が付いていたか
    only: bool,
    /// テーブルの識別子（書かれたままの表記。`"public"."t"` 等）
    table: &'a str,
    /// アクション部の残り（先頭の空白を含む。` DROP CONSTRAINT ...` 等）
    action: &'a str,
}

/// `ALTER TABLE [ONLY] <ident>[.<ident>]` を読み飛ばす。読めなければ None。
fn alter_table_action(stmt: &str) -> Option<AlterTable<'_>> {
    let rest = stmt.strip_prefix("ALTER TABLE ")?;
    let (only, rest) = match rest.strip_prefix("ONLY ") {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let (_, after) = take_identifier(rest)?;
    let action = match after.strip_prefix('.') {
        Some(after) => take_identifier(after)?.1,
        None => after,
    };
    Some(AlterTable {
        only,
        table: &rest[..rest.len() - action.len()],
        action,
    })
}

/// 1 文を DSQL 方言へ変換する。
///
/// `with_baseline` は呼び出し元が変換後に baseline の catalog 検証（`verify_drop_constraints`）
/// を行うことの宣言。false のとき DROP CONSTRAINT は Err にする（検証なしで通さない）。
fn transform(stmt: &str, with_baseline: bool) -> anyhow::Result<Vec<String>> {
    let stmt = stmt.trim();
    let out = match StatementKind::of(stmt) {
        StatementKind::AlterTableAddForeignKey => {
            add_not_valid_constraint(stmt, AddedConstraint::ForeignKey)?
        }
        StatementKind::AlterTableAddCheck => {
            add_not_valid_constraint(stmt, AddedConstraint::Check)?
        }
        _ => vec![transform_one(stmt, with_baseline)?],
    };
    for converted in &out {
        ensure_lint_clean(stmt, converted)?;
    }
    Ok(out)
}

/// dsql-lint が 1 文に求めた書き換え（この crate が文字列の置換で行うもの）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Rewrites {
    /// `CREATE INDEX` を `CREATE INDEX ASYNC` にする
    index_async: bool,
    /// `CREATE INDEX` の `USING btree` を外す
    strip_index_using: bool,
    /// 外部キーの `ADD CONSTRAINT` に `NOT VALID` を付ける
    foreign_key_not_valid: bool,
    /// CHECK の `ADD CONSTRAINT` に `NOT VALID` を付ける
    check_not_valid: bool,
}

/// 1 文を dsql-lint にかけ、求められた書き換えを返す。DSQL が受け付けない文は Err。
///
/// 通す指摘は、意味を変えない書き換え（index の 2 つと、制約の `NOT VALID`）だけ。dsql-lint が「直せる」とする指摘でも、
/// 意味が変わるもの（SERIAL → IDENTITY、`DESC` の除去、`USING gin` の除去、COLLATE の除去 等）は
/// Err にして手書きへ誘導する。dsql-lint が解釈できない文も Err（誤検知側に倒す）。
///
/// dsql-lint の判定が DSQL の実機と合うことは 2026-12-14 に使い捨てのクラスターで実測した
/// （同期の CREATE INDEX・`USING btree` / `USING gin`・index の `DESC`・配列型・SERIAL・COLLATE・
/// NOT NULL / DEFAULT / REFERENCES 付きの ADD COLUMN・`NOT VALID` なしの外部キー・`ASYNC` なしの
/// VALIDATE CONSTRAINT を DSQL は拒否し、`NULLS LAST` の index は通る。dsql-lint 0.2.22 も同じ判定）。
fn lint_gate(stmt: &str) -> anyhow::Result<Rewrites> {
    let mut rewrites = Rewrites::default();
    for diagnostic in lint_sql(stmt) {
        match (diagnostic.rule, &diagnostic.fix_result) {
            (LintRule::IndexAsync, _) => rewrites.index_async = true,
            // Fixed は btree（外しても意味が変わらない）。gin 等は FixedWithWarning で来る
            (LintRule::IndexUsing, FixResult::Fixed(_)) => rewrites.strip_index_using = true,
            (LintRule::ForeignKeyNotValid, _) => rewrites.foreign_key_not_valid = true,
            (LintRule::CheckNotValid, _) => rewrites.check_not_valid = true,
            _ => return Err(lint_error(stmt, &diagnostic)),
        }
    }
    Ok(rewrites)
}

/// [`lint_migration`] が見つけた、DSQL が受け付けない見込みの文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintFinding {
    /// migration の中で何文目か（1 始まり）
    pub statement_number: usize,
    /// 文の先頭行（コメントを除く）
    pub head: String,
    /// dsql-lint の指摘（英文）
    pub message: String,
    /// dsql-lint の提案（英文）
    pub suggestion: String,
}

/// migration 1 本（DSQL 方言。手書きを含む）を 1 文ずつ dsql-lint にかけ、指摘を返す。
///
/// `diff` の出力ではなく、`apply` に渡す文そのものを見る（CLI の `lint`）。`diff` と違って
/// 止めるためのものではなく、DSQL に撃つ前に気づくための検査なので、指摘はそのまま返す。
/// ただし dsql-lint の誤検知と実測で分かっているものは除く:
///
/// - `ALTER INDEX ... RENAME TO`: dsql-lint 0.2.22 は ALTER INDEX をすべて非対応とするが、
///   DSQL は rename を受け付ける（`rename-table` が生成する形。[`crate::rename`] の実測）
pub fn lint_migration(sql: &str) -> Vec<LintFinding> {
    let mut findings = Vec::new();
    for (i, stmt) in split_statements(sql).iter().enumerate() {
        for diagnostic in lint_sql(stmt) {
            if diagnostic.rule == LintRule::UnsupportedAlterIndex
                && keyword_view(stmt).contains(" rename to ")
            {
                continue;
            }
            findings.push(LintFinding {
                statement_number: i + 1,
                head: crate::applier::statement_head(stmt),
                message: diagnostic.message,
                suggestion: diagnostic.suggestion,
            });
        }
    }
    findings
}

/// dsql-lint の指摘を、手書きへ誘導するエラーにする（指摘の本文は dsql-lint の英文のまま載せる）。
fn lint_error(stmt: &str, diagnostic: &Diagnostic) -> anyhow::Error {
    let hint = match diagnostic.rule {
        LintRule::ParseError => {
            "dsql-lint が解釈できない文は機械変換しません。migration を手書きしてください"
        }
        LintRule::AddColumnConstraint => {
            "テーブル再作成パターン (新テーブル作成 → データコピー → リネーム) で手書きしてください"
        }
        LintRule::SerialType | LintRule::SerialSequenceIdiom => {
            "schema.sql を修正してください (連番は UUID 等で代替。IDENTITY 列は psqldef との              round-trip が未検証です)"
        }
        _ => "schema.sql を修正するか、migration を手書きしてください",
    };
    anyhow::anyhow!(
        "DSQL が受け付けない文です (dsql-lint の判定): {}\n  → {}\n{hint}:\n{stmt}",
        diagnostic.message,
        diagnostic.suggestion
    )
}

/// 変換後の文に dsql-lint の指摘が残っていないことを確認する。
///
/// 書き換えは文字列の置換なので、dsql-lint が求めた形と置換の対象がずれると（`USING BTREE` の
/// ような psqldef の表記でない入力）、DSQL が拒否する文がそのまま出る。それを適用の前に止める。
fn ensure_lint_clean(original: &str, converted: &str) -> anyhow::Result<()> {
    if let Some(diagnostic) = lint_sql(converted).first() {
        bail!(
            "機械変換した文が DSQL で通りません (dsql-lint の判定): {}\n  → {}\n\
             psqldef の表記でない書き方の可能性があります。migration を手書きしてください:\n\
             {original}\n変換後:\n{converted}",
            diagnostic.message,
            diagnostic.suggestion
        );
    }
    Ok(())
}

/// 1 文が 1 文になる種別の変換（外部キーの ADD CONSTRAINT 以外）。
fn transform_one(stmt: &str, with_baseline: bool) -> anyhow::Result<String> {
    match StatementKind::of(stmt) {
        StatementKind::CreateTable => {
            ensure_dsql_table(stmt)?;
            lint_gate(stmt)?;
            Ok(strip_using_btree(stmt))
        }
        StatementKind::CreateIndex => {
            let rewrites = lint_gate(stmt)?;
            let mut out = stmt.to_owned();
            if rewrites.strip_index_using {
                out = strip_using_btree(&out);
            }
            if rewrites.index_async {
                out = to_async_index(&out);
            }
            Ok(out)
        }
        StatementKind::Drop => {
            lint_gate(stmt)?;
            Ok(stmt.to_owned())
        }
        StatementKind::AlterTableAddColumn => {
            lint_gate(stmt)?;
            ensure_plain_add_column(stmt)?;
            Ok(stmt.to_owned())
        }
        StatementKind::AlterTableDropConstraint => {
            if !with_baseline {
                bail!(
                    "DROP CONSTRAINT は制約の種別 (PRIMARY KEY は不可) を baseline の catalog で確認する\
                     必要があるため、dsqlize() では変換しません。dsqlize_with_baseline() を\
                     使ってください:\n{stmt}"
                );
            }
            // 形だけ検証する（方言変換は不要）。種別の allowlist は verify_drop_constraints
            parse_drop_constraint(stmt)?;
            lint_gate(stmt)?;
            Ok(stmt.to_owned())
        }
        StatementKind::AlterTableDropColumn => {
            // 主キーの列は DSQL が落とせない (`cannot drop primary key column`。2026-12-15 に実測) が、
            // psqldef はその前に主キーの DROP CONSTRAINT を出すので、そちらで止まる
            lint_gate(stmt)?;
            Ok(stmt.to_owned())
        }
        StatementKind::AlterTableAlterColumn => {
            lint_gate(stmt)?;
            ensure_no_nextval(stmt)?;
            Ok(stmt.to_owned())
        }
        StatementKind::AlterTableAddForeignKey | StatementKind::AlterTableAddCheck => {
            unreachable!("transform が先に処理する")
        }
        // psqldef は新規テーブルの CREATE TABLE を schema.sql の記述のまま echo するため、
        // 小文字で書かれた DDL もここに落ちる（分類は psqldef の生成表記に合わせている）
        StatementKind::Other => bail!(
            "dsql-schema-migrate が機械変換できない文です。DSQL の DDL 制約を確認し、\
             必要なら migration を手書きしてください (schema.sql の DDL は psqldef の\
             表記 = キーワード大文字で書いてください):\n{stmt}"
        ),
    }
}

/// `NOT VALID` + 検証の 2 文にする制約の種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddedConstraint {
    ForeignKey,
    Check,
}

/// 外部キー・CHECK の `ALTER TABLE [ONLY] <table> ADD CONSTRAINT <name> ...` を、DSQL で通る
/// 2 文にする:
///
/// 1. `<元の文> NOT VALID` — 制約を足す。この時点から新しい行・更新が検査される
/// 2. `ALTER TABLE ASYNC <table> VALIDATE CONSTRAINT <name>` — 既存の行を検証するジョブ
///    （applier が完了まで待つ。違反する行があるとジョブが失敗し、制約は NOT VALID のまま残る）
///
/// 止める形（手書きへ誘導する）:
///
/// - 名前の無い `ADD FOREIGN KEY` / `ADD CHECK`（psqldef は既存の表への列内 `REFERENCES` や
///   名前の無い CHECK をこの形で出す。VALIDATE で指す名前が要るので、schema.sql に名前付きで
///   書いてもらう）
/// - 既に `NOT VALID` が付いている文、1 文に複数のアクションがある文
/// - 外部キーの `MATCH ...` と `SET NULL (列)` / `SET DEFAULT (列)`（[`ensure_exportable_foreign_key`]）
fn add_not_valid_constraint(stmt: &str, kind: AddedConstraint) -> anyhow::Result<Vec<String>> {
    let parsed = alter_table_action(stmt).and_then(|a| {
        let rest = a.action.strip_prefix(" ADD CONSTRAINT ")?;
        let (_, tail) = take_identifier(rest)?;
        let name = &rest[..rest.len() - tail.len()];
        Some((a.table, name, tail))
    });
    let Some((table, name, tail)) = parsed else {
        match kind {
            AddedConstraint::ForeignKey => bail!(
                "名前の無い外部キー (ADD FOREIGN KEY) は機械変換できません (検証の文で制約の名前を\
                 指すため)。schema.sql では、列の定義に REFERENCES を書く代わりに、名前付きの \
                 `ALTER TABLE ONLY \"<schema>\".\"<table>\" ADD CONSTRAINT \"<name>\" FOREIGN KEY (...) \
                 REFERENCES ...` を書いてください:\n{stmt}"
            ),
            AddedConstraint::Check => bail!(
                "名前の無い CHECK (ADD CHECK) は機械変換できません (検証の文で制約の名前を\
                 指すため)。schema.sql の表の定義では `CONSTRAINT \"<name>\" CHECK (...)` と名前を\
                 付けて書いてください:\n{stmt}"
            ),
        }
    };
    let what = match kind {
        AddedConstraint::ForeignKey => "外部キー",
        AddedConstraint::Check => "CHECK",
    };
    let flat = keyword_view(tail);
    // CHECK は式の中の文字列に反応しないよう、文の末尾だけを見る
    let already_not_valid = match kind {
        AddedConstraint::ForeignKey => flat.contains(" not valid"),
        AddedConstraint::Check => flat.trim_end().ends_with(" not valid"),
    };
    if already_not_valid {
        bail!(
            "NOT VALID 付きの{what}は機械変換できません (検証済みかどうかは export に出ないため、\
             schema.sql には NOT VALID なしで書きます。diff が NOT VALID と検証の 2 文に変換します):\n{stmt}"
        );
    }
    if has_top_level_comma(tail) {
        bail!(
            "1 文に複数のアクションがある ALTER TABLE は機械変換できません。{what}は 1 文に \
             1 つずつ書いてください:\n{stmt}"
        );
    }
    if kind == AddedConstraint::ForeignKey {
        ensure_exportable_foreign_key(stmt)?;
    }
    // 2 文にするのは、dsql-lint が NOT VALID を求めたとき。求めないのは dsql-lint がこの形の
    // 制約を見ていないか、DSQL の仕様が変わったかで、どちらも 2 文の前提が崩れているので止める
    let rewrites = lint_gate(stmt)?;
    let wanted = match kind {
        AddedConstraint::ForeignKey => rewrites.foreign_key_not_valid,
        AddedConstraint::Check => rewrites.check_not_valid,
    };
    if !wanted {
        bail!(
            "dsql-lint がこの{what}に NOT VALID を求めませんでした (機械変換は NOT VALID と検証の \
             2 文にする前提です)。migration を手書きしてください:\n{stmt}"
        );
    }
    Ok(vec![
        format!("{stmt} NOT VALID"),
        format!("ALTER TABLE ASYNC {table} VALIDATE CONSTRAINT {name}"),
    ])
}

/// 括弧・引用識別子・文字列の外に `,` があるか（ALTER TABLE のアクションの区切り）。
/// 列の並びや CHECK の式の中の `,` には反応しない。
fn has_top_level_comma(s: &str) -> bool {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            // `""` / `''` は閉じて開くだけなので、状態は同じになる
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => return true,
                _ => {}
            },
        }
    }
    false
}

/// キーワードの判定用に、文を「引用識別子の中身を除き、小文字にし、空白の連続を 1 つにした」形に
/// する（引用識別子の中の `match` や `,` に反応しないため。先頭には空白を 1 つ付ける）。
fn keyword_view(stmt: &str) -> String {
    let mut out = String::with_capacity(stmt.len() + 1);
    out.push(' ');
    let mut in_quote = false;
    for c in stmt.chars() {
        if c == '"' {
            in_quote = !in_quote;
            out.push('"');
        } else if in_quote {
            // 中身は捨てる（`""` は閉じて開くだけなので、結果は同じ）
        } else if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.extend(c.to_lowercase());
        }
    }
    out
}

/// 外部キーの定義が、psqldef の export にそのまま出る形であることを確認する。
///
/// `MATCH FULL` 等と `ON DELETE SET NULL (列)` / `SET DEFAULT (列)` は DSQL では通るが、
/// psqldef (v3.11.26) の export が出力から落とす（2026-12-13 に実測）。通すと `export --check` が
/// schema.sql との違いを見つけられないので止める。
fn ensure_exportable_foreign_key(stmt: &str) -> anyhow::Result<()> {
    let flat = keyword_view(stmt);
    for (needle, what) in [
        (" match full", "MATCH FULL"),
        (" match partial", "MATCH PARTIAL"),
        (" match simple", "MATCH SIMPLE"),
        (" set null (", "SET NULL (列)"),
        (" set default (", "SET DEFAULT (列)"),
    ] {
        if flat.contains(needle) {
            bail!(
                "外部キーの {what} は使えません (psqldef の export に出ないため、export --check が\
                 実スキーマとの違いを検出できません)。schema.sql から外してください:\n{stmt}"
            );
        }
    }
    Ok(())
}

/// `CREATE [UNIQUE] INDEX` を DSQL の非同期形にする（DSQL のインデックス作成は ASYNC のみ。
/// 要るかどうかは dsql-lint が決める。既に ASYNC の文には呼ばれない）。
/// UNIQUE 側が先に一致した場合、2 つ目の replacen は対象が残らず no-op になる。
fn to_async_index(stmt: &str) -> String {
    stmt.replacen("CREATE UNIQUE INDEX ", "CREATE UNIQUE INDEX ASYNC ", 1)
        .replacen("CREATE INDEX ", "CREATE INDEX ASYNC ", 1)
}

/// ADD COLUMN が、dsql-lint の見逃す制約（UNIQUE / PRIMARY KEY / CHECK）を持たないことを確認する。
/// NOT NULL / DEFAULT / REFERENCES は dsql-lint が止める（[`lint_gate`]）。
///
/// DSQL はこの 3 つも `ALTER TABLE ADD COLUMN with constraint not supported` で拒否するが
/// （2026-12-14 に実測）、dsql-lint 0.2.22 は指摘しない。テーブル再作成パターンでの手書きへ誘導する。
fn ensure_plain_add_column(stmt: &str) -> anyhow::Result<()> {
    for forbidden in ["UNIQUE", "PRIMARY KEY", "CHECK"] {
        if stmt.contains(forbidden) {
            bail!(
                "DSQL は制約付き ADD COLUMN ({forbidden}) を適用できません。\
                 テーブル再作成パターン (新テーブル作成 → データコピー → リネーム) で\
                 手書きしてください:\n{stmt}"
            );
        }
    }
    Ok(())
}

/// `ALTER TABLE <schema>.<table> DROP CONSTRAINT <constraint>` の対象。
/// 各名前は引用符を剥がし `""` を `"` に戻した素の名前（catalog の relname / conname と
/// 同じ形）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropConstraintTarget {
    pub schema: String,
    pub table: String,
    pub constraint: String,
}

/// `ALTER TABLE <schema>.<table> DROP CONSTRAINT <constraint>` を厳密に読んで対象を取り出す。
///
/// 受け付けるのはこの形だけ（psqldef の生成表記）。`IF EXISTS` / `CASCADE` /
/// `RESTRICT`、複数アクションの ALTER、名前の後ろに何か続く形はすべて Err にする。
/// schema 修飾も必須（psqldef は常に付ける）。無修飾を `public` と見なして検証すると、
/// 出力 SQL は無修飾のままなので適用時の search_path 次第で別スキーマの同名制約を
/// 落としうる。
/// 識別子は引用付き（`"status check"` / `"items.status"` / `"a""b"` のように空白・
/// ピリオド・二重引用符を含んでよい）と引用なし（PG と同じく小文字に畳む）の両方を
/// 読む。空白分割やピリオド分割では引用識別子を正しく扱えないため、ここで一括して解析する。
pub fn parse_drop_constraint(stmt: &str) -> anyhow::Result<DropConstraintTarget> {
    let invalid = |why: &str| {
        anyhow::anyhow!(
            "DROP CONSTRAINT の形を読めません ({why})。機械変換できるのは \
             `ALTER TABLE <table> DROP CONSTRAINT <name>` のみです (IF EXISTS / CASCADE / \
             複数アクションは手書きしてください):\n{stmt}"
        )
    };
    let rest = stmt.trim();
    let rest = rest.strip_suffix(';').unwrap_or(rest).trim_end();
    let rest = rest
        .strip_prefix("ALTER TABLE ")
        .ok_or_else(|| invalid("ALTER TABLE で始まらない"))?;
    let (schema, rest) = take_identifier(rest).ok_or_else(|| invalid("テーブル名を読めない"))?;
    let rest = rest
        .strip_prefix('.')
        .ok_or_else(|| invalid("テーブル名に schema 修飾がない (\"public\".\"t\" の形が必要)"))?;
    let (table, rest) = take_identifier(rest).ok_or_else(|| invalid("テーブル名を読めない"))?;
    let rest = rest
        .strip_prefix(" DROP CONSTRAINT ")
        .ok_or_else(|| invalid("テーブル名の後ろが DROP CONSTRAINT でない"))?;
    let (constraint, rest) = take_identifier(rest).ok_or_else(|| invalid("制約名を読めない"))?;
    if !rest.trim().is_empty() {
        return Err(invalid("制約名の後ろに余分な要素がある"));
    }
    Ok(DropConstraintTarget {
        schema,
        table,
        constraint,
    })
}

/// 先頭の SQL 識別子 1 つを読み、(素の名前, 残り) を返す。
/// 引用付きは `"..."`（内部の `""` は `"` 1 つ）、引用なしは `[A-Za-z_][A-Za-z0-9_$]*` を
/// 小文字に畳む（PG の folding と同じ）。読めなければ None。
fn take_identifier(s: &str) -> Option<(String, &str)> {
    if let Some(body) = s.strip_prefix('"') {
        let mut name = String::new();
        let mut chars = body.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c != '"' {
                name.push(c);
                continue;
            }
            if chars.peek().is_some_and(|&(_, next)| next == '"') {
                name.push('"');
                chars.next();
                continue;
            }
            // 閉じ引用符
            return (!name.is_empty()).then(|| (name, &body[i + 1..]));
        }
        return None; // 閉じていない
    }
    let end = s
        .char_indices()
        .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .map_or(s.len(), |(i, _)| i);
    let token = &s[..end];
    let starts_ok = token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    starts_ok.then(|| (token.to_ascii_lowercase(), &s[end..]))
}

/// DROP CONSTRAINT の対象が DSQL で drop できる種別か判定する（allowlist）。
///
/// `contype` は `pg_constraint.contype`（baseline に無ければ None）。通すのは実測で
/// DSQL の DROP CONSTRAINT が成功した種別だけ:
///
/// - CHECK (`c`): 2026-08-03 に kadai の sandbox で実測
/// - UNIQUE (`u`): 2026-10-15 に 利用 project の sandbox で実測（drop 後に制約と背後の index が
///   catalog から消え、重複挿入が通る = 意図どおり一意性が外れる）
///
/// - FOREIGN KEY (`f`): 2026-12-13 に使い捨てのクラスターで実測（DSQL の外部キー対応は 2026-08-26）
///
/// PRIMARY KEY (`p`) は 2026-10-15 の実測で `ERROR: unsupported ALTER TABLE DROP CONSTRAINT statement`
/// と拒否されるため止める。その他も未実測として止める。
pub fn check_drop_constraint_type(
    target: &DropConstraintTarget,
    contype: Option<&str>,
) -> anyhow::Result<()> {
    let DropConstraintTarget {
        schema,
        table,
        constraint,
    } = target;
    match contype {
        Some("c" | "u" | "f") => Ok(()),
        Some("p") => bail!(
            "PRIMARY KEY 制約 {constraint} (テーブル {schema}.{table}) の DROP CONSTRAINT は \
             DSQL が受け付けません (実測: ERROR: unsupported ALTER TABLE DROP CONSTRAINT statement)。\
             テーブル再作成パターン (新テーブル作成 → データコピー → リネーム) で手書きしてください"
        ),
        Some(other) => {
            let kind = match other {
                "x" => "EXCLUDE",
                "t" => "CONSTRAINT TRIGGER",
                "n" => "NOT NULL",
                _ => "不明な種別",
            };
            bail!(
                "{kind} 制約 {constraint} (テーブル {schema}.{table}) の DROP CONSTRAINT は \
                 DSQL で通るか未検証のため機械変換しません。CHECK / UNIQUE / FOREIGN KEY 制約のみ対応しています。\
                 必要なら migration を手書きしてください"
            )
        }
        None => bail!(
            "制約 {constraint} (テーブル {schema}.{table}) が baseline (migrations/ の再生結果) に\
             見つかりません。migrations/ と schema.sql が不整合の可能性があります"
        ),
    }
}

/// 変換後の文に含まれる `DROP CONSTRAINT` の対象を baseline DB の catalog で検証する
/// （[`dsqlize_with_baseline`] の後段）。解析失敗・catalog に無い・allowlist 外の種別は Err で、skip しない。
async fn verify_drop_constraints(
    db: &DatabaseConnection,
    statements: &[String],
) -> anyhow::Result<()> {
    for stmt in statements {
        if StatementKind::of(stmt.trim()) != StatementKind::AlterTableDropConstraint {
            continue;
        }
        let target = parse_drop_constraint(stmt)?;
        let contype = lookup_contype(db, &target).await?;
        check_drop_constraint_type(&target, contype.as_deref())?;
    }
    Ok(())
}

/// baseline の `pg_constraint.contype` を引く（無ければ None）。値はバインドで渡す。
async fn lookup_contype(
    db: &DatabaseConnection,
    target: &DropConstraintTarget,
) -> anyhow::Result<Option<String>> {
    const SQL: &str = "SELECT c.contype::text AS contype FROM pg_constraint c \
         JOIN pg_class t ON c.conrelid = t.oid \
         JOIN pg_namespace n ON t.relnamespace = n.oid \
         WHERE n.nspname = $1 AND t.relname = $2 AND c.conname = $3";
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            SQL,
            [
                target.schema.clone().into(),
                target.table.clone().into(),
                target.constraint.clone().into(),
            ],
        ))
        .await
        .with_context(|| {
            format!(
                "baseline の制約 {}.{} / {} の種別を引けませんでした",
                target.schema, target.table, target.constraint
            )
        })?;
    row.map(|r| r.try_get::<String>("", "contype"))
        .transpose()
        .context("pg_constraint.contype の読み取りに失敗")
}

/// CREATE TABLE が、dsql-lint の見ない「この crate では扱えない要素」を含まないことを確認する
/// （SERIAL・配列型など DSQL 非対応の要素は dsql-lint が止める。[`lint_gate`]）。
/// キーワードの大文字小文字は入力（手書き schema.sql の書式が psqldef を素通りする）に
/// 依存するため、小文字化してから判定する。
///
/// nextval() は serial をシーケンス既定値に展開した形。DSQL はシーケンスに対応しており
/// （2026-02-13。既定値の nextval() が通ることは 2026-12-14 に実測）、dsql-lint も止めないが、
/// この crate は CREATE SEQUENCE を機械変換しない（参照先のシーケンスが migration に出ない）ので止める。
///
/// 外部キー（`REFERENCES` / `FOREIGN KEY`）は通す（DSQL は 2026-08-26 に対応。CREATE TABLE の中の
/// 外部キーが通ることは 2026-12-13 に実測）。ただし export に出ない形は止める
/// （[`ensure_exportable_foreign_key`]）。
fn ensure_dsql_table(stmt: &str) -> anyhow::Result<()> {
    let lower = stmt.to_lowercase();
    if lower.contains("references") {
        ensure_exportable_foreign_key(stmt)?;
    }
    ensure_no_nextval(stmt)
}

/// 既定値に nextval() を使っていないことを確認する（CREATE TABLE と `ALTER COLUMN ... SET DEFAULT`）。
fn ensure_no_nextval(stmt: &str) -> anyhow::Result<()> {
    if stmt.to_lowercase().contains("nextval(") {
        bail!(
            "nextval() を既定値にした列は機械変換できません (シーケンスの作成を migration に\
             出せないため。連番は UUID 等で代替)。schema.sql を修正してください:\n{stmt}"
        );
    }
    Ok(())
}

/// `USING btree` を除去する（DSQL 方言・正規形の両方で不要）。
fn strip_using_btree(stmt: &str) -> String {
    stmt.replace(" USING btree", "")
}

/// `psqldef --export` の出力を schema.sql の正規形へ変換する。
///
/// - `USING btree` を除去（psqldef 自身の generic parser がカラム名 `text` 等で
///   これに躓く問題も避けられる。除去後の INDEX ASYNC が DSQL で受理されることは実証済み）
/// - 運用テーブル `schema_migrations` / `schema_migration_progress` を除去
///   （DSQL からの export でのドリフト検査用。applier が作る管理テーブルは
///   schema.sql に書かれないため、残すと偽ドリフトになる）
/// - CREATE TABLE のカラム行をアルファベット順にソート（psqldef の export 順は
///   DB の物理カラム順に依存して揺れるため、正規形はこちらで確定させる。
///   ラウンドトリップ・ドリフト検査のバイト一致はこのソートが前提）
/// - `from_dsql=true` では DSQL catalog のリーク（index の対象テーブルが
///   `<table>_index` と報告される）を除去する（実クラスタとのドリフト検査用。
///   `_index` で終わる名前のテーブルとは共存できないので付けないこと）
/// - `from_dsql=true` では主キー制約の `INCLUDE (...)` も除去する。DSQL の catalog は
///   主キーを「主キー以外の全列を INCLUDE した index」として報告し、psqldef v3.11.29 以降は
///   それを export にそのまま書き出すため。除去するのは INCLUDE がちょうど
///   「主キー以外の全列」の場合だけで、それ以外の INCLUDE は残してドリフトとして見せる
/// - 外部キー（`ALTER TABLE ONLY ... ADD CONSTRAINT ... FOREIGN KEY`）をすべての表・index の
///   後ろへ移す（相互の順は export のまま = 表の名前順 → 制約の名前順）。schema.sql を上から
///   実行できる順にするため（`rebuild-lab`）。外部キーの無い schema の出力は変わらない
/// - 文の間は空行 1 つ、末尾は改行 1 つに揃える
pub fn normalize_export(export: &str, from_dsql: bool) -> String {
    // 変換（catalog リーク除去）→ 運用テーブル除去の順。DSQL の `_index` リークを
    // 先に剥がすことで、運用テーブルへの index も対象テーブル名の一致で落とせる
    let statements: Vec<String> = split_statements(&strip_using_btree(export))
        .into_iter()
        .map(|s| match StatementKind::of(&s) {
            StatementKind::CreateTable if from_dsql => {
                sort_table_body(&strip_dsql_pkey_include(&s))
            }
            StatementKind::CreateTable => sort_table_body(&s),
            StatementKind::CreateIndex if from_dsql => s.replacen("_index (", " (", 1),
            _ => s,
        })
        .filter(|s| !is_internal_table_statement(s))
        .collect();
    // 外部キーは末尾へ移す（相互の順は保つ）。psqldef は外部キーをその表の直後に出すので、
    // 参照先の表より前に来ることがあり、そのままでは上から実行できない
    let (foreign_keys, mut statements): (Vec<String>, Vec<String>) = statements
        .into_iter()
        .partition(|s| StatementKind::of(s) == StatementKind::AlterTableAddForeignKey);
    statements.extend(foreign_keys);
    let mut out = statements.join(";\n\n");
    if !out.is_empty() {
        out.push_str(";\n");
    }
    out
}

/// applier が管理用に作るテーブル（schema.sql には書かれないため export から除去する）。
const INTERNAL_TABLES: [&str; 2] = ["schema_migrations", "schema_migration_progress"];

/// 文の対象テーブルが applier の運用テーブルなら true。
/// 名前の部分一致では判定しない（`user_schema_migrations_log` のような
/// 名前が偶然含むだけの別テーブルや、運用テーブル名と同名のカラムを持つ
/// テーブルを巻き込んで、ドリフト検査を偽陰性にしないため）。
fn is_internal_table_statement(stmt: &str) -> bool {
    target_table(stmt).is_some_and(|table| INTERNAL_TABLES.contains(&table.as_str()))
}

/// 文の対象テーブル名（CREATE TABLE の対象 / CREATE INDEX の ON 先）を、
/// schema 修飾と引用符を剥がした素の名前で取り出す。対象を持たない文は None。
fn target_table(stmt: &str) -> Option<String> {
    let rest = match StatementKind::of(stmt) {
        StatementKind::CreateTable => stmt.strip_prefix("CREATE TABLE ")?,
        StatementKind::CreateIndex => stmt.split(" ON ").nth(1)?,
        _ => return None,
    };
    let token = rest.split(|c: char| c.is_whitespace() || c == '(').next()?;
    let name = token.rsplit('.').next()?.trim_matches('"');
    (!name.is_empty()).then(|| name.to_owned())
}

/// CREATE TABLE の主キー制約行から、DSQL catalog 由来の `INCLUDE (<主キー以外の全列>)` を
/// 除去する。INCLUDE の列集合が「主キー以外の全列」と一致しない行はそのまま残す。
/// 定義は 1 行 1 要素である前提（psqldef export の形式）。
fn strip_dsql_pkey_include(stmt: &str) -> String {
    let lines: Vec<&str> = stmt.lines().collect();
    let columns: Vec<&str> = lines
        .iter()
        .skip(1)
        .filter_map(|line| column_name(line))
        .collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for line in &lines {
        out.push(strip_pkey_include_line(line, &columns).unwrap_or_else(|| (*line).to_owned()));
    }
    let mut joined = out.join("\n");
    if stmt.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// カラム定義行（`"name" type ...`）ならカラム名を返す。
fn column_name(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('"')?;
    rest.split('"').next()
}

/// 主キー制約行の INCLUDE を除去した行を返す。対象外なら None。
fn strip_pkey_include_line(line: &str, columns: &[&str]) -> Option<String> {
    let (head, tail) = line.split_once(" INCLUDE (")?;
    let (_, pkey) = head.split_once("PRIMARY KEY (")?;
    let pkey = pkey.strip_suffix(')')?;
    let trailing_comma = tail.trim_end().ends_with(',');
    let include = tail.trim_end().trim_end_matches(',').strip_suffix(')')?;
    let parse = |list: &str| -> Vec<String> {
        list.split(',')
            .map(|c| c.trim().trim_matches('"').to_owned())
            .collect()
    };
    let pkey = parse(pkey);
    let mut include = parse(include);
    let mut rest: Vec<String> = columns
        .iter()
        .filter(|c| !pkey.iter().any(|p| p == *c))
        .map(|c| (*c).to_owned())
        .collect();
    include.sort();
    rest.sort();
    if include != rest {
        return None;
    }
    let mut out = head.to_owned();
    if trailing_comma {
        out.push(',');
    }
    Some(out)
}

/// CREATE TABLE 本体の行（カラム定義・制約）を並べ替える。
/// カラム行はアルファベット順、CONSTRAINT / CHECK 等の制約行はその後ろに回す。
/// 定義は 1 行 1 要素である前提（psqldef export の形式）。
fn sort_table_body(stmt: &str) -> String {
    let mut lines = stmt.lines();
    let Some(header) = lines.next() else {
        return stmt.to_owned();
    };
    let body: Vec<&str> = lines.collect();
    let Some((last, defs)) = body.split_last() else {
        return stmt.to_owned();
    };
    let mut columns: Vec<String> = Vec::new();
    let mut constraints: Vec<String> = Vec::new();
    for def in defs {
        let entry = def.trim_end().trim_end_matches(',').to_owned();
        if entry.trim_start().starts_with('"') {
            columns.push(entry);
        } else {
            constraints.push(entry);
        }
    }
    columns.sort();
    constraints.sort();
    columns.extend(constraints);
    let mut out = format!("{header}\n");
    let total = columns.len();
    for (i, entry) in columns.iter().enumerate() {
        out.push_str(entry);
        if i + 1 < total {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str(last);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stmts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_dry_run_はラッパーを剥がす() {
        let output = "-- dry run --\nBEGIN;\nALTER TABLE \"public\".\"a\" ADD COLUMN \"c\" text;\n-- Skipped: DROP TABLE \"public\".\"b\";\nCOMMIT;\n";
        let parsed = parse_dry_run(output);
        assert_eq!(
            parsed.statements,
            stmts(&["ALTER TABLE \"public\".\"a\" ADD COLUMN \"c\" text"])
        );
        assert_eq!(parsed.skipped, stmts(&["DROP TABLE \"public\".\"b\";"]));
    }

    #[test]
    fn parse_dry_run_は変更なしを空にする() {
        let parsed = parse_dry_run("-- Nothing is modified --\n");
        assert!(parsed.statements.is_empty());
        assert!(parsed.skipped.is_empty());
    }

    #[test]
    fn dsqlize_は_index_を_async_化して_using_btree_を除去する() {
        let result = dsqlize(&stmts(&[
            "CREATE INDEX idx_a ON public.a USING btree (c)",
            "CREATE UNIQUE INDEX a_key ON public.a USING btree (c)",
        ]))
        .unwrap();
        assert_eq!(result[0], "CREATE INDEX ASYNC idx_a ON public.a (c)");
        assert_eq!(result[1], "CREATE UNIQUE INDEX ASYNC a_key ON public.a (c)");
    }

    #[test]
    fn dsqlize_は_create_table_と素の_add_column_を通す() {
        let result = dsqlize(&stmts(&[
            "CREATE TABLE \"public\".\"a\" (\"id\" uuid NOT NULL, CONSTRAINT a_pkey PRIMARY KEY (\"id\"))",
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"note\" text",
            "DROP TABLE \"public\".\"b\"",
        ]))
        .unwrap();
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn dsqlize_は制約付き_add_column_で止まる() {
        let err = dsqlize(&stmts(&[
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"n\" integer NOT NULL DEFAULT 1",
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("テーブル再作成"));
        // dsql-lint が見逃す制約 (UNIQUE / PRIMARY KEY / CHECK) は自前の検査で止める
        for stmt in [
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"n\" integer UNIQUE",
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"n\" integer PRIMARY KEY",
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"n\" integer CHECK (n > 0)",
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"p\" uuid REFERENCES \"public\".\"p\" (\"id\")",
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"n\" text COLLATE \"C\"",
        ] {
            let err = dsqlize(&stmts(&[stmt])).unwrap_err().to_string();
            assert!(err.contains(stmt), "文が含まれない: {err}");
        }
    }

    #[test]
    fn dsqlize_は_dsql_lint_の指摘で止まる() {
        for (stmt, want) in [
            // 意味の変わる書き換え (dsql-lint は直せるとするが、機械変換しない)
            ("CREATE INDEX i ON public.a USING btree (c DESC)", "DESC"),
            ("CREATE INDEX i ON public.a USING gin (c)", "GIN"),
            (
                "CREATE INDEX CONCURRENTLY i ON public.a (c)",
                "CONCURRENTLY",
            ),
            ("CREATE TABLE a (id uuid, tags text[])", "array"),
            ("CREATE TABLE a (id bigserial PRIMARY KEY)", "BIGSERIAL"),
            ("CREATE TABLE a (id uuid, x text COLLATE \"C\")", "COLLATE"),
            // dsql-lint が解釈できない文
            ("CREATE TABLE a (id uuid,, x text)", "解釈できない"),
        ] {
            let err = dsqlize(&stmts(&[stmt])).unwrap_err().to_string();
            assert!(err.contains(want), "{want} の説明がない: {err}");
            assert!(err.contains(stmt), "文が含まれない: {err}");
        }
        // NULLS LAST の index と、DSQL が対応する型 (jsonb 等) の表は通す
        let out = dsqlize(&stmts(&[
            "CREATE INDEX i ON public.a USING btree (c NULLS LAST)",
            "CREATE TABLE a (id uuid, j jsonb, n numeric(10,2), t timestamptz DEFAULT now(), CHECK (n > 0))",
        ]))
        .unwrap();
        assert_eq!(out[0], "CREATE INDEX ASYNC i ON public.a (c NULLS LAST)");
    }

    #[test]
    fn dsqlize_は_async_済みの_index_をそのまま通し_置換できない表記で止まる() {
        // dsql-lint が ASYNC を求めない文には ASYNC を足さない
        let done = "CREATE INDEX ASYNC i ON public.a (c)";
        assert_eq!(dsqlize(&stmts(&[done])).unwrap(), vec![done.to_string()]);
        // psqldef の表記でない USING BTREE は置換の対象にならず、変換後の確認で止まる
        let err = dsqlize(&stmts(&["CREATE INDEX i ON public.a USING BTREE (c)"]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("機械変換した文が DSQL で通りません"), "{err}");
    }

    #[test]
    fn lint_migration_は手書きの文の指摘を返し_既知の誤検知を除く() {
        // テーブル再作成パターンと rename-table の形は指摘なし
        let clean = "-- 再作成\nCREATE TABLE \"public\".\"items_new\" (\"id\" uuid NOT NULL, \"n\" integer NOT NULL DEFAULT 0, CONSTRAINT \"items_new_pkey\" PRIMARY KEY (\"id\"));\n\
            INSERT INTO \"public\".\"items_new\" (\"id\", \"n\") SELECT \"id\", 0 FROM \"public\".\"items\";\n\
            DROP TABLE \"public\".\"items\";\n\
            ALTER TABLE \"public\".\"items_new\" RENAME TO \"items\";\n\
            ALTER TABLE \"public\".\"items\" RENAME CONSTRAINT \"items_new_pkey\" TO \"items_pkey\";\n\
            ALTER INDEX \"public\".\"items_new_idx\" RENAME TO \"items_idx\";\n\
            CREATE INDEX ASYNC \"i\" ON \"public\".\"items\" (\"n\");\n\
            ALTER TABLE \"public\".\"c\" ADD CONSTRAINT \"f\" FOREIGN KEY (\"p\") REFERENCES \"public\".\"p\" (\"id\") NOT VALID;\n\
            ALTER TABLE ASYNC \"public\".\"c\" VALIDATE CONSTRAINT \"f\";\n";
        assert_eq!(lint_migration(clean), vec![]);

        let bad = "ALTER TABLE \"public\".\"items\" ADD COLUMN \"note\" text;\n\
            -- 同期の index\nCREATE INDEX \"i\" ON \"public\".\"items\" (\"n\");\n\
            ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" SET NOT NULL;\n";
        let findings = lint_migration(bad);
        assert_eq!(
            findings
                .iter()
                .map(|f| (f.statement_number, f.head.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (2, "CREATE INDEX \"i\" ON \"public\".\"items\" (\"n\")"),
                (
                    3,
                    "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" SET NOT NULL"
                ),
            ]
        );
        assert!(findings[0].message.contains("ASYNC"), "{findings:?}");
    }

    #[test]
    fn lint_gate_は書き換えの要否を返す() {
        assert_eq!(
            lint_gate("CREATE UNIQUE INDEX u ON public.a USING btree (c) WHERE (c IS NOT NULL)")
                .unwrap(),
            Rewrites {
                index_async: true,
                strip_index_using: true,
                foreign_key_not_valid: false,
                check_not_valid: false,
            }
        );
        assert_eq!(
            lint_gate(ADD_FK).unwrap(),
            Rewrites {
                foreign_key_not_valid: true,
                ..Rewrites::default()
            }
        );
        for clean in [
            "DROP TABLE \"public\".\"b\"",
            "DROP INDEX \"public\".\"i\"",
            "ALTER TABLE \"public\".\"a\" DROP CONSTRAINT \"c\"",
            "ALTER TABLE \"public\".\"a\" ADD COLUMN \"note\" text",
            "ALTER TABLE ASYNC \"public\".\"c\" VALIDATE CONSTRAINT \"f\"",
        ] {
            assert_eq!(lint_gate(clean).unwrap(), Rewrites::default(), "{clean}");
        }
    }

    #[test]
    fn dsqlize_は_serial_で止まる() {
        assert!(dsqlize(&stmts(&["CREATE TABLE a (id serial PRIMARY KEY)"])).is_err());
        assert!(dsqlize(&stmts(&["ALTER TABLE a ALTER COLUMN c TYPE text"])).is_err());
        // キーワードは大文字小文字を問わず検出する（手書き schema.sql が素通りする形）
        assert!(dsqlize(&stmts(&["CREATE TABLE a (id SERIAL PRIMARY KEY)"])).is_err());
        // serial のシーケンス展開形（nextval）も止める
        assert!(
            dsqlize(&stmts(&[
                "CREATE TABLE a (id integer NOT NULL DEFAULT nextval('a_id_seq'::regclass))",
            ]))
            .is_err()
        );
    }

    const ADD_FK: &str = "ALTER TABLE ONLY \"public\".\"child\" ADD CONSTRAINT \"child_parent_id_fkey\" FOREIGN KEY (\"parent_id\") REFERENCES \"public\".\"parent\" (\"id\") ON UPDATE NO ACTION ON DELETE CASCADE";

    #[test]
    fn dsqlize_は外部キーを_not_valid_と_async_validate_の_2_文にする() {
        let out = dsqlize(&stmts(&[
            "CREATE INDEX \"i\" ON \"public\".\"child\" (\"parent_id\")",
            ADD_FK,
        ]))
        .unwrap();
        assert_eq!(
            out,
            vec![
                "CREATE INDEX ASYNC \"i\" ON \"public\".\"child\" (\"parent_id\")".to_string(),
                format!("{ADD_FK} NOT VALID"),
                "ALTER TABLE ASYNC \"public\".\"child\" VALIDATE CONSTRAINT \"child_parent_id_fkey\""
                    .to_string(),
            ]
        );
        // 引用符に空白・ピリオド・二重引用符を含む名前も、書かれた表記のまま VALIDATE に写す
        let out = dsqlize(&stmts(&[
            "ALTER TABLE ONLY \"my.s\".\"a b\" ADD CONSTRAINT \"fk \"\"x\"\"\" FOREIGN KEY (\"p, ADD q\") REFERENCES t (id) DEFERRABLE INITIALLY DEFERRED",
        ]))
        .unwrap();
        assert_eq!(
            out[1],
            "ALTER TABLE ASYNC \"my.s\".\"a b\" VALIDATE CONSTRAINT \"fk \"\"x\"\"\""
        );
        assert!(out[0].ends_with("DEFERRABLE INITIALLY DEFERRED NOT VALID"));
    }

    #[test]
    fn dsqlize_は_check_を_not_valid_と_async_validate_の_2_文にする() {
        // psqldef の出す形 (式の中に ARRAY と文字列)
        let add = "ALTER TABLE \"public\".\"items\" ADD CONSTRAINT \"items_status_check\" CHECK (status = ANY (ARRAY['a', 'not valid', 'x, drop y']))";
        assert_eq!(
            dsqlize(&stmts(&[add])).unwrap(),
            vec![
                format!("{add} NOT VALID"),
                "ALTER TABLE ASYNC \"public\".\"items\" VALIDATE CONSTRAINT \"items_status_check\""
                    .to_string(),
            ]
        );
        for (stmt, want) in [
            (
                "ALTER TABLE \"public\".\"items\" ADD CHECK (n < 100)",
                "名前の無い CHECK",
            ),
            (
                "ALTER TABLE \"public\".\"items\" ADD CONSTRAINT \"c\" CHECK (n < 100) NOT VALID",
                "NOT VALID 付き",
            ),
            (
                "ALTER TABLE \"public\".\"items\" ADD CONSTRAINT \"c\" CHECK (n < 100), ADD CONSTRAINT \"d\" CHECK (n > 0)",
                "複数のアクション",
            ),
        ] {
            let err = dsqlize(&stmts(&[stmt])).unwrap_err().to_string();
            assert!(err.contains(want), "{want} の説明がない: {err}");
            assert!(err.contains(stmt), "文が含まれない: {err}");
        }
    }

    #[test]
    fn dsqlize_は列の削除と既定値と_not_null_の解除を通す() {
        let list = [
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" DROP NOT NULL",
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" SET DEFAULT 5",
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"note\" DROP DEFAULT",
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"status\" SET DEFAULT 'a'",
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"at\" SET DEFAULT now()",
            "ALTER TABLE \"public\".\"items\" DROP COLUMN \"old\"",
        ];
        assert_eq!(dsqlize(&stmts(&list)).unwrap(), stmts(&list));
        for stmt in [
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" SET NOT NULL",
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" TYPE bigint",
            "ALTER TABLE \"public\".\"items\" ALTER COLUMN \"n\" SET DEFAULT nextval('s'::regclass)",
            "ALTER TABLE \"public\".\"items\" DROP COLUMN \"old\" CASCADE",
        ] {
            let err = dsqlize(&stmts(&[stmt])).unwrap_err().to_string();
            assert!(err.contains(stmt), "文が含まれない: {err}");
        }
    }

    #[test]
    fn dsqlize_は変換できない形の外部キーで止まる() {
        for (stmt, want) in [
            (
                "ALTER TABLE \"public\".\"c\" ADD FOREIGN KEY (\"p\") REFERENCES \"public\".\"p\" (\"id\")",
                "名前の無い外部キー",
            ),
            (
                "ALTER TABLE ONLY c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p (id) NOT VALID",
                "NOT VALID 付き",
            ),
            (
                "ALTER TABLE ONLY c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p (id), ADD CONSTRAINT g FOREIGN KEY (q) REFERENCES p (id)",
                "複数のアクション",
            ),
            (
                "ALTER TABLE ONLY c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p (id) MATCH FULL",
                "MATCH FULL",
            ),
            (
                "ALTER TABLE ONLY c ADD CONSTRAINT f FOREIGN KEY (p, q) REFERENCES p (a, b) ON DELETE SET NULL (q)",
                "SET NULL (列)",
            ),
            (
                "ALTER TABLE ONLY c ADD CONSTRAINT f FOREIGN KEY (p, q) REFERENCES p (a, b) ON DELETE SET DEFAULT  (q)",
                "SET DEFAULT (列)",
            ),
        ] {
            let err = dsqlize(&stmts(&[stmt])).unwrap_err().to_string();
            assert!(err.contains(want), "{want} の説明がない: {err}");
            assert!(err.contains(stmt), "文が含まれない: {err}");
        }
        // 列をしぼらない SET NULL / SET DEFAULT は通す
        assert!(
            dsqlize(&stmts(&[
                "ALTER TABLE ONLY c ADD CONSTRAINT f FOREIGN KEY (p) REFERENCES p (id) ON UPDATE SET DEFAULT ON DELETE SET NULL",
            ]))
            .is_ok()
        );
    }

    #[test]
    fn dsqlize_は_create_table_の中の外部キーを通し_export_に出ない形で止まる() {
        let inline = "CREATE TABLE a (id uuid, b_id uuid REFERENCES b (id), CONSTRAINT a_c_fkey FOREIGN KEY (c) REFERENCES c (id) ON DELETE CASCADE)";
        assert_eq!(
            dsqlize(&stmts(&[inline])).unwrap(),
            vec![inline.to_string()]
        );
        for stmt in [
            "CREATE TABLE a (id uuid, b_id uuid references b (id) match full)",
            "CREATE TABLE a (id uuid, b uuid, CONSTRAINT f FOREIGN KEY (id, b) REFERENCES c (x, y) ON DELETE SET NULL (b))",
        ] {
            assert!(dsqlize(&stmts(&[stmt])).is_err(), "止まるべき: {stmt}");
        }
        // 外部キーの無い表は、列の名前が match でも止めない
        assert!(dsqlize(&stmts(&["CREATE TABLE a (\"match\" text, full_name text)"])).is_ok());
    }

    #[test]
    fn normalize_export_は外部キーを末尾へ移し相互の順を保つ() {
        let fk = |t: &str, n: &str| {
            format!(
                "ALTER TABLE ONLY \"public\".\"{t}\" ADD CONSTRAINT \"{n}\" FOREIGN KEY (\"x\") REFERENCES \"public\".\"z\" (\"id\") ON UPDATE NO ACTION ON DELETE NO ACTION"
            )
        };
        let table =
            |t: &str| format!("CREATE TABLE \"public\".\"{t}\" (\n    \"id\" uuid NOT NULL\n)");
        let export = [
            table("a"),
            fk("a", "a_1_fkey"),
            fk("a", "a_2_fkey"),
            table("b"),
            "CREATE INDEX b_idx ON public.b USING btree (id) WHERE (id IS NOT NULL)".to_string(),
            fk("b", "b_1_fkey"),
            table("z"),
        ]
        .join(";\n\n")
            + ";\n";
        let want = [
            table("a"),
            table("b"),
            "CREATE INDEX b_idx ON public.b (id) WHERE (id IS NOT NULL)".to_string(),
            table("z"),
            fk("a", "a_1_fkey"),
            fk("a", "a_2_fkey"),
            fk("b", "b_1_fkey"),
        ]
        .join(";\n\n")
            + ";\n";
        let normalized = normalize_export(&export, false);
        assert_eq!(normalized, want);
        assert_eq!(normalize_export(&normalized, false), normalized);
        assert_eq!(normalize_export(&export, true), want);
    }

    #[test]
    fn dsqlize_は_baseline_なしでは_drop_constraint_を通さない() {
        // 純関数の経路では種別を検証できないので、正しい形でも Err にして新 API へ誘導する
        let stmt = "ALTER TABLE \"public\".\"items\" DROP CONSTRAINT \"items_status_check\"";
        let err = dsqlize(&stmts(&[stmt])).unwrap_err().to_string();
        assert!(err.contains("dsqlize_with_baseline"), "誘導がない: {err}");
        assert!(err.contains(stmt), "文が含まれない: {err}");
    }

    #[test]
    fn transform_は_baseline_ありなら_drop_constraint_の形だけ検証して素通しする() {
        let stmt = "ALTER TABLE \"public\".\"items\" DROP CONSTRAINT \"items_status_check\"";
        assert_eq!(transform(stmt, true).unwrap(), vec![stmt.to_string()]);
        for bad in [
            "ALTER TABLE \"public\".\"a\" DROP CONSTRAINT IF EXISTS \"c\"",
            "ALTER TABLE \"public\".\"a\" DROP CONSTRAINT \"c\" CASCADE",
            "ALTER TABLE \"public\".\"a\" DROP CONSTRAINT \"c\", ADD COLUMN \"x\" text",
            "ALTER TABLE \"a\" DROP CONSTRAINT \"c\"",
            // UNIQUE の ADD CONSTRAINT は Other
            "ALTER TABLE \"public\".\"a\" ADD CONSTRAINT \"c\" UNIQUE (x)",
        ] {
            let err = transform(bad, true).unwrap_err();
            assert!(err.to_string().contains(bad), "文が含まれない: {err}");
        }
    }

    fn target(schema: &str, table: &str, constraint: &str) -> DropConstraintTarget {
        DropConstraintTarget {
            schema: schema.into(),
            table: table.into(),
            constraint: constraint.into(),
        }
    }

    #[test]
    fn parse_drop_constraint_は引用識別子を読む() {
        for (stmt, want) in [
            (
                "ALTER TABLE \"public\".\"items\" DROP CONSTRAINT \"items_status_check\"",
                target("public", "items", "items_status_check"),
            ),
            // 末尾の `;` は許容する
            (
                "ALTER TABLE \"public\".\"items\" DROP CONSTRAINT \"items_status_check\";",
                target("public", "items", "items_status_check"),
            ),
            // 引用なしは小文字に畳む (PG の folding)
            (
                "ALTER TABLE App.Items DROP CONSTRAINT Items_Check",
                target("app", "items", "items_check"),
            ),
            // 引用識別子の中の空白・ピリオド・二重引用符
            (
                "ALTER TABLE \"my schema\".\"items.v2\" DROP CONSTRAINT \"status \"\"check\"\"\"",
                target("my schema", "items.v2", "status \"check\""),
            ),
        ] {
            assert_eq!(
                parse_drop_constraint(stmt).unwrap(),
                want,
                "解析結果が違う: {stmt}"
            );
        }
    }

    #[test]
    fn parse_drop_constraint_は対応外の形を拒否する() {
        for stmt in [
            "ALTER TABLE s.a DROP CONSTRAINT IF EXISTS c",
            "ALTER TABLE s.a DROP CONSTRAINT c CASCADE",
            "ALTER TABLE s.a DROP CONSTRAINT c RESTRICT",
            "ALTER TABLE s.a DROP CONSTRAINT c, DROP CONSTRAINT d",
            "ALTER TABLE s.a ADD CONSTRAINT c CHECK (x > 0)",
            "ALTER TABLE a DROP CONSTRAINT c", // schema 修飾なし
            "ALTER TABLE \"a\" DROP CONSTRAINT \"c\"", // schema 修飾なし (引用付き)
            "ALTER TABLE \"s\".\"a DROP CONSTRAINT c", // 閉じていない引用
            "ALTER TABLE s.\"\" DROP CONSTRAINT c", // 空の識別子
            "ALTER TABLE s.1a DROP CONSTRAINT c", // 数字始まり
            "ALTER TABLE a.b.c DROP CONSTRAINT d", // 3 段修飾
            "ALTER TABLE s.a DROP CONSTRAINT", // 制約名なし
            "ALTER TABLE s.a DROP CONSTRAINT  c", // 余分な空白 (psqldef の表記でない)
            "alter table s.a drop constraint c", // 小文字キーワード
        ] {
            assert!(
                parse_drop_constraint(stmt).is_err(),
                "拒否されるべき: {stmt}"
            );
        }
    }

    #[test]
    fn check_drop_constraint_type_は_check_と_unique_と外部キーだけ通す() {
        let t = target("public", "items", "items_status_check");
        assert!(check_drop_constraint_type(&t, Some("c")).is_ok());
        assert!(check_drop_constraint_type(&t, Some("u")).is_ok());
        assert!(check_drop_constraint_type(&t, Some("f")).is_ok());
        for (contype, kind) in [
            (Some("p"), "PRIMARY KEY"),
            (Some("x"), "EXCLUDE"),
            (Some("?"), "不明な種別"),
        ] {
            let err = check_drop_constraint_type(&t, contype)
                .unwrap_err()
                .to_string();
            assert!(err.contains(kind), "種別名が含まれない: {err}");
            assert!(
                err.contains("items_status_check"),
                "制約名が含まれない: {err}"
            );
        }
        // PK は DSQL の実測エラー文を添えて手書きへ誘導する
        let err = check_drop_constraint_type(&t, Some("p"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unsupported ALTER TABLE DROP CONSTRAINT"),
            "{err}"
        );
        let err = check_drop_constraint_type(&t, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("baseline"), "baseline 不在の説明がない: {err}");
    }

    #[test]
    fn normalize_export_は_drop_constraint_をそのまま通す() {
        let sql = "ALTER TABLE \"public\".\"items\" DROP CONSTRAINT \"items_status_check\";\n";
        assert_eq!(normalize_export(sql, false), sql);
    }

    #[test]
    fn normalize_export_は_using_btree_と運用テーブルを除去する() {
        let export = "CREATE TABLE \"public\".\"a\" (\n    \"id\" uuid NOT NULL\n);\n\nCREATE TABLE \"public\".\"schema_migrations\" (\n    \"version\" text NOT NULL\n);\n\nCREATE TABLE \"public\".\"schema_migration_progress\" (\n    \"version\" text NOT NULL\n);\n\nCREATE INDEX idx_a ON public.a USING btree (id);\n";
        let normalized = normalize_export(export, false);
        assert_eq!(
            normalized,
            "CREATE TABLE \"public\".\"a\" (\n    \"id\" uuid NOT NULL\n);\n\nCREATE INDEX idx_a ON public.a (id);\n"
        );
        // 正規形は冪等（もう一度通しても変わらない）
        assert_eq!(normalize_export(&normalized, false), normalized);
    }

    #[test]
    fn statement_kind_は文を分類する() {
        use StatementKind::*;
        for (stmt, want) in [
            ("CREATE TABLE \"public\".\"a\" (\"id\" uuid)", CreateTable),
            ("CREATE INDEX i ON public.a (c)", CreateIndex),
            ("CREATE UNIQUE INDEX u ON public.a (c)", CreateIndex),
            ("DROP TABLE \"public\".\"a\"", Drop),
            ("DROP INDEX i", Drop),
            (
                "ALTER TABLE \"public\".\"a\" ADD COLUMN \"c\" text",
                AlterTableAddColumn,
            ),
            (
                "ALTER TABLE \"public\".\"items\" DROP CONSTRAINT \"items_status_check\"",
                AlterTableDropConstraint,
            ),
            (
                "ALTER TABLE a ADD CONSTRAINT c CHECK (x > 0)",
                AlterTableAddCheck,
            ),
            ("ALTER TABLE a ADD CHECK (x > 0)", AlterTableAddCheck),
            // 外部キーと CHECK 以外の ADD CONSTRAINT は機械変換しない (Other = fail-loud)
            ("ALTER TABLE a ADD CONSTRAINT c UNIQUE (x)", Other),
            ("ALTER TABLE a ADD CONSTRAINT c PRIMARY KEY (x)", Other),
            (
                "ALTER TABLE \"public\".\"a\" DROP COLUMN \"c\"",
                AlterTableDropColumn,
            ),
            (
                "ALTER TABLE \"public\".\"a\" DROP COLUMN \"c\" CASCADE",
                Other,
            ),
            (
                "ALTER TABLE \"public\".\"a\" DROP COLUMN IF EXISTS \"c\"",
                Other,
            ),
            (
                "ALTER TABLE \"public\".\"a\" DROP COLUMN \"c\", DROP COLUMN \"d\"",
                Other,
            ),
            (
                "ALTER TABLE \"public\".\"a\" ALTER COLUMN \"c\" SET DEFAULT 'x, DROP COLUMN y'",
                AlterTableAlterColumn,
            ),
            (
                "ALTER TABLE \"public\".\"a\" ALTER COLUMN \"c\" DROP DEFAULT",
                AlterTableAlterColumn,
            ),
            (
                "ALTER TABLE \"public\".\"a\" ALTER COLUMN \"c\" DROP NOT NULL",
                AlterTableAlterColumn,
            ),
            // DSQL が拒否する ALTER COLUMN は Other
            (
                "ALTER TABLE \"public\".\"a\" ALTER COLUMN \"c\" SET NOT NULL",
                Other,
            ),
            (
                "ALTER TABLE \"public\".\"a\" ALTER COLUMN \"c\" TYPE bigint",
                Other,
            ),
            (
                "ALTER TABLE ONLY \"public\".\"c\" ADD CONSTRAINT \"c_p_fkey\" FOREIGN KEY (\"p\") REFERENCES \"public\".\"p\" (\"id\")",
                AlterTableAddForeignKey,
            ),
            (
                "ALTER TABLE \"public\".\"c\" ADD CONSTRAINT c_p_fkey FOREIGN KEY (p) REFERENCES p (id)",
                AlterTableAddForeignKey,
            ),
            // 名前の無い形も外部キーとして分類する (変換時に、名前付きで書くよう止める)
            (
                "ALTER TABLE \"public\".\"c\" ADD FOREIGN KEY (\"p\") REFERENCES \"public\".\"p\" (\"id\")",
                AlterTableAddForeignKey,
            ),
            // 制約の名前が "… FOREIGN KEY" を含むだけの CHECK は CHECK として分類する
            (
                "ALTER TABLE a ADD CONSTRAINT \"x FOREIGN KEY\" CHECK (x > 0)",
                AlterTableAddCheck,
            ),
            // ONLY 付きの DROP CONSTRAINT は psqldef の表記でないので通さない
            (
                "ALTER TABLE ONLY \"public\".\"a\" DROP CONSTRAINT \"c\"",
                Other,
            ),
            // 引用識別子の中の " DROP CONSTRAINT " には反応しない (正当な ADD COLUMN)
            (
                "ALTER TABLE \"public\".\"items DROP CONSTRAINT archive\" ADD COLUMN \"x\" text",
                AlterTableAddColumn,
            ),
            ("ALTER TABLE a ALTER COLUMN c TYPE text", Other),
            // psqldef の生成表記 (キーワード大文字) 以外は Other = fail-loud に倒す
            ("create table a (id uuid)", Other),
        ] {
            assert_eq!(StatementKind::of(stmt), want, "分類が想定と違う: {stmt}");
        }
    }

    #[test]
    fn normalize_export_は運用テーブル名を含むだけの別テーブルを除去しない() {
        // 名前が部分一致するだけのユーザーテーブルは残す（旧実装は substring 判定で
        // 黙って落としており、ドリフト検査が偽陰性になっていた）
        let export = "CREATE TABLE \"public\".\"user_schema_migrations_log\" (\n    \"id\" uuid NOT NULL\n);\n";
        assert_eq!(normalize_export(export, false), export);

        // 運用テーブル名と同名の「カラム」を持つテーブルも残す
        let export =
            "CREATE TABLE \"public\".\"a\" (\n    \"schema_migrations\" text NOT NULL\n);\n";
        assert_eq!(normalize_export(export, false), export);

        // 運用テーブルへの index は対象テーブル名の一致で除去する
        let export = "CREATE INDEX idx ON public.schema_migration_progress (version);\n\nCREATE INDEX idx_a ON public.a (id);\n";
        assert_eq!(
            normalize_export(export, false),
            "CREATE INDEX idx_a ON public.a (id);\n"
        );

        // DSQL の catalog リーク（`<table>_index`）越しでも運用テーブルを除去できる
        let export = "CREATE UNIQUE INDEX pkey ON public.schema_migrations_index (version);\n";
        assert_eq!(normalize_export(export, true), "");
    }

    #[test]
    fn normalize_export_は_dsql_catalog_の_index_suffix_を除去する() {
        let export = "CREATE UNIQUE INDEX a_key ON public.a_index (slug);\n";
        assert_eq!(
            normalize_export(export, true),
            "CREATE UNIQUE INDEX a_key ON public.a (slug);\n"
        );
        // ローカル PG からの export では除去しない
        assert_eq!(normalize_export(export, false), export);
    }

    #[test]
    fn normalize_export_はカラム行をソートし制約を後ろに回す() {
        let export = "CREATE TABLE \"public\".\"a\" (\n    \"b\" text NOT NULL,\n    CONSTRAINT a_pkey PRIMARY KEY (\"id\"),\n    \"id\" uuid NOT NULL,\n    \"a\" integer\n);\n";
        let normalized = normalize_export(export, false);
        assert_eq!(
            normalized,
            "CREATE TABLE \"public\".\"a\" (\n    \"a\" integer,\n    \"b\" text NOT NULL,\n    \"id\" uuid NOT NULL,\n    CONSTRAINT a_pkey PRIMARY KEY (\"id\")\n);\n"
        );
        // カラム順が違う DB からの export でも同じ正規形になる
        let export_reordered = "CREATE TABLE \"public\".\"a\" (\n    \"id\" uuid NOT NULL,\n    \"a\" integer,\n    \"b\" text NOT NULL,\n    CONSTRAINT a_pkey PRIMARY KEY (\"id\")\n);\n";
        assert_eq!(normalize_export(export_reordered, false), normalized);
    }

    #[test]
    fn normalize_export_は_dsql_の主キー_include_を除去する() {
        let export = "CREATE TABLE \"public\".\"a\" (\n    \"id\" uuid NOT NULL,\n    \"b\" text,\n    \"c\" integer,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"id\") INCLUDE (\"b\", \"c\")\n);\n";
        let want = "CREATE TABLE \"public\".\"a\" (\n    \"b\" text,\n    \"c\" integer,\n    \"id\" uuid NOT NULL,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"id\")\n);\n";
        assert_eq!(normalize_export(export, true), want);
        // 制約行が途中にあり末尾カンマが付く形・複合主キーでも除去する
        let export = "CREATE TABLE \"public\".\"a\" (\n    \"x\" uuid NOT NULL,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"x\", \"y\") INCLUDE (\"z\"),\n    \"y\" uuid NOT NULL,\n    \"z\" text\n);\n";
        assert_eq!(
            normalize_export(export, true),
            "CREATE TABLE \"public\".\"a\" (\n    \"x\" uuid NOT NULL,\n    \"y\" uuid NOT NULL,\n    \"z\" text,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"x\", \"y\")\n);\n"
        );
        // INCLUDE なし (旧 psqldef) とも同じ正規形になる
        let old = "CREATE TABLE \"public\".\"a\" (\n    \"id\" uuid NOT NULL,\n    \"b\" text,\n    \"c\" integer,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"id\")\n);\n";
        assert_eq!(normalize_export(old, true), want);
    }

    #[test]
    fn normalize_export_は全列でない主キー_include_とローカル_export_を残す() {
        // 主キー以外の全列と一致しない INCLUDE は意図不明なのでドリフトとして見せる
        let export = "CREATE TABLE \"public\".\"a\" (\n    \"b\" text,\n    \"c\" integer,\n    \"id\" uuid NOT NULL,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"id\") INCLUDE (\"b\")\n);\n";
        assert_eq!(normalize_export(export, true), export);
        // ローカル PG からの export では INCLUDE に触らない
        let export = "CREATE TABLE \"public\".\"a\" (\n    \"b\" text,\n    \"id\" uuid NOT NULL,\n    CONSTRAINT \"a_pkey\" PRIMARY KEY (\"id\") INCLUDE (\"b\")\n);\n";
        assert_eq!(normalize_export(export, false), export);
    }
}
