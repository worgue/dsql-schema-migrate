//! 外部キーと partial index の結合テスト（ローカル PG + psqldef が要る）。
//!
//! 環境変数 `DSQL_SCHEMA_TEST_PG_HOST`（例: `127.0.0.1`）が設定されているときだけ走り、
//! 無ければ skip する（`tests/diff_drop_constraint.rs` と同じ規約。CI では PostgreSQL
//! service を立てて必ず走らせる）。
//!
//! 確認すること:
//! - 正規形（末尾の `ALTER TABLE ONLY ... ADD CONSTRAINT ... FOREIGN KEY`）で書いた外部キーが、
//!   新しい表・既存の表のどちらでも `NOT VALID` + `ALTER TABLE ASYNC ... VALIDATE CONSTRAINT` の
//!   2 文になる。partial index は `CREATE INDEX ASYNC ... WHERE` になる
//! - 生成した migration を手元の PG へ再生でき、2 回目の `diff` が差分なし。
//!   `rebuild-lab` が通り、lab の `export --check` が schema.sql と一致する
//! - 外部キーの動作の変更（DROP → ADD）・削除と、参照先の UNIQUE index の削除が、再生できる順で出る
//! - 既存の表へ列と名前付きの外部キーを同時に足せる
//! - CREATE TABLE の中に書いた外部キーは変換を通るが、正規形でないので `export --check` が
//!   違いを出す。既存の表への列内 `REFERENCES`（名前の無い `ADD FOREIGN KEY`）は止まる
//! - `rename-table` が外部キーの名前を追従し、参照元の外部キーを注記する
//! - CHECK の追加が `NOT VALID` + 検証の 2 文になり、列の既定値の設定・解除、NOT NULL の解除、
//!   列の削除（`--enable-drop` が要る）が `diff` から `export --check` まで通る

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use dsql_schema_migrate::connect::{self, DbSource};
use sea_orm::ConnectionTrait;

/// migrations/ の初期状態（DSQL 方言）。
const INIT: &str = r#"CREATE TABLE "public"."child" (
    "code" text,
    "id" uuid NOT NULL,
    "parent_id" uuid NOT NULL,
    CONSTRAINT child_pkey PRIMARY KEY ("id")
);

CREATE TABLE "public"."parent" (
    "code" text NOT NULL,
    "id" uuid NOT NULL,
    CONSTRAINT parent_pkey PRIMARY KEY ("id")
);

CREATE UNIQUE INDEX ASYNC parent_code_key ON public.parent (code);
"#;

const CHILD: &str = r#"CREATE TABLE "public"."child" (
    "code" text,
    "id" uuid NOT NULL,
    "parent_id" uuid NOT NULL,
    CONSTRAINT child_pkey PRIMARY KEY ("id")
);
"#;

const GRAND: &str = r#"CREATE TABLE "public"."grand" (
    "child_id" uuid,
    "id" uuid NOT NULL,
    CONSTRAINT grand_pkey PRIMARY KEY ("id")
);

CREATE INDEX grand_child_idx ON public.grand (child_id) WHERE (child_id IS NOT NULL);
"#;

const PARENT: &str = r#"CREATE TABLE "public"."parent" (
    "code" text NOT NULL,
    "id" uuid NOT NULL,
    CONSTRAINT parent_pkey PRIMARY KEY ("id")
);
"#;

const PARENT_WITH_OWNER: &str = r#"CREATE TABLE "public"."parent" (
    "code" text NOT NULL,
    "id" uuid NOT NULL,
    "owner_id" uuid,
    CONSTRAINT parent_pkey PRIMARY KEY ("id")
);
"#;

const PARENT_CODE_KEY: &str = "CREATE UNIQUE INDEX parent_code_key ON public.parent (code);\n";

/// 正規形の外部キー 1 文（psqldef の export は ON UPDATE / ON DELETE を常に出す）。
fn fk(table: &str, name: &str, column: &str, target: &str, on_delete: &str) -> String {
    format!(
        "ALTER TABLE ONLY \"public\".\"{table}\" ADD CONSTRAINT \"{name}\" FOREIGN KEY (\"{column}\") \
         REFERENCES \"public\".{target} ON UPDATE NO ACTION ON DELETE {on_delete};\n"
    )
}

