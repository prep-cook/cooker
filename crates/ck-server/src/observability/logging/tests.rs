use super::*;

/// A fresh directory under the system temp dir, unique per test and process.
pub(super) fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cooker-logging-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `--log-file` stands in for stdout only: `logging-to-file: true` still writes
/// `main.log` with the directory cleaner, and switching it off goes back to the
/// CLI file while the cleaner keeps its budget. The only test that touches the
/// process-wide output.
#[test]
fn log_file_replaces_only_stdout() {
    let dir = scratch("cli-file");
    let logs = dir.join("logs");
    let cli = dir.join("process output.txt");
    set_log_file(cli.clone()).unwrap();
    let emit = |line: &str| GlobalWriter.make_writer().write_all(line.as_bytes()).unwrap();
    let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_default();
    // An old rotation over the 1 MiB budget, older than anything written here.
    let stale = |name: &str| {
        let path = logs.join(name);
        std::fs::write(&path, vec![b'x'; 2 * 1024 * 1024]).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        path
    };
    let gone = |path: &Path| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        !path.exists()
    };
    emit("before-config\n");
    assert_eq!(read(&cli), "before-config\n");

    configure_output(
        &logs,
        Applied {
            logging_to_file: false,
            max_total_mb: 0,
            debug: false,
        },
    )
    .unwrap();
    assert!(matches!(&*OUTPUT.lock().unwrap(), Output::ProcessFile(file)
        if file.rotation_budget == Some(32 * 1024 * 1024)));
    create_dir(&logs).unwrap();
    let old = stale("main-2001-09-09T01-46-40.000.log");
    let on = Applied {
        logging_to_file: true,
        max_total_mb: 1,
        debug: false,
    };
    configure_output(&logs, on).unwrap();
    emit("to-main\n");
    assert_eq!(read(&logs.join(MAIN_LOG)), "to-main\n");
    assert_eq!(read(&cli), "before-config\n");
    assert!(gone(&old), "the cleaner runs with logging-to-file and --log-file");

    let old = stale("error-old.log");
    configure_output(
        &logs,
        Applied {
            logging_to_file: false,
            ..on
        },
    )
    .unwrap();
    assert!(
        matches!(&*OUTPUT.lock().unwrap(), Output::ProcessFile(file) if file.rotation_budget.is_none()),
        "a configured positive budget must replace the rotation-only default"
    );
    emit("to-cli\n");
    assert_eq!(read(&cli), "before-config\nto-cli\n");
    assert_eq!(read(&logs.join(MAIN_LOG)), "to-main\n");
    assert!(gone(&old), "the cleaner keeps running with only --log-file");

    // Even when the active CLI file alone exceeds the budget, keep it linked.
    let large = "x".repeat(2 * 1024 * 1024);
    emit(&large);
    // Delete the CLI file first if configure_output forgets its protected path.
    File::options()
        .write(true)
        .open(&cli)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    configure_output(
        &logs,
        Applied {
            logging_to_file: false,
            ..on
        },
    )
    .unwrap();
    assert!(
        gone(&logs.join(MAIN_LOG)),
        "the active cleaner must run with the CLI file protected"
    );
    assert!(cli.exists(), "configure_output must protect the active process log");
    // A relative/dotted directory spelling must match the absolute protected path.
    enforce_size_limit(
        &logs.join("."),
        1,
        LOG_FILE.get().map(PathBuf::as_path),
        LOG_FILE.get().map(PathBuf::as_path),
    )
    .unwrap();
    assert!(cli.exists(), "the cleaner must never unlink the active process log");
    emit("still-linked\n");
    assert_eq!(read(&cli), format!("before-config\nto-cli\n{large}still-linked\n"));

    // No stale protected path: even a previous generation must respect the
    // output currently open, while removing its rotations outside logs/.
    let old = backup_name(&cli, chrono::Utc::now());
    std::fs::write(&old, b"rotation").unwrap();
    enforce_size_limit(&logs, 1, Some(&logs.join(MAIN_LOG)), Some(&cli)).unwrap();
    assert!(cli.exists() && !old.exists());
    emit("after-clean\n");
    assert!(read(&cli).ends_with("after-clean\n"));

    #[cfg(unix)]
    {
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&dir, &alias).unwrap();
        enforce_size_limit(
            &logs,
            1,
            Some(&logs.join(MAIN_LOG)),
            Some(&alias.join("process output.txt")),
        )
        .unwrap();
        assert!(
            cli.exists(),
            "directory aliases must not hide the file open for writing"
        );
        emit("after-alias-clean\n");
        assert!(read(&cli).ends_with("after-alias-clean\n"));
        std::fs::remove_file(alias).unwrap();
    }

    // Stop the asynchronous cleaner before checking exact deletion counts.
    configure_output(&logs, Applied { max_total_mb: 0, ..on }).unwrap();
    #[cfg(target_os = "linux")]
    {
        // Every replaced or disabled cleaner was joined, not left asleep.
        // A joined thread's /proc entry can outlive the join for a moment, so allow
        // the kernel up to two seconds; an unjoined cleaner sleeps for a minute.
        let cleaners = || {
            let count = || {
                std::fs::read_dir("/proc/self/task")
                    .unwrap()
                    .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
                    .filter(|name| name.trim() == "log-dir-cleaner")
                    .count()
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while count() > 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            count()
        };
        assert_eq!(cleaners(), 0, "replaced cleaners must be joined");
        configure_output(&logs, on).unwrap();
        // The thread names itself as it starts, so check the owned handle here.
        assert!(CLEANER.lock().unwrap().is_some(), "a positive limit starts a cleaner");
        stop_cleaner();
        assert!(CLEANER.lock().unwrap().is_none());
        assert_eq!(cleaners(), 0, "stop_cleaner joins the cleaner");
        configure_output(&logs, Applied { max_total_mb: 0, ..on }).unwrap();
    }
    let inside = logs.join("process.log");
    let spelling = logs.join("..").join("logs").join("process.log");
    *OUTPUT.lock().unwrap() = Output::ProcessFile(RotatingFile::new(spelling.clone()));
    emit(&"a".repeat(600));
    let older = logs.join("error-dedupe.log");
    let rotation = backup_name(&inside, chrono::Utc::now());
    std::fs::write(&older, vec![b'b'; 400]).unwrap();
    std::fs::write(&rotation, vec![b'c'; 200]).unwrap();
    for (path, seconds) in [
        (&inside, 1_000_000_000),
        (&older, 1_000_000_001),
        (&rotation, 1_000_000_002),
    ] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }
    // 1,200 bytes, not 2,000: the alias must not count the process family twice.
    assert_eq!(
        enforce_size_limit(&logs, 1_000, Some(&spelling), Some(&spelling)).unwrap(),
        1
    );
    assert!(inside.exists() && rotation.exists() && !older.exists());
    assert_eq!(
        enforce_size_limit(&logs, 1, Some(&logs.join(MAIN_LOG)), Some(&spelling)).unwrap(),
        1
    );
    emit("still-linked-inside\n");
    assert!(read(&inside).ends_with("still-linked-inside\n"));
    #[cfg(unix)]
    {
        let alias = dir.join("alias-logs");
        std::os::unix::fs::symlink(&logs, &alias).unwrap();
        assert_eq!(
            enforce_size_limit(&alias, 1, Some(&alias.join("process.log")), Some(&spelling)).unwrap(),
            0
        );
        std::fs::remove_file(alias).unwrap();
    }
    #[cfg(windows)]
    assert_eq!(
        enforce_size_limit(&logs, 1, Some(&logs.join("PROCESS.LOG")), Some(&spelling)).unwrap(),
        0
    );

    // Restore stdout for the rest of the process.
    *OUTPUT.lock().unwrap() = Output::Stdout;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hooks see the written line itself, logrus level names, the local time and
