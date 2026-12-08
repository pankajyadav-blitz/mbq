//! mbq: Metabase + BigQuery from the terminal, with a daily scan-limit guard.

pub mod admin;
pub mod app;
pub mod cache;
pub mod cards;
pub mod catalog;
pub mod config;
pub mod discover;
pub mod error;
pub mod estimate;
pub mod extras;
pub mod guard;
pub mod hints;
pub mod http;
pub mod links;
pub mod mb;
pub mod output;
pub mod paths;
pub mod pipeline;
pub mod query;
pub mod redact;
pub mod share;
pub mod sqlcheck;
pub mod template;
pub mod tui;
pub mod usage;