/// 文の塊を正規形の schema.sql（空行 1 つ区切り）にする。
fn schema(parts: &[&str]) -> String {
    parts.join("\n")
}

struct Env {
    host: String,
    user: String,
    project: PathBuf,
    scratch_db: String,
    lab_db: String,
}

impl Env {
    fn detect() -> Option<Self> {
        let host = std::env::var("DSQL_SCHEMA_TEST_PG_HOST")
            .ok()
            .filter(|v| !v.is_empty())?;
        let user = std::env::var("DSQL_SCHEMA_TEST_PG_USER").unwrap_or_else(|_| "postgres".into());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let run_id = format!("{}_{nanos}", std::process::id());
        let project = std::env::temp_dir().join(format!("dsql-schema-migrate-fk-{run_id}"));
        fs::create_dir_all(project.join("migrations")).unwrap();
        fs::write(project.join("migrations/20260101000000_init.sql"), INIT).unwrap();
        Some(Self {
            host,
            user,
            project,
            scratch_db: format!("_dsql_scratch_fk_{run_id}"),
            lab_db: format!("_dsql_lab_fk_{run_id}"),
        })
    }

    /// CLI を起動し、(終了コード, stdout, stderr) を返す。
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_dsql-schema-migrate"))
            .current_dir(&self.project)
            .args(args)
            .args(["--pg-host", &self.host, "--pg-user", &self.user])
            .output()
            .expect("CLI を起動できない");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// migration のファイル名は秒単位の時刻で始まる。同じ秒に 2 件作ると適用順が名前の
    /// 辞書順になってしまうので、生成の前に秒をまたぐ。
    fn next_second() {
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }

