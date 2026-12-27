use std::path::PathBuf;

use tokio::io::DuplexStream;
use tokio::time::Instant;

use super::*;

const PASSWORD: &str = "fixture-password";

struct Fixture {
    management: Arc<Management>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Management over a private database holding `yaml`; an empty `password` sets none.
fn fixture(yaml: &str, password: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("cooker-resp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = Arc::new(crate::testing::config_store(&dir.join("test.db")).unwrap());
    store.import_yaml(yaml, "test", "resp").unwrap();
    let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let rt = crate::testing::runtime_with_db(config, vec![], db);
    let options = crate::management::api::Options {
        management_password: Some(password.into()),
        ..Default::default()
    };
    Fixture {
        management: Management::with_options(rt, store, options),
        dir,
    }
}

/// A connection from this machine.
fn connect(server: &Fixture) -> DuplexStream {
    let (client, io) = tokio::io::duplex(1 << 16);
    let peer = SocketAddr::from(([127, 0, 0, 1], 1));
    tokio::spawn(serve(io, peer, server.management.clone()));
    client
}

fn command(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len());
    for arg in args {
        out += &format!("${}\r\n{arg}\r\n", arg.len());
    }
    out.into_bytes()
}

async fn ask(client: &mut DuplexStream, args: &[&str], reply: &str) {
    client.write_all(&command(args)).await.unwrap();
    let mut got = vec![0; reply.len()];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut got))
        .await
        .expect("a reply")
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&got), reply);
}

/// What the server still sends before it closes the connection, which it must.
async fn rest(client: &mut DuplexStream) -> String {
    let mut got = Vec::new();
    tokio::time::timeout(SIGN_IN_WITHIN * 2, client.read_to_end(&mut got))
        .await
        .expect("the connection closes")
        .unwrap();
    String::from_utf8_lossy(&got).into_owned()
}

#[tokio::test]
async fn a_command_over_the_limits_is_refused_before_and_after_auth() {
    let server = fixture("oauth: {}\n", PASSWORD);
    let long = "a".repeat(MAX_ARG_BYTES + 2);
    for input in [
        format!("*{}\r\n", MAX_ARGS + 1),
        format!("*1\r\n${}\r\n", MAX_ARG_BYTES + 1),
        format!("*1\r\n+{long}"),
        // One byte too many, ended by `\n` alone.
        format!("*1\r\n+{}\n", "a".repeat(MAX_ARG_BYTES + 1)),
        format!("*{long}"),
    ] {
        let mut client = connect(&server);
        client.write_all(input.as_bytes()).await.unwrap();
        assert_eq!(rest(&mut client).await, "-ERR protocol error\r\n");
    }
    // The largest command allowed is read whole and answered.
    let longest = "a".repeat(MAX_ARG_BYTES);
    let mut client = connect(&server);
    let largest = [longest.as_str(); MAX_ARGS];
    ask(&mut client, &largest, "-NOAUTH Authentication required.\r\n").await;
    ask(&mut client, &["AUTH", PASSWORD], "+OK\r\n").await;
    let over = format!("*{}\r\n", MAX_ARGS + 1);
    client.write_all(over.as_bytes()).await.unwrap();
    assert_eq!(rest(&mut client).await, "-ERR protocol error\r\n");
}

#[tokio::test(start_paused = true)]
async fn only_a_signed_in_connection_may_idle() {
    let server = fixture("oauth: {}\n", PASSWORD);
    let mut signed_in = connect(&server);
    ask(&mut signed_in, &["AUTH", PASSWORD], "+OK\r\n").await;
    let started = Instant::now();
    let mut silent = connect(&server);
    let mut halfway = connect(&server);
    halfway.write_all(b"*2\r\n$4\r\nAUTH\r\n").await.unwrap();
    assert_eq!(rest(&mut silent).await, "");
    assert_eq!(rest(&mut halfway).await, "");
    let waited = started.elapsed();
    assert!((SIGN_IN_WITHIN..SIGN_IN_WITHIN * 2).contains(&waited), "{waited:?}");
    tokio::time::sleep(SIGN_IN_WITHIN * 6).await;
    ask(&mut signed_in, &["LPOP", "usage"], "$-1\r\n").await;
}

#[tokio::test]
async fn a_new_key_or_remote_policy_ends_signed_in_connections() {
    let old = bcrypt::hash(PASSWORD, 4).unwrap();
    let new = bcrypt::hash("next-password", 4).unwrap();
    let yaml = |secret: &str, remote: bool| {
        format!("management: {{secret-key: '{secret}', allow-remote: {remote}}}\noauth: {{}}\n")
    };
    for changed in [yaml(&new, false), yaml(&old, true)] {
        let server = fixture(&yaml(&old, false), "");
        let publish = |yaml: &str| {
            server
                .management
                .commit_with(|store| store.import_yaml(yaml, "test", "resp"))
                .unwrap();
        };
        let mut idle = connect(&server);
        ask(&mut idle, &["AUTH", PASSWORD], "+OK\r\n").await;
        let mut subscriber = connect(&server);
        ask(&mut subscriber, &["AUTH", PASSWORD], "+OK\r\n").await;
        let subscribed = "*3\r\n$9\r\nsubscribe\r\n$6\r\nerrors\r\n:1\r\n";
        ask(&mut subscriber, &["SUBSCRIBE", "errors"], subscribed).await;

        // Another setting leaves both signed in.
        let statistics = "observability: {usage: {usage-statistics-enabled: true}}\n";
        publish(&(yaml(&old, false) + statistics));
        ask(&mut idle, &["LPOP", "usage"], "$-1\r\n").await;
        ask(&mut subscriber, &["PING"], "*2\r\n$4\r\npong\r\n$-1\r\n").await;

        publish(&changed);
        // Nothing published after the change reaches a connection signed in before it.
        server.management.rt.usage_queue().enqueue_error(b"{}");
        assert_eq!(rest(&mut subscriber).await, "");
        assert_eq!(rest(&mut idle).await, "");
    }
}