/// the raw request ID; removed hooks see nothing more.
#[test]
fn hooks_see_each_written_line() {
    use std::sync::Arc;
    type Seen = Vec<(String, &'static str, String)>;
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let id = add_hook({
        let seen = seen.clone();
        Arc::new(move |e: &Entry<'_>| {
            if e.line.contains("hook-marker") {
                seen.lock()
                    .unwrap()
                    .push((e.line.to_owned(), e.level, e.request_id.to_owned()));
            }
        })
    });
    let written = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = {
        let written = written.clone();
        move || SharedWriter(written.clone())
    };
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .event_format(GoFormat)
            .with_writer(writer),
    );
    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!(request_id = " req-123456789 ", "hook-marker one");
        tracing::error!("hook-marker two");
        remove_hook(id);
        tracing::info!("hook-marker three");
    });
    let seen = seen.lock().unwrap().clone();
    let written = String::from_utf8(written.lock().unwrap().clone()).unwrap();
    let lines: Vec<String> = written.split_inclusive('\n').take(2).map(str::to_owned).collect();
    assert_eq!(
        seen,
        [
            (lines[0].clone(), "warning", " req-123456789 ".to_owned()),
            (lines[1].clone(), "error", String::new()),
        ]
    );
    assert!(lines[0].contains("] [23456789] [warn ] ["), "{written}");
}

