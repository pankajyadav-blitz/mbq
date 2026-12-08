//! The real `mbq` binary against a mock Metabase: exit codes, piped output,
//! `--explain` / `--stats` snapshots, history + clear, and no secret anywhere.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Output;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PASSWORD: &str = "cli-S3cret-pass-987";
const TOKEN: &str = "abcdefab-1234-5678-9abc-def012345678";

async fn server() -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": TOKEN})))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/database"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
        {"id": 6, "name": "nushop", "engine": "bigquery-cloud-sdk"},
        {"id": 2, "name": "wmall-database", "engine": "redshift"}
    ], "total": 2})))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/user/current"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"common_name": "Pankaj Yadav", "email": "p@x.co", "is_superuser": false}),
        ))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .and(body_partial_json(json!({"sql": "SELEC 1"})))
        .respond_with(ResponseTemplate::new(500).set_body_json(
            json!({"error": "Syntax error: Unexpected identifier \"SELEC\" at [1:1]"}),
        ))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .and(body_partial_json(json!({"sql": "SELECT big"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"totalBytes": 30u64 * 1024 * 1024 * 1024})),
        )
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 0})))
        .mount(&s)
        .await;
    Mock::given(method("POST")).and(path("/api/dataset")).respond_with(ResponseTemplate::new(202).set_body_json(json!({
        "status": "completed", "row_count": 2, "running_time": 33,
        "data": {"cols": [{"name": "seller_id", "base_type": "type/Text"}, {"name": "n", "base_type": "type/Integer"}], "rows": [["a", 1], ["b", null]]}
    }))).mount(&s).await;
    s
}

fn mbq(home: &Path, server: &str, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_mbq"))
        .args(args)
        .env("MBQ_HOME", home)
        .env("MBQ_BASE_URL", server)
        .env("MB_USER", "me@x.co")
        .env("MB_PASS", PASSWORD)
        .env("NO_COLOR", "1")
        .env_remove("HOME")
        .output()
        .expect("runs mbq")
}

async fn run(home: &Path, server: &str, args: &[&str]) -> Output {
    let (home, server) = (home.to_path_buf(), server.to_string());
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        mbq(&home, &server, &refs)
    })
    .await
    .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_string()
}