    fn migrations(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.project.join("migrations"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// schema.sql を書いて `diff` し、増えた migration の文（コメント・空行を除いた行）を返す。
    /// 続けて 2 回目の `diff` が差分なし（= 生成した migration を手元の PG へ再生でき、
    /// 再生結果が schema.sql と一致する）ことも確かめる。
    fn diff_ok(&self, name: &str, schema: &str, enable_drop: bool) -> Vec<String> {
        fs::write(self.project.join("schema.sql"), schema).unwrap();
        let before = self.migrations();
        Self::next_second();
        let mut args = vec!["diff", name, "--scratch-db", &self.scratch_db];
        if enable_drop {
            args.push("--enable-drop");
        }
        let (code, stdout, stderr) = self.run(&args);
        assert_eq!(code, 0, "diff {name} は通るべき: {stderr}");
        let generated: Vec<String> = self
            .migrations()
            .into_iter()
            .filter(|n| !before.contains(n))
            .collect();
        assert_eq!(generated.len(), 1, "migration が 1 件増える: {stdout}");
        let content =
            fs::read_to_string(self.project.join("migrations").join(&generated[0])).unwrap();

        let after = self.migrations();
        args[1] = "again";
        let (code, stdout, stderr) = self.run(&args);
        assert_eq!(code, 0, "2 回目の diff は通るべき: {stderr}");
        assert!(stdout.contains("差分なし"), "差分が残っている: {stdout}");
        assert_eq!(
            self.migrations(),
            after,
            "2 回目の diff が migration を作った"
        );

        content
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with("--"))
            .map(str::to_owned)
            .collect()
    }

    /// 今の schema.sql で `rebuild-lab` し、lab の `export --check` の終了コードを返す。
    fn lab_check(&self) -> i32 {
        let (code, _, stderr) = self.run(&["rebuild-lab", "--lab-db", &self.lab_db]);
        assert_eq!(code, 0, "rebuild-lab は通るべき: {stderr}");
        self.run(&["export", "--db", &self.lab_db, "--check"]).0
    }

    async fn drop_dbs(&self) {
        let admin = connect::connect(&DbSource::Direct(connect::local_url(
            &self.user, &self.host, 5432, "postgres",
        )))
        .await
        .expect("ローカル PG に接続できない");
        for db in [&self.scratch_db, &self.lab_db] {
            admin
                .execute_unprepared(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
                .await
                .unwrap();
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.project);
    }
}

#[test]
fn 外部キーと_partial_index_は_diff_から_export_まで通る() {
    let Some(env) = Env::detect() else {
        eprintln!(
            "skip: DSQL_SCHEMA_TEST_PG_HOST が未設定 (ローカル PG + psqldef が要る結合テスト)"
        );
        return;
    };
    let child_code = fk(
        "child",
        "child_code_fkey",
        "code",
        "\"parent\" (\"code\")",
        "NO ACTION",
    );
    let child_parent = |on_delete: &str| {
        fk(
            "child",
            "child_parent_id_fkey",
            "parent_id",
            "\"parent\" (\"id\")",
            on_delete,
        )
    };
    let grand_child = fk(
        "grand",
        "grand_child_id_fkey",
        "child_id",
        "\"child\" (\"id\")",
        "SET NULL",
    );
    let validate = |table: &str, name: &str| {
        format!("ALTER TABLE ASYNC \"public\".\"{table}\" VALIDATE CONSTRAINT \"{name}\";")
    };
    let not_valid = |stmt: &str| format!("{} NOT VALID;", stmt.trim_end().trim_end_matches(';'));

    // 1. 既存の表 (child) と新しい表 (grand) に外部キーを足す。grand には partial index も付ける。
    //    child の外部キーは、この並びでは参照先 (parent) の CREATE TABLE より前の表のもの
    let cascade = child_parent("CASCADE");
    let v1 = schema(&[
        CHILD,
        GRAND,
        PARENT,
        PARENT_CODE_KEY,
        &child_code,
        &cascade,
        &grand_child,
    ]);
    let body = env.diff_ok("add_fk", &v1, false);
    let tail: Vec<&str> = body
        .iter()
        .rev()
        .take(7)
        .rev()
        .map(String::as_str)
        .collect();
    assert_eq!(
        tail,
        [
            "CREATE INDEX ASYNC grand_child_idx ON public.grand (child_id) WHERE (child_id IS NOT NULL);",
            &not_valid(&child_code),
            &validate("child", "child_code_fkey"),
            &not_valid(&cascade),
            &validate("child", "child_parent_id_fkey"),
            &not_valid(&grand_child),
            &validate("grand", "grand_child_id_fkey"),
        ],
        "生成文が違う: {body:#?}"
    );
    assert_eq!(
        env.lab_check(),
        0,
        "lab の export が schema.sql と一致しない"
    );

    // 2. 動作の変更 (CASCADE → RESTRICT)・外部キーの削除・その参照先だった UNIQUE index の削除。
    //    外部キーの DROP が index の DROP より先に出る (逆だと再生できない)
    let restrict = child_parent("RESTRICT");
    let v2 = schema(&[CHILD, GRAND, PARENT, &restrict, &grand_child]);
    let body = env.diff_ok("change_fk", &v2, true);
    assert_eq!(
        body,
        [
            "ALTER TABLE \"public\".\"child\" DROP CONSTRAINT \"child_parent_id_fkey\";".to_owned(),
            not_valid(&restrict),
            validate("child", "child_parent_id_fkey"),
            "ALTER TABLE \"public\".\"child\" DROP CONSTRAINT \"child_code_fkey\";".to_owned(),
            "DROP INDEX \"public\".\"parent_code_key\";".to_owned(),
        ]
    );
    assert_eq!(env.lab_check(), 0);

    // 3. 既存の表へ列と名前付きの外部キーを同時に足す
    let parent_owner = fk(
        "parent",
        "parent_owner_id_fkey",
        "owner_id",
        "\"child\" (\"id\")",
        "NO ACTION",
    );
    let v3 = schema(&[
        CHILD,
        GRAND,
        PARENT_WITH_OWNER,
        &restrict,
        &grand_child,
        &parent_owner,
    ]);
    let body = env.diff_ok("add_column_fk", &v3, false);
    assert_eq!(
        body,
        [
            "ALTER TABLE \"public\".\"parent\" ADD COLUMN \"owner_id\" uuid;".to_owned(),
            not_valid(&parent_owner),
            validate("parent", "parent_owner_id_fkey"),
        ]
    );
    assert_eq!(env.lab_check(), 0);

    // 4. 既存の表への列内 REFERENCES は名前の無い ADD FOREIGN KEY になるので止まり、
    //    migration を残さない
    let before = env.migrations();
    let inline_column = v3.replace(
        "    \"child_id\" uuid,\n",
        "    \"child_id\" uuid,\n    \"parent_id\" uuid REFERENCES \"public\".\"parent\" (\"id\"),\n",
    );
    assert_ne!(inline_column, v3);
    fs::write(env.project.join("schema.sql"), &inline_column).unwrap();
    let (code, _, stderr) = env.run(&["diff", "inline", "--scratch-db", &env.scratch_db]);
    assert_eq!(code, 1, "名前の無い外部キーは止まるべき");
    assert!(stderr.contains("名前の無い外部キー"), "{stderr}");
    assert_eq!(env.migrations(), before);

    // 5. 新しい表の CREATE TABLE の中に書いた外部キーは変換を通り、再生もできる。ただし
    //    正規形ではないので、export --check は違いを出す (exit 2)
    let z1 = "CREATE TABLE \"public\".\"z1\" (\n    \"id\" uuid NOT NULL,\n    \
              \"p\" uuid REFERENCES \"public\".\"parent\" (\"id\"),\n    \
              CONSTRAINT z1_pkey PRIMARY KEY (\"id\")\n);\n";
    let v5 = format!("{v3}\n{z1}");
    let body = env.diff_ok("inline_table", &v5, false);
    assert!(
        body.iter()
            .any(|l| l.contains("REFERENCES \"public\".\"parent\"")),
        "CREATE TABLE の中の外部キーが落ちた: {body:#?}"
    );
    assert!(!body.iter().any(|l| l.contains("VALIDATE")), "{body:#?}");
    assert_eq!(
        env.lab_check(),
        2,
        "正規形でない書き方はドリフトとして見える"
    );
    // 後続の手順のために z1 を消す (参照している側の表なので DROP TABLE だけで済む)
    let body = env.diff_ok("drop_inline_table", &v3, true);
    assert_eq!(body, ["DROP TABLE \"public\".\"z1\";"]);

    // 6. rename-table: 外部キーの名前を追従し、child を参照している外部キーを注記する
    let before = env.migrations();
    Env::next_second();
    let (code, _, stderr) = env.run(&[
        "rename-table",
        "child",
        "kid",
        "--scratch-db",
        &env.scratch_db,
    ]);
    assert_eq!(code, 0, "rename-table は通るべき: {stderr}");
    let generated: Vec<String> = env
        .migrations()
        .into_iter()
        .filter(|n| !before.contains(n))
        .collect();
    let content = fs::read_to_string(env.project.join("migrations").join(&generated[0])).unwrap();
    let body: Vec<&str> = content
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .collect();
    assert_eq!(
        body,
        [
            "ALTER TABLE \"public\".\"child\" RENAME TO \"kid\";",
            "ALTER TABLE \"public\".\"kid\" RENAME CONSTRAINT \"child_parent_id_fkey\" TO \"kid_parent_id_fkey\";",
            "ALTER TABLE \"public\".\"kid\" RENAME CONSTRAINT \"child_pkey\" TO \"kid_pkey\";",
        ]
    );
    for referencing in ["grand_child_id_fkey", "parent_owner_id_fkey"] {
        assert!(
            content.lines().any(|l| l.starts_with("-- - ")
                && l.contains(referencing)
                && l.contains("REFERENCES")),
            "参照元 {referencing} の注記が無い: {content}"
        );
    }
    // schema.sql を新しい名前に直すと差分なし (表は名前順なので kid は grand の後ろへ移る)
    let renamed = schema(&[
        GRAND,
        &CHILD.replace("child", "kid"),
        PARENT_WITH_OWNER,
        &grand_child.replace("\"child\"", "\"kid\""),
        &restrict.replace("child", "kid"),
        &parent_owner.replace("\"child\"", "\"kid\""),
    ]);
    fs::write(env.project.join("schema.sql"), &renamed).unwrap();
    let after = env.migrations();
    let (code, stdout, stderr) =
        env.run(&["diff", "after_rename", "--scratch-db", &env.scratch_db]);
    assert_eq!(code, 0, "diff は通るべき: {stderr}");
    assert!(stdout.contains("差分なし"), "差分が残っている: {stdout}");
    assert_eq!(env.migrations(), after);
    assert_eq!(env.lab_check(), 0, "rename 後の schema.sql が正規形でない");

    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(env.drop_dbs());
}

/// psqldef の export は、1 列だけを見る CHECK を列の定義の中に出す。
const CHILD_CHECKED: &str = r#"CREATE TABLE "public"."child" (
    "code" text DEFAULT 'none'::text CONSTRAINT child_code_check CHECK (code <> ''::text),
    "id" uuid NOT NULL,
    "parent_id" uuid,
    CONSTRAINT child_pkey PRIMARY KEY ("id")
);
"#;

const CHILD_SLIM: &str = r#"CREATE TABLE "public"."child" (
    "id" uuid NOT NULL,
    "parent_id" uuid,
    CONSTRAINT child_pkey PRIMARY KEY ("id")
);
"#;

