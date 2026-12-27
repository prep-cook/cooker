use super::*;

#[test]
fn claude_login_bind_failures_only_report_contention_for_a_busy_port() {
    // Deny both address families on a private thread, even when low ports are unrestricted.
    std::thread::spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let config = Config::default();
        let insn = |code, jf, k| libc::sock_filter { code, jt: 0, jf, k };
        let ret = (libc::BPF_RET | libc::BPF_K) as u16;
        let eq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
        let mut program = [
            insn((libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, 0, 0),
            insn(eq, 1, libc::SYS_bind as u32),
            insn(ret, 0, libc::SECCOMP_RET_ERRNO | libc::EACCES as u32),
            insn(ret, 0, libc::SECCOMP_RET_ALLOW),
        ];
        let filter = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_mut_ptr(),
        };
        // SAFETY: only this thread is restricted and the filter outlives both calls.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            assert_eq!(libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &filter), 0);
        }
        let options = ck_provider::claude_login::LoginOptions {
            no_browser: true,
            callback_port: 80,
        };
        let login = ck_provider::claude_login::login(&config, &options, None);
        let failure = claude_login_error(runtime.block_on(login).unwrap_err());
        let error = io::Error::from_raw_os_error(libc::EACCES);
        assert!(!failure.is::<CallbackPortInUse>());
        let expected = format!("Cannot bind OAuth callback port 80: {error}");
        assert_eq!(failure.to_string(), expected);
    })
    .join()
    .unwrap();
}

#[tokio::test]
async fn claude_login_loads_the_proxy_without_reading_oauth() {
    let proxy = "http://127.0.0.1:9";
    let app = axum::Router::new()
        .route(
            "/admin/v0/config/resources/setting/requests",
            axum::routing::get(move |uri: axum::http::Uri| async move {
                assert_eq!(uri.query(), Some("include_secrets=true"));
                axum::Json(serde_json::json!({"spec": {"proxy-url": proxy}}))
            }),
        )
        .fallback(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let args = crate::cli::parse_args(["cooker", "--claude-login"]).unwrap();
    let config = selected_command(&args)
        .unwrap()
        .online_config(&tui::Client::new(&base, "fake-management-key"))
        .await
        .unwrap();
    assert_eq!(config.document["requests"]["proxy-url"].as_str(), Some(proxy));
    server.abort();
    let _ = server.await;
}