fn assert_no_secrets(home: &Path, outputs: &[&Output]) {
    for o in outputs {
        for stream in [text(&o.stdout), text(&o.stderr)] {
            assert!(!stream.contains(PASSWORD), "password leaked: {stream}");
            assert!(!stream.contains(TOKEN), "token leaked: {stream}");
        }
    }
    for f in ["usage.jsonl", "history.jsonl", "config.toml"] {
        let p = home.join(f);
        if p.exists() {
            let t = std::fs::read_to_string(&p).unwrap();
            assert!(
                !t.contains(PASSWORD) && !t.contains(TOKEN),
                "{f} leaked a secret"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn estimate_exit_codes_and_json() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let ok = run(home.path(), &s.uri(), &["estimate", "SELECT 1"]).await;
    assert!(ok.status.success(), "{}", text(&ok.stderr));
    assert!(
        text(&ok.stdout).contains(
            "Estimated scan: 0.0 GB (0.0% of 100 GB daily limit; 0.0% after today's usage)"
        )
    );
    let bad = run(home.path(), &s.uri(), &["estimate", "SELEC 1"]).await;
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        text(&bad.stderr).contains("Syntax error: Unexpected identifier \"SELEC\" at [1:1]"),
        "{}",
        text(&bad.stderr)
    );
    let j = run(home.path(), &s.uri(), &["estimate", "--json", "SELECT big"]).await;
    let v: Value = serde_json::from_str(text(&j.stdout).trim()).unwrap();
    insta::assert_json_snapshot!(v);
    assert_no_secrets(home.path(), &[&ok, &bad, &j]);
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_piped_is_tsv_with_a_footer_and_stats() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let out = run(
        home.path(),
        &s.uri(),
        &["sql", "SELECT seller_id, n FROM nushop.x"],
    )
    .await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "seller_id\tn\na\t1\nb\t\n");
    assert!(
        text(&out.stderr).contains("-- 2 rows · 33 ms · 0.0 GB estimated"),
        "{}",
        text(&out.stderr)
    );
    let stats = run(
        home.path(),
        &s.uri(),
        &[
            "sql",
            "--stats",
            "--fresh",
            "--json",
            "SELECT seller_id, n FROM nushop.x",
        ],
    )
    .await;
    assert_eq!(
        text(&stats.stdout).trim(),
        r#"[{"seller_id":"a","n":1},{"seller_id":"b","n":null}]"#
    );
    let footer = text(&stats.stderr)
        .lines()
        .find(|l| l.starts_with('{'))
        .unwrap()
        .to_string();
    insta::assert_snapshot!(footer);
    // Repeat within 30 min: a cache hit at 0 GB.
    let again = run(
        home.path(),
        &s.uri(),
        &["sql", "SELECT seller_id, n FROM nushop.x"],
    )
    .await;
    assert!(
        text(&again.stderr).contains("cached 0m ago · 0 GB"),
        "{}",
        text(&again.stderr)
    );
    assert_no_secrets(home.path(), &[&out, &stats, &again]);
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_runs_nothing() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &s.uri(), &["sql", "--explain", "SELECT big"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    insta::assert_snapshot!(text(&out.stdout));
    let ran = s
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/api/dataset")
        .count();
    assert_eq!(ran, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn guard_and_read_only_exit_codes() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let blocked = run(home.path(), &s.uri(), &["sql", "SELECT big"]).await;
    assert_eq!(blocked.status.code(), Some(2), "{}", text(&blocked.stderr));
    assert!(text(&blocked.stderr).contains("--yes"));
    let capped = run(
        home.path(),
        &s.uri(),
        &["sql", "--yes", "--max-gb", "5", "SELECT big"],
    )
    .await;
    assert_eq!(capped.status.code(), Some(2));
    for sql in [
        "INSERT INTO t VALUES (1)",
        "DELETE FROM t WHERE true",
        "SELECT 1; SELECT 2",
    ] {
        let r = run(home.path(), &s.uri(), &["sql", sql]).await;
        assert_eq!(r.status.code(), Some(1), "{sql}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn history_usage_and_clear() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    run(
        home.path(),
        &s.uri(),
        &["sql", "SELECT seller_id, n FROM nushop.x"],
    )
    .await;
    let h = run(home.path(), &s.uri(), &["history", "--json"]).await;
    let v: Value = serde_json::from_str(text(&h.stdout).trim()).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    let sql = run(home.path(), &s.uri(), &["history", "sql", "1"]).await;
    assert_eq!(
        text(&sql.stdout).trim(),
        "SELECT seller_id, n FROM nushop.x"
    );
    let usage = run(home.path(), &s.uri(), &["usage", "--today", "--json"]).await;
    let u: Value = serde_json::from_str(&text(&usage.stdout)).unwrap();
    assert_eq!(u["days"][0]["runs"], 1);
    assert!(u["scope"].as_str().unwrap().contains("mbq only"));
    let clear = run(home.path(), &s.uri(), &["history", "clear", "--yes"]).await;
    assert!(clear.status.success());
    let h = run(home.path(), &s.uri(), &["history", "--json"]).await;
    assert_eq!(text(&h.stdout).trim(), "[]");
    assert!(home.path().join("usage.jsonl").exists(), "usage is kept");
    let clean = run(home.path(), &s.uri(), &["clear", "--yes"]).await;
    assert!(clean.status.success(), "{}", text(&clean.stderr));
    assert!(!home.path().join("cache").exists());
    assert!(home.path().join("usage.jsonl").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_dbs_and_redshift() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let w = run(home.path(), &s.uri(), &["whoami"]).await;
    assert_eq!(
        text(&w.stdout).trim(),
        "Pankaj Yadav | p@x.co | superuser: False"
    );
    let d = run(home.path(), &s.uri(), &["dbs"]).await;
    assert_eq!(
        text(&d.stdout),
        "id\tname\tengine\n6\tnushop\tbigquery-cloud-sdk\n2\twmall-database\tredshift\n"
    );
    let r = run(home.path(), &s.uri(), &["sql", "--db", "2", "SELECT 1"]).await;
    assert!(r.status.success());
    assert!(
        !text(&r.stderr).contains("Estimated scan"),
        "Redshift skips the guard"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_link_lists_shapes_and_other_hosts_are_refused() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let r = run(home.path(), &s.uri(), &["open", "/nope/1"]).await;
    assert_eq!(r.status.code(), Some(1));
    assert!(text(&r.stderr).contains("Supported links"));
    let r = run(
        home.path(),
        &s.uri(),
        &["open", "https://evil.example.com/question/1"],
    )
    .await;
    assert!(text(&r.stderr).contains("refused"));
}

#[tokio::test(flavor = "multi_thread")]
async fn skill_and_completions() {
    let s = server().await;
    let home = tempfile::tempdir().unwrap();
    let k = run(home.path(), &s.uri(), &["skill"]).await;
    assert!(text(&k.stdout).contains(&format!("# mbq {}", env!("CARGO_PKG_VERSION"))));
    assert!(text(&k.stdout).contains("`seller` [recipe]"));
    let c = run(home.path(), &s.uri(), &["completions", "bash"]).await;
    assert!(text(&c.stdout).contains("_mbq"));
}