#[test]
fn check_の追加と列の変更は_diff_から_export_まで通る() {
    let Some(env) = Env::detect() else {
        eprintln!(
            "skip: DSQL_SCHEMA_TEST_PG_HOST が未設定 (ローカル PG + psqldef が要る結合テスト)"
        );
        return;
    };

    // 1. 既存の表に CHECK を足し、既定値を設定し、NOT NULL を外す
    let v1 = schema(&[CHILD_CHECKED, PARENT, PARENT_CODE_KEY]);
    let body = env.diff_ok("check_and_columns", &v1, false);
    assert_eq!(
        body,
        [
            "ALTER TABLE \"public\".\"child\" ALTER COLUMN \"code\" SET DEFAULT 'none';",
            "ALTER TABLE \"public\".\"child\" ALTER COLUMN \"parent_id\" DROP NOT NULL;",
            "ALTER TABLE \"public\".\"child\" ADD CONSTRAINT \"child_code_check\" CHECK (code <> '') NOT VALID;",
            "ALTER TABLE ASYNC \"public\".\"child\" VALIDATE CONSTRAINT \"child_code_check\";",
        ]
    );
    assert_eq!(env.lab_check(), 0, "export --check が違いを出した");

    // 2. 列の削除は --enable-drop なしでは止まり、付けると通る (列に掛かる CHECK ごと落とす)
    let v2 = schema(&[CHILD_SLIM, PARENT, PARENT_CODE_KEY]);
    fs::write(env.project.join("schema.sql"), &v2).unwrap();
    let before = env.migrations();
    let (code, _, stderr) = env.run(&["diff", "drop_column", "--scratch-db", &env.scratch_db]);
    assert_ne!(code, 0, "列の削除は --enable-drop なしでは止まるべき");
    assert!(stderr.contains("--enable-drop"), "{stderr}");
    assert_eq!(env.migrations(), before);
    let body = env.diff_ok("drop_column", &v2, true);
    assert!(
        body.contains(&"ALTER TABLE \"public\".\"child\" DROP COLUMN \"code\";".to_owned()),
        "列の削除が無い: {body:?}"
    );
    assert_eq!(env.lab_check(), 0, "export --check が違いを出した");

    // 3. 既定値の解除
    let v3 = v1.replace(" DEFAULT 'none'::text", "");
    let body = env.diff_ok("restore", &v3, false);
    assert!(
        body.iter().all(|l| !l.contains("DEFAULT")),
        "新しい列に既定値が付いた: {body:?}"
    );
    let v4 = v3.replace(
        "\"parent_id\" uuid,",
        "\"parent_id\" uuid DEFAULT gen_random_uuid(),",
    );
    env.diff_ok("set_default", &v4, false);
    let body = env.diff_ok("drop_default", &v3, false);
    assert_eq!(
        body,
        ["ALTER TABLE \"public\".\"child\" ALTER COLUMN \"parent_id\" DROP DEFAULT;"]
    );
    assert_eq!(env.lab_check(), 0, "export --check が違いを出した");

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(env.drop_dbs());
}
