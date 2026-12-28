//! Model catalog composition and presentation.
//!
//! The catalog calls ck-provider's model information (each provider's static model
//! definitions, the dynamic registry and the Codex client catalog store live in
//! `ck_provider::registry`) and presents it to clients. It never creates a usable target:
//! membership comes from the registry, and catalog data only describes registered models.
//!
//! - `catalog_sources`: reads, validates and applies refreshed provider and client catalogs.
//! - `codex_catalog`: the `GET /v1/models?client_version=` response official Codex clients
//!   fetch, built from the Codex client catalog store.
//! - `metadata`: the catalog fallback. It fills the listing fields a registered model leaves
//!   unknown, from bundled models.dev and modelparams.dev snapshots, under the `metadata`
//!   config block. `metadata::prices` reads list prices from the bundled and refreshed models.dev data.

pub mod catalog_sources;
pub mod codex_catalog;
pub mod listing;
pub mod metadata;
