//! HTTP behaviour against a mock Metabase (wiremock): login and re-login,
//! retries on metadata only, a query is never retried, BigQuery errors come
//! through verbatim, no secret leaks, and the card / dashboard / ad-hoc runs.

use mbq::app::Ctx;
use mbq::config::{Config, Credentials};
use mbq::error::{self, Kind};
use mbq::estimate::bytes_from_gb;
use mbq::guard::GuardFlags;
use mbq::http::{CallKind, Client};
use mbq::paths::Paths;
use mbq::pipeline::{self, Job, OutputOpts, RunOpts, Target};
use serde_json::{Value, json};
use std::time::Duration;
use wiremock::matchers::{body_partial_json, header, method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const PASSWORD: &str = "s3cret-P@ssw0rd-xyz";
const TOKEN: &str = "11111111-2222-3333-4444-555555555555";
const TOKEN2: &str = "99999999-8888-7777-6666-000000000000";

struct Env {
    server: MockServer,
    _dir: tempfile::TempDir,
    paths: Paths,
    config: Config,
}

async fn env() -> Env {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path());
    let config = Config {
        base_url: server.uri(),
        max_retries: 3,
        timeout_seconds: 2,
        sync_timeout_seconds: 2,
        ..Config::default()
    };
    Env {
        server,
        _dir: dir,
        paths,
        config,
    }
}

impl Env {
    fn client(&self) -> Client {
        Client::new(&self.config, &self.paths)
            .unwrap()
            .with_backoff(Duration::from_millis(5))
            .with_credentials(Credentials {
                user: "me@x.co".into(),
                pass: PASSWORD.into(),
            })
    }
    fn ctx(&self) -> Ctx {
        Ctx::with_client(self.paths.clone(), self.config.clone(), self.client())
    }
}

fn login_ok(token: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "id": token }))
}

async fn mount_login(server: &MockServer, token: &str) {
    Mock::given(method("POST"))
        .and(path("/api/session"))
        .respond_with(login_ok(token))
        .mount(server)
        .await;
}

fn dataset_ok(rows: Value) -> ResponseTemplate {
    ResponseTemplate::new(202).set_body_json(json!({
        "status": "completed", "row_count": rows.as_array().map(|a| a.len()).unwrap_or(0), "running_time": 33,
        "data": {"cols": [{"name": "n", "base_type": "type/Integer"}], "rows": rows}
    }))
}

fn quiet() -> RunOpts {
    RunOpts {
        print: false,
        guard: GuardFlags::default(),
        output: OutputOpts::default(),
        ..Default::default()
    }
}

fn bq_job(sql: &str) -> Job {
    Job {
        command: "sql".into(),
        db: mbq::app::DbInfo {
            id: 6,
            name: "nushop".into(),
            engine: "bigquery-cloud-sdk".into(),
            project: Some("blitzscale-prod-project".into()),
        },
        sql: Some(sql.into()),
        target: Target::Native,
    }
}

#[tokio::test]
async fn logs_in_and_caches_the_session_privately() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/api/user/current"))
        .and(header("X-Metabase-Session", TOKEN))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"common_name": "Pankaj"})))
        .mount(&e.server)
        .await;
    let c = e.client();
    let me = mbq::mb::current_user(&c).await.unwrap();
    assert_eq!(me["common_name"], "Pankaj");
    assert_eq!(
        std::fs::read_to_string(e.paths.session_file()).unwrap(),
        TOKEN
    );
    assert!(!mbq::paths::is_too_open(&e.paths.session_file()));
    // A second client reuses the cached token without logging in.
    let c2 = e.client();
    mbq::mb::current_user(&c2).await.unwrap();
    assert_eq!(c2.login_count(), 0);
}

#[tokio::test]
async fn expired_session_relogs_in_once_and_retries() {
    let e = env().await;
    std::fs::create_dir_all(&e.paths.root).unwrap();
    std::fs::write(e.paths.session_file(), TOKEN).unwrap();
    mount_login(&e.server, TOKEN2).await;
    Mock::given(method("GET"))
        .and(path("/api/user/current"))
        .and(header("X-Metabase-Session", TOKEN))
        .respond_with(ResponseTemplate::new(401).set_body_string("Unauthenticated"))
        .mount(&e.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/user/current"))
        .and(header("X-Metabase-Session", TOKEN2))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"common_name": "P"})))
        .mount(&e.server)
        .await;
    let c = e.client();
    mbq::mb::current_user(&c).await.unwrap();
    assert_eq!(c.login_count(), 1);
    assert_eq!(
        std::fs::read_to_string(e.paths.session_file()).unwrap(),
        TOKEN2
    );
}

