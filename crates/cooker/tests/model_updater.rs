//! The model catalog updater must be wired to the real cooker listener, not just callable in isolation.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(5);
const MODEL: &str = "claude-r8-startup-catalog";

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn catalog_source() -> (String, std::sync::Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
    let mut catalog: serde_json::Value =
        serde_json::from_str(include_str!("../../ck-provider/src/registry/models.json")).unwrap();
    let mut model = catalog["claude"][0].clone();
    model["id"] = MODEL.into();
    catalog["claude"].as_array_mut().unwrap().push(model);
    let fetched = std::sync::Arc::new(tokio::sync::Notify::new());
    let observed = fetched.clone();
    let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source_url = format!("http://{}/catalog.json", source.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        axum::serve(
            source,
            axum::Router::new().route(
                "/catalog.json",
                axum::routing::get(move || async move {
                    observed.notify_one();
                    axum::Json(catalog)
                }),
            ),
        )
        .await
        .unwrap();
    });
    (source_url, fetched, mock)
}

fn start_service(
    root: &std::path::Path,
    source_url: &str,
    catalog_proxy: Option<&str>,
    local_model: bool,
) -> (Service, tokio::sync::oneshot::Receiver<String>) {
    let codex = root.join("codex.json");
    let devin = root.join("devin.json");
    std::fs::write(&codex, ck_provider::registry::codex_client_models::CLIENT_MODELS_JSON).unwrap();
    std::fs::write(&devin, ck_provider::registry::devin::EMBEDDED).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "server: {{host: 127.0.0.1, port: 0}}\naccess: {{api-keys: [catalog-test]}}\n\
             models: {{catalog: {}, codex-catalog: {}, devin-catalog: {}, prices: off}}\n\
             api-keys:\n  claude:\n    - base-url: http://127.0.0.1:9\n      keys: [{{api-key: fake-upstream-key}}]\n",
            serde_json::to_string(source_url).unwrap(),
            serde_json::to_string(&codex).unwrap(),
            serde_json::to_string(&devin).unwrap()
        ),
    )
    .unwrap();
    let mut service = Service(
        Command::new(env!("CARGO_BIN_EXE_cooker"))
            .args(["--config", "config.yaml"])
            .args(local_model.then_some("--local-model"))
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_RUNTIME_DIR", root)
            .env("CK_NO_UPDATE_CHECK", "1")
            .envs(catalog_proxy.map(|url| ("HTTPS_PROXY", url)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (ready, listening) = tokio::sync::oneshot::channel();
    let stderr = service.0.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut ready = Some(ready);
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("{line}");
            if let Some(address) = line.strip_prefix("cooker: listening on ")
                && let Some(ready) = ready.take()
            {
                let _ = ready.send(address.to_owned());
            }
        }
    });
    (service, listening)
}

async fn service_lists_explicit_http_model(local_model: bool) {
    let (source_url, fetched, mock) = catalog_source().await;
    let root = tempfile::Builder::new().prefix("r8's-catalog-").tempdir().unwrap();
    let (_service, listening) = start_service(root.path(), &source_url, None, local_model);
    let address = tokio::time::timeout(DEADLINE, listening)
        .await
        .expect("cooker did not listen within the deadline")
        .expect("cooker exited before listening");
    let client = wreq::Client::builder().no_proxy().timeout(DEADLINE).build().unwrap();
    let list = || async {
        let response = client
            .get(format!("http://{address}/v1/models"))
            .bearer_auth("catalog-test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "the real listener must be ready");
        response.text().await.unwrap()
    };
    let initially_visible = list().await.contains(MODEL);
    assert!(
        tokio::time::timeout(DEADLINE, fetched.notified()).await.is_ok(),
        "ready cooker did not fetch its configured loopback model catalog; new model initially visible: {initially_visible}"
    );
    tokio::time::timeout(DEADLINE, async {
        while !list().await.contains(MODEL) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the refreshed model was not listed by the real service");
    mock.abort();
}

#[tokio::test]
async fn service_reads_configured_catalog_and_lists_its_model() {
    service_lists_explicit_http_model(false).await;
}

#[tokio::test]
async fn service_local_model_lists_explicit_http_catalog_model() {
    service_lists_explicit_http_model(true).await;
}

#[tokio::test]
async fn service_local_model_uses_embedded_general_without_a_default_fetch() {
    // Catch default HTTPS CONNECT locally and never forward it. The ordinary-mode
    // control verifies the observer would see a default fetch from a real cooker.
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let root = tempfile::tempdir().unwrap();
    let (_local, listening) = start_service(root.path(), "", Some(&url), true);
    let address = tokio::time::timeout(DEADLINE, listening).await.unwrap().unwrap();
    let response = wreq::Client::builder()
        .no_proxy()
        .timeout(DEADLINE)
        .build()
        .unwrap()
        .get(format!("http://{address}/v1/models"))
        .bearer_auth("catalog-test")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let catalog: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert!(
        catalog["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "claude-sonnet-4-6")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(250), proxy.accept())
            .await
            .is_err()
    );
    drop(_local);

    let root = tempfile::tempdir().unwrap();
    let (_ordinary, listening) = start_service(root.path(), "", Some(&url), false);
    tokio::time::timeout(DEADLINE, listening).await.unwrap().unwrap();
    let (stream, _) = tokio::time::timeout(DEADLINE, proxy.accept())
        .await
        .expect("ordinary mode did not attempt a default HTTPS fetch through the local observer")
        .unwrap();
    let mut line = String::new();
    use tokio::io::AsyncBufReadExt as _;
    tokio::time::timeout(DEADLINE, tokio::io::BufReader::new(stream).read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(line.starts_with("CONNECT raw.githubusercontent.com:443 "), "{line:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn service_rejects_fifo_catalog_and_shuts_down_without_writer() {
    let root = tempfile::tempdir().unwrap();
    let fifo = root.path().join("catalog.fifo");
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let (mut service, listening) = start_service(root.path(), fifo.to_str().unwrap(), None, false);
    tokio::time::timeout(DEADLINE, listening).await.unwrap().unwrap();
    // Let the updater attempt its first read before ending the process. Do not open a
    // writer: a blocking open must not appear to cancel because the fixture unblocks it.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        Command::new("kill")
            .args(["-TERM", &service.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(DEADLINE, async {
        loop {
            if let Some(status) = service.0.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cooker did not terminate with a writerless FIFO catalog");
    assert!(status.success(), "{status}");
}
