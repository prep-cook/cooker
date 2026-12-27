//! cooker's server with one difference: Options.login_base points every provider's login
//! endpoints at a local fake. Test tool, never shipped. Run it inside
//! `scripts/isolated.sh` of prep-cook/gnocchi, whose sign-in checks use it: only the logins are
//! redirected, so the network itself must be shut off.
//! Build: cargo build --locked --manifest-path tools/login-harness/Cargo.toml --target-dir target
//! Run:   login-harness <config.yaml> http://127.0.0.1:9102   (the fake is its scripts/fake-logins.mjs)
use std::sync::Arc;

use ck_server::store::credential_store::CredentialDb;
use cooker::{FirstImport, ServeOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    ck_server::observability::logging::init();
    let mut args = std::env::args().skip(1);
    let path = std::path::PathBuf::from(args.next().expect("config path"));
    let login_base = args.next().expect("fake login base URL");
    // As main.rs: the database beside the config file (or CK_DB) is the config authority.
    let db = cooker::db_path("", &path);
    let (store, mut config) = cooker::load_config(&db, &path, FirstImport::Required)?;
    let credentials = CredentialDb::initialize(store.clone())?;
    config.auth_dir = credentials.auth_dir();
    let config = Arc::new(config);
    let assembly = cooker::assemble(config.clone(), store.clone()).await?;
    let options = ServeOptions {
        management: ck_server::management::api::Options {
            login_base: Some(login_base),
            ..Default::default()
        },
        local_model: true,
    };
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    cooker::serve(&config, &assembly, store, credentials, options, stop, None).await?;
    assembly
        .shutdown()
        .await
        .map_err(|unsaved| anyhow::anyhow!("quota not saved at shutdown: {unsaved:?}"))
}