#[tokio::test]
async fn expired_session_during_a_query_relogs_and_runs_once() {
    let e = env().await;
    std::fs::create_dir_all(&e.paths.root).unwrap();
    std::fs::write(e.paths.session_file(), TOKEN).unwrap();
    mount_login(&e.server, TOKEN2).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .and(header("X-Metabase-Session", TOKEN))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&e.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .and(header("X-Metabase-Session", TOKEN2))
        .respond_with(dataset_ok(json!([[1]])))
        .expect(1)
        .mount(&e.server)
        .await;
    let c = e.client();
    let r = mbq::mb::run_dataset(&c, &mbq::mb::native_query(6, "SELECT 1"))
        .await
        .unwrap();
    assert_eq!(r.rows, vec![vec![json!(1)]]);
}

#[tokio::test]
async fn refused_twice_is_an_auth_error() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/api/user/current"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&e.server)
        .await;
    let err = mbq::mb::current_user(&e.client()).await.unwrap_err();
    assert_eq!(error::kind_of(&err), Some(Kind::Auth));
    assert_eq!(error::exit_code_of(&err), 3);
}

#[tokio::test]
async fn bad_password_is_exit_3_and_never_echoes_the_secret() {
    let e = env().await;
    Mock::given(method("POST"))
        .and(path("/api/session"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(
                json!({"errors": {"password": format!("did not match ({PASSWORD})")}}),
            ),
        )
        .mount(&e.server)
        .await;
    let err = e.client().login().await.unwrap_err();
    let text = format!("{err:#} {err:?}");
    assert_eq!(error::exit_code_of(&err), 3);
    assert!(!text.contains(PASSWORD), "{text}");
    assert!(text.contains("***"));
}

#[tokio::test]
async fn metadata_retries_5xx_then_succeeds() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/api/database"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&e.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/database"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"data": [{"id": 6, "name": "nushop", "engine": "bigquery-cloud-sdk"}]}),
        ))
        .mount(&e.server)
        .await;
    let c = e.client();
    let dbs = mbq::mb::databases(&c).await.unwrap();
    assert_eq!(dbs.len(), 1);
    assert_eq!(c.send_count(), 1 + 3, "login + 2 failures + success");
}

#[tokio::test]
async fn metadata_gives_up_after_max_retries() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/api/database"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"message": "down"})))
        .expect(4)
        .mount(&e.server)
        .await;
    let err = mbq::mb::databases(&e.client()).await.unwrap_err();
    assert!(err.to_string().contains("down"), "{err}");
}

#[tokio::test]
async fn a_query_is_never_retried_on_5xx() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
        .expect(1)
        .mount(&e.server)
        .await;
    let c = e.client();
    assert!(
        mbq::mb::run_dataset(&c, &mbq::mb::native_query(6, "SELECT 1"))
            .await
            .is_err()
    );
    assert_eq!(c.send_count(), 2, "login + one query");
}

