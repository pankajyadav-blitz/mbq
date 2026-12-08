//! Live smoke tests against metabase.kaip.in. Off by default:
//!
//!     cargo test --features live --test live -- --test-threads=1 --nocapture
//!
//! Uses ~/.metabase/env for the login. Only estimates (free) and tiny
//! INFORMATION_SCHEMA / 0-byte queries run, ≤ 50 MB per run; the last test
//! prints what was spent.
#![cfg(feature = "live")]

use mbq::app::Ctx;
use mbq::config::Config;
use mbq::estimate::{self, fmt_size};
use mbq::paths::Paths;
use std::sync::atomic::{AtomicU64, Ordering};

static SPENT: AtomicU64 = AtomicU64::new(0);
const BUDGET: u64 = 50 * 1024 * 1024;

fn ctx() -> Ctx {
    let paths = Paths::from_env();
    Ctx::new(paths.clone(), Config::load(&paths).unwrap(), true).unwrap()
}

async fn tiny_query(c: &Ctx, sql: &str) -> mbq::query::QueryResult {
    let bytes = estimate::estimate_bytes(&c.client, sql).await.unwrap();
    let total = SPENT.fetch_add(bytes, Ordering::SeqCst) + bytes;
    assert!(
        total <= BUDGET,
        "live tests would spend {} (> 50 MB)",
        fmt_size(total)
    );
    mbq::mb::run_dataset(&c.client, &mbq::mb::native_query(6, sql))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_whoami_and_version() {
    let c = ctx();
    let me = mbq::mb::current_user(&c.client).await.unwrap();
    assert!(me["email"].as_str().unwrap().contains('@'));
    assert!(
        mbq::mb::version(&c.client)
            .await
            .unwrap()
            .starts_with("v0.59")
    );
}

#[tokio::test]
async fn b_estimates() {
    let c = ctx();
    assert_eq!(
        estimate::estimate_bytes(&c.client, "SELECT 1")
            .await
            .unwrap(),
        0
    );
    let e = estimate::estimate_bytes(&c.client, "SELEC 1")
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("Syntax error"), "{e}");
    let e = estimate::estimate_bytes(&c.client, "SELECT COUNT(*) FROM nushop.customer_products")
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("created_at"), "{e}");
}

#[tokio::test]
async fn c_databases_both_engines() {
    let dbs = mbq::mb::databases(&ctx().client).await.unwrap();
    assert!(dbs.iter().any(|d| d.id == 6 && d.is_bigquery()));
    assert!(dbs.iter().any(|d| d.engine == "redshift"));
}

#[tokio::test]
async fn d_tiny_queries() {
    let c = ctx();
    let r = tiny_query(&c, "SELECT @@project_id AS p").await;
    assert_eq!(r.rows[0][0], "blitzscale-prod-project");
    let r = tiny_query(&c, "SELECT column_name FROM nushop.INFORMATION_SCHEMA.COLUMNS WHERE table_name = 'customer_products' AND is_partitioning_column = 'YES'").await;
    assert_eq!(r.rows[0][0], "created_at");
}

#[tokio::test]
async fn z_report_spend() {
    println!(
        "live tests spent {} (estimated)",
        fmt_size(SPENT.load(Ordering::SeqCst))
    );
}