/// The formatted access line of one GET.
async fn access_logged(app: &mut axum::Router, uri: &str) -> String {
    use tower_service::Service;
    use tracing::instrument::WithSubscriber;
    let written = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = {
        let written = written.clone();
        move || SharedWriter(written.clone())
    };
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .event_format(GoFormat)
            .with_writer(writer),
    );
    let request = axum::http::Request::builder()
        .uri(uri)
        .body(axum::body::Body::empty())
        .unwrap();
    // The line is written when the body ends, so it is read under the subscriber too.
    async {
        let response = app.call(request).await.unwrap();
        axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
    }
    .with_subscriber(subscriber)
    .await;
    String::from_utf8(written.lock().unwrap().clone()).unwrap()
}

/// The query never reaches the log, and it does not hide the path either.
#[tokio::test]
async fn an_access_line_shows_the_path_without_its_query() {
    let rt = crate::testing::runtime("server: {}\n").await;
    let app = axum::Router::new().fallback(|| async { "" });
    let mut app = crate::observability::api::router(&rt, app);
    for (uri, shown) in [
        ("/v1/messages?beta=true", "/v1/messages"),
        ("/v1/models?key=hidden-one", "/v1/models"),
        ("/v1/models?hidden%2Dtwo", "/v1/models"),
        ("/v1/models?Bearer+hidden-three=1", "/v1/models"),
        ("/v1/models/sk-0123456789abcdef0123?alt=sse", "/v1/models/***"),
        ("/v1/x%3Fkey=hidden-four?beta=true", "<redacted url>"),
    ] {
        let line = access_logged(&mut app, uri).await;
        assert!(line.ends_with(&format!(" \"{shown}\"\n")), "{uri}: {line}");
        assert!(
            !line.contains("hidden") && !line.contains("0123456789"),
            "{uri}: {line}"
        );
    }
}

pub(super) struct SharedWriter(pub(super) std::sync::Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The passkey library writes what the browser sent, some of it at the error level.
#[test]
fn no_line_of_the_passkey_library_is_written() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let writer = captured.clone();
    let log = subscriber(LevelFilter::TRACE.boxed(), move || SharedWriter(writer.clone()));
    tracing::subscriber::with_default(log, || {
        tracing::error!(target: "webauthn_rs_core::internals", "planted-core");
        tracing::trace!(target: "webauthn_rs::interface", "planted-api");
        tracing::trace!("kept");
    });
    let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(text.contains("kept") && !text.contains("planted"), "{text}");
}