#[tokio::test]
async fn a_query_is_never_retried_on_timeout_but_metadata_is() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .respond_with(dataset_ok(json!([[1]])).set_delay(Duration::from_secs(4)))
        .expect(1)
        .mount(&e.server)
        .await;
    let c = e.client();
    let err = mbq::mb::run_dataset(&c, &mbq::mb::native_query(6, "SELECT 1"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Not retried"), "{err}");
    let e2 = env().await;
    mount_login(&e2.server, TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/api/database"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([]))
                .set_delay(Duration::from_secs(4)),
        )
        .expect(4)
        .mount(&e2.server)
        .await;
    assert!(mbq::mb::databases(&e2.client()).await.is_err());
}

#[tokio::test]
async fn a_refused_connection_is_retried_even_for_queries() {
    let mut e = env().await;
    // Nothing listens on this port: the request never leaves, so retrying is safe.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    e.config.base_url = format!("http://127.0.0.1:{port}");
    std::fs::create_dir_all(&e.paths.root).unwrap();
    std::fs::write(e.paths.session_file(), TOKEN).unwrap();
    let c = e.client();
    let err = c
        .send(
            CallKind::Query,
            reqwest::Method::POST,
            "/api/dataset",
            mbq::http::Body::Json(json!({})),
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("could not connect"), "{err}");
    assert_eq!(c.send_count(), 4, "first try + 3 reconnects");
}

#[tokio::test]
async fn estimate_ok_and_bigquery_error_verbatim_without_retry() {
    let e = env().await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .and(body_partial_json(json!({"sql": "SELECT 1"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 0})))
        .mount(&e.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .and(body_partial_json(json!({"sql": "SELEC 1"})))
        .respond_with(ResponseTemplate::new(500).set_body_json(
            json!({"error": "Syntax error: Unexpected identifier \"SELEC\" at [1:1]"}),
        ))
        .expect(1)
        .mount(&e.server)
        .await;
    let c = e.client();
    assert_eq!(
        mbq::estimate::estimate_bytes(&c, "SELECT 1").await.unwrap(),
        0
    );
    let err = mbq::estimate::estimate_bytes(&c, "SELEC 1")
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Estimate failed (HTTP 500): Syntax error: Unexpected identifier \"SELEC\" at [1:1]"
    );
    assert_eq!(error::exit_code_of(&err), 1);
}

#[tokio::test]
async fn estimate_body_is_built_by_serde_not_by_hand() {
    let e = env().await;
    let tricky = "SELECT \"a\\b\", 'x\ny' -- }";
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .and(body_partial_json(json!({"sql": tricky})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 5})))
        .expect(1)
        .mount(&e.server)
        .await;
    assert_eq!(
        mbq::estimate::estimate_bytes(&e.client(), tricky)
            .await
            .unwrap(),
        5
    );
}

#[tokio::test]
async fn query_error_in_a_202_is_shown_cleanly() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST")).and(path("/api/dataset")).respond_with(ResponseTemplate::new(202).set_body_json(json!({"status": "failed", "error": "Cannot query over table 'nushop.customer_products' without a filter over column(s) 'created_at' that can be used for partition elimination\n\tat com.google..."}))).mount(&e.server).await;
    let err = mbq::mb::run_dataset(&e.client(), &mbq::mb::native_query(6, "SELECT 1"))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.starts_with("Query error: Cannot query over table"),
        "{text}"
    );
    assert!(!text.contains("com.google"));
}

#[tokio::test]
async fn guard_blocks_without_running_and_logs_it() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .and(body_partial_json(json!({"sql": "SELECT huge"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"totalBytes": bytes_from_gb(150.0)})),
        )
        .mount(&e.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"totalBytes": bytes_from_gb(20.0)})),
        )
        .mount(&e.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .respond_with(dataset_ok(json!([[1]])))
        .expect(0)
        .mount(&e.server)
        .await;
    let ctx = e.ctx();
    let err = pipeline::run_job(&ctx, &bq_job("SELECT big FROM t"), &quiet())
        .await
        .err()
        .unwrap();
    assert_eq!(error::exit_code_of(&err), 2);
    let over = RunOpts {
        guard: GuardFlags {
            yes: true,
            ..Default::default()
        },
        ..quiet()
    };
    let err = pipeline::run_job(&ctx, &bq_job("SELECT huge"), &over)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error::exit_code_of(&err),
        2,
        "over the daily limit even with --yes"
    );
    let blocked = ctx
        .audit
        .records()
        .iter()
        .filter(|r| r.status == "blocked")
        .count();
    assert_eq!(blocked, 2);
    assert_eq!(ctx.today_bytes(), 0, "blocked runs don't count");
}

#[tokio::test]
async fn estimate_failure_means_no_run() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST")).and(path("/api-extension/estimate")).respond_with(ResponseTemplate::new(500).set_body_json(json!({"error": "Cannot query over table 'nushop.customer_products' without a filter over column(s) 'created_at' that can be used for partition elimination"}))).mount(&e.server).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .respond_with(dataset_ok(json!([[1]])))
        .expect(0)
        .mount(&e.server)
        .await;
    let err = pipeline::run_job(
        &e.ctx(),
        &bq_job("SELECT 1 FROM nushop.customer_products"),
        &quiet(),
    )
    .await
    .err()
    .unwrap();
    let text = format!("{err:#}");
    assert!(
        text.contains("created_at >= TIMESTAMP("),
        "suggests the partition filter: {text}"
    );
}

