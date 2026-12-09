//! Library surface of the strands server binary. Split out so integration
//! tests (e.g. `tests/schema_shape.rs`, `tests/auth_isolation.rs`) can build the
//! real router and reach the migration machinery without binding a socket or
//! going through `main()`.

pub mod account;
pub mod api;
pub mod app;
pub mod auth;
pub mod build_info;
pub mod collections;
pub mod config;
pub mod connectors;
pub mod db;
pub mod demo;
pub mod error;
pub mod gmaps;
pub mod ingest;
pub mod links;
pub mod llm;
pub mod media;
pub mod oauth;
pub mod photos;
pub mod places;
pub mod search;
pub mod secrets;
pub mod static_files;
pub mod summary;
pub mod tagging;
pub mod thumbs;
pub mod whatsapp;
