use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

struct Release(Option<std::sync::mpsc::Sender<()>>);
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(send) = self.0.take() {
            let _ = send.send(());
        }
    }
}
async fn response(stream: &mut tokio::net::TcpStream) -> u16 {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
        assert!(head.len() < 16384);
    }
    let head = std::str::from_utf8(&head).unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    status
}

pub(super) async fn shutdown_driver(publication_unavailable: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let store = Arc::new(ConfigStore::open(&root.join("service.db")).unwrap());
    store
        .import_yaml(&isolated_service_yaml(&root), "test", "shutdown driver")
        .unwrap();
    let mut config = store.load().unwrap().config;
    let backend = initialize_credentials(store.clone(), &mut config).unwrap();
    let workspace = operator_test::working_directory(&store);
    let armed = Arc::new(AtomicBool::new(false));
    let (entered, started) = tokio::sync::oneshot::channel();
    let entered = std::sync::Mutex::new(Some(entered));
    let (send, held) = std::sync::mpsc::channel();
    let mut release = Some(Release(Some(send)));
    let held = std::sync::Mutex::new(held);
    let marker = workspace.join("settled-driver-writer");
    let observer = store
        .subscribe_configuration({
            let armed = armed.clone();
            move |_| {
                if armed.swap(false, Ordering::SeqCst) {
                    entered.lock().unwrap().take().unwrap().send(()).unwrap();
                    held.lock().unwrap().recv().unwrap();
                    std::fs::write(&marker, b"writer finished before cleanup")?;
                }
                Ok(())
            }
        })
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let (listening, listener) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(
        config,
        store.clone(),
        backend,
        cooker::ServeOptions {
            management: ck_server::management::api::Options {
                local_password: "fake-driver-password".into(),
                standalone: true,
                ..Default::default()
            },
            local_model: false,
        },
        async {
            let _ = stopped.await;
        },
        Some(listening),
    ));
    let (address, tls) = listener.await.unwrap();
    assert!(!tls);
    let mut keep_alive = open_keep_alive(address).await;
    armed.store(true, Ordering::SeqCst);
    let revision = store.load().unwrap().rev;
    let mut writing = start_admitted_writer(address, revision, started).await;
    drop(store);
    if publication_unavailable {
        drop(release.take());
        assert!((&mut writing).await.unwrap().unwrap().status().is_success());
        std::fs::rename(root.join("service.db"), root.join("old.db")).unwrap();
        std::fs::create_dir(root.join("service.db")).unwrap();
        refuse_a_save(address, revision + 1).await;
    }
    stop.send(()).unwrap();
    expect_connection_closed(&mut keep_alive).await;
    if !publication_unavailable {
        assert!(
            !server.is_finished(),
            "driver returned before its admitted writer settled"
        );
        assert!(workspace.is_dir());
    }
    drop(release.take());
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    drop(observer);
    assert_recovered_checkpoint(&root, &workspace, publication_unavailable, stopped, writing).await;
}

async fn refuse_a_save(address: SocketAddr, revision: u64) {
    let failed = wreq::Client::builder().no_proxy().build().unwrap()
        .post(format!("http://{address}/admin/v0/config/apply")).bearer_auth("fake-driver-password")
        .header("If-Match", format!("\"{}\"", revision))
        .json(&serde_json::json!({"ops":[{"op":"put","kind":"setting","id":"routing","spec":{"retry":{"request-retry":11}}}]}))
        .send().await.unwrap();
    assert_eq!(failed.status().as_u16(), 500);
}

async fn open_keep_alive(address: SocketAddr) -> tokio::net::TcpStream {
    let mut keep_alive = tokio::net::TcpStream::connect(address).await.unwrap();
    keep_alive
        .write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(10), response(&mut keep_alive))
            .await
            .unwrap(),
        200
    );
    keep_alive
}

async fn start_admitted_writer(
    address: SocketAddr,
    revision: u64,
    started: tokio::sync::oneshot::Receiver<()>,
) -> tokio::task::JoinHandle<Result<wreq::Response, wreq::Error>> {
    let mut writing = tokio::spawn(async move {
        wreq::Client::builder().no_proxy().build().unwrap()
            .post(format!("http://{address}/admin/v0/config/apply"))
            .bearer_auth("fake-driver-password").header("If-Match", format!("\"{revision}\"")).json(&serde_json::json!({"ops":[{"op":"put","kind":"setting","id":"routing","spec":{"retry":{"request-retry":9}}}]}))
            .send().await
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::select! {
            result = started => result.unwrap(),
            result = &mut writing => {
                let response = result.unwrap().unwrap();
                panic!("writer returned before the admission barrier: {} {}", response.status(), response.text().await.unwrap());
            },
        }
    }).await.unwrap();
    writing
}

async fn expect_connection_closed(keep_alive: &mut tokio::net::TcpStream) {
    let mut byte = [0];
    let closed = tokio::time::timeout(std::time::Duration::from_secs(10), keep_alive.read(&mut byte))
        .await
        .expect("shutdown must close an established inference keep-alive connection");
    assert!(
        matches!(closed, Ok(0)) || closed.is_err(),
        "stopped transport still served the connection"
    );
}

async fn assert_recovered_checkpoint(
    root: &Path,
    workspace: &Path,
    publication_unavailable: bool,
    stopped: anyhow::Result<()>,
    writing: tokio::task::JoinHandle<Result<wreq::Response, wreq::Error>>,
) {
    let restored = if publication_unavailable {
        let error = stopped.unwrap_err();
        assert!(format!("{error:#}").contains("incomplete"), "{error:#}");
        assert!(workspace.is_dir(), "failed driver erased the only newer checkpoint");
        std::fs::remove_dir(root.join("service.db")).unwrap();
        std::fs::rename(root.join("old.db"), root.join("service.db")).unwrap();
        ConfigStore::open(&root.join("service.db")).unwrap()
    } else {
        stopped.unwrap();
        let _ = writing.await.unwrap();
        assert!(!workspace.exists(), "driver left owned work alive after return");
        std::fs::copy(root.join("service.db"), root.join("restored.db")).unwrap();
        ConfigStore::open(&root.join("restored.db")).unwrap()
    };
    assert_eq!(
        restored.load().unwrap().config.routing.request_retry,
        if publication_unavailable { 11 } else { 9 }
    );
    drop(restored);
}