#[tokio::test]
async fn second_identical_run_is_a_cache_hit_at_zero_gb() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 1_000_000})))
        .mount(&e.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .respond_with(dataset_ok(json!([[7]])))
        .up_to_n_times(1)
        .expect(1)
        .mount(&e.server)
        .await;
    let ctx = e.ctx();
    let first = pipeline::run_job(&ctx, &bq_job("SELECT 7"), &quiet())
        .await
        .unwrap();
    assert!(!first.cached);
    let second = pipeline::run_job(&ctx, &bq_job("SELECT 7"), &quiet())
        .await
        .unwrap();
    assert!(second.cached);
    assert_eq!(second.result.unwrap().rows, vec![vec![json!(7)]]);
    assert_eq!(ctx.today_bytes(), 1_000_000, "only the real run counts");
    let fresh = RunOpts {
        fresh: true,
        ..quiet()
    };
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .respond_with(dataset_ok(json!([[8]])))
        .expect(1)
        .named("fresh")
        .mount(&e.server)
        .await;
    let _ = pipeline::run_job(&ctx, &bq_job("SELECT 7"), &fresh).await;
}

#[tokio::test]
async fn csv_export_streams_to_a_file_and_counts_rows() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 10})))
        .mount(&e.server)
        .await;
    let csv: String = std::iter::once("n,s\n".to_string())
        .chain((0..2500).map(|i| format!("{i},\"a\nb\"\n")))
        .collect();
    Mock::given(method("POST"))
        .and(path("/api/dataset/csv"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/csv")
                .set_body_string(csv),
        )
        .expect(1)
        .mount(&e.server)
        .await;
    let out = e.paths.root.join("out.csv");
    let opts = RunOpts {
        output: OutputOpts {
            csv: Some(out.clone()),
            ..Default::default()
        },
        ..quiet()
    };
    std::fs::create_dir_all(&e.paths.root).unwrap();
    pipeline::run_job(&e.ctx(), &bq_job("SELECT n"), &opts)
        .await
        .unwrap();
    let mut r = csv::Reader::from_path(&out).unwrap();
    assert_eq!(r.records().count(), 2500, "no 2,000-row cap");
    let req: Vec<Request> = e.server.received_requests().await.unwrap();
    let export = req
        .iter()
        .find(|r| r.url.path() == "/api/dataset/csv")
        .unwrap();
    let body = String::from_utf8_lossy(&export.body).to_string();
    assert!(
        body.starts_with("query=") && body.contains("format_rows=false"),
        "{body}"
    );
}

struct CompileEcho;
impl Respond for CompileEcho {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let sql = body
            .pointer("/native/query")
            .and_then(Value::as_str)
            .unwrap_or("SELECT compiled_gui")
            .to_string();
        let params = body.get("parameters").cloned().unwrap_or(json!([]));
        ResponseTemplate::new(200).set_body_json(json!({"query": format!("{sql} /* {params} */")}))
    }
}

async fn mount_card_world(server: &MockServer) {
    mount_login(server, TOKEN).await;
    Mock::given(method("GET"))
        .and(path("/api/database"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"data": [{"id": 6, "name": "nushop", "engine": "bigquery-cloud-sdk"}]}),
        ))
        .mount(server)
        .await;
    Mock::given(method("GET")).and(path("/api/card/77")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "id": 77, "name": "Seller orders", "database_id": 6, "type": "question",
        "dataset_query": {"database": 6, "type": "native", "native": {"query": "SELECT * FROM o WHERE seller = {{seller_id}}", "template-tags": {"seller_id": {"type": "text", "name": "seller_id"}}}},
        "parameters": [{"id": "p1", "slug": "seller_id", "type": "category", "target": ["variable", ["template-tag", "seller_id"]]}]
    }))).mount(server).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset/native"))
        .respond_with(CompileEcho)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 2048})))
        .mount(server)
        .await;
}

#[tokio::test]
async fn card_run_with_url_filters() {
    let e = env().await;
    mount_card_world(&e.server).await;
    Mock::given(method("POST"))
        .and(path("/api/card/77/query"))
        .and(body_partial_json(
            json!({"parameters": [{"id": "p1", "value": "abc"}]}),
        ))
        .respond_with(dataset_ok(json!([[3]])))
        .expect(1)
        .mount(&e.server)
        .await;
    let ctx = e.ctx();
    let host = ctx.config.host();
    let link = format!("http://{host}/question/77-seller-orders?seller_id=abc");
    let (job, info) = mbq::cards::card_job(&ctx, &link, &[], "card")
        .await
        .unwrap();
    assert_eq!(info.name, "Seller orders");
    assert!(
        job.sql.as_deref().unwrap().contains("\"value\":\"abc\""),
        "compiled with the URL filter: {:?}",
        job.sql
    );
    let out = pipeline::run_job(&ctx, &job, &quiet()).await.unwrap();
    assert_eq!(out.result.unwrap().rows, vec![vec![json!(3)]]);
    assert_eq!(out.estimate, Some(2048));
    let err = mbq::cards::card_job(
        &ctx,
        &format!("http://{host}/question/77?nope=1"),
        &[],
        "card",
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("this question takes: seller_id"),
        "{err}"
    );
}

#[tokio::test]
async fn dashboard_card_runs_with_dashboard_filters() {
    let e = env().await;
    mount_card_world(&e.server).await;
    Mock::given(method("GET")).and(path("/api/dashboard/45")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "id": 45, "name": "Ops",
        "parameters": [{"id": "d1", "slug": "seller", "type": "string/="}],
        "dashcards": [{"id": 678, "card_id": 77, "card": {"name": "Seller orders", "database_id": 6}, "parameter_mappings": [{"parameter_id": "d1", "card_id": 77, "target": ["variable", ["template-tag", "seller_id"]]}]}]
    }))).mount(&e.server).await;
    Mock::given(method("POST"))
        .and(path("/api/dashboard/45/dashcard/678/card/77/query"))
        .and(body_partial_json(
            json!({"parameters": [{"id": "d1", "value": "zz"}]}),
        ))
        .respond_with(dataset_ok(json!([[9]])))
        .expect(1)
        .mount(&e.server)
        .await;
    let ctx = e.ctx();
    let host = ctx.config.host();
    let opts = mbq::cards::OpenOpts {
        run: true,
        card: Some("Seller".into()),
        params: vec![],
        json: false,
    };
    let run = RunOpts {
        print: false,
        ..quiet()
    };
    mbq::cards::open(
        &ctx,
        &format!("http://{host}/dashboard/45-ops?seller=zz"),
        &opts,
        &run,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn adhoc_link_runs_its_native_sql() {
    use base64::Engine;
    let e = env().await;
    mount_card_world(&e.server).await;
    Mock::given(method("POST"))
        .and(path("/api/dataset"))
        .and(body_partial_json(json!({"native": {"query": "SELECT 42"}})))
        .respond_with(dataset_ok(json!([[42]])))
        .expect(1)
        .mount(&e.server)
        .await;
    let ctx = e.ctx();
    let host = ctx.config.host();
    let frag = base64::engine::general_purpose::STANDARD.encode(json!({"dataset_query": {"database": 6, "type": "native", "native": {"query": "SELECT 42"}}}).to_string());
    let opts = mbq::cards::OpenOpts {
        run: true,
        card: None,
        params: vec![],
        json: false,
    };
    mbq::cards::open(
        &ctx,
        &format!("http://{host}/question#{frag}"),
        &opts,
        &quiet(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn writes_are_refused_before_any_request() {
    let e = env().await;
    let db = mbq::app::DbInfo {
        id: 6,
        name: "n".into(),
        engine: "bigquery-cloud-sdk".into(),
        project: None,
    };
    for sql in ["INSERT INTO t VALUES (1)", "DELETE FROM t WHERE true"] {
        let err = pipeline::native_jobs("sql", &db, sql, &Default::default(), false).unwrap_err();
        assert!(err.to_string().contains("refused"));
    }
    assert!(e.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn redshift_skips_the_estimate() {
    let e = env().await;
    mount_login(&e.server, TOKEN).await;
    Mock::given(method("POST"))
        .and(path("/api-extension/estimate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalBytes": 1})))
        .expect(0)
        .mount(&e.server)
        .await;
    Mock::given(method("POST"))
        .and(path_regex("^/api/dataset$"))
        .respond_with(dataset_ok(json!([[1]])))
        .expect(1)
        .mount(&e.server)
        .await;
    let mut job = bq_job("SELECT 1");
    job.db = mbq::app::DbInfo {
        id: 2,
        name: "wmall".into(),
        engine: "redshift".into(),
        project: None,
    };
    let out = pipeline::run_job(&e.ctx(), &job, &quiet()).await.unwrap();
    assert_eq!(out.decision, Some(mbq::guard::Decision::Skip));
}
