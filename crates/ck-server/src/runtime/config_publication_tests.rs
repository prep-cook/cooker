// The runtime side of configuration publication, over `testing::runtime`.
use std::io::Write;
use std::sync::Mutex;
use std::time::Duration;

use super::*;

const TEXT: &str = "access:\n  api-keys: [legacy-key]\napi-keys:\n  openai-compatibility:\n    - {name: mock, base-url: 'http://127.0.0.1:9/v1', keys: [{api-key: sk-up}], models: [{name: up-model}]}\nrouting:\n  providers:\n    order: [[mock], [ghost]]\n";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// Held by every test here: a callsite first reached on a thread without a subscriber caches
/// "never" process-wide, so the tests that log a selector problem take turns with the one
/// that captures it.
static LOGGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn capture() -> (Captured, tracing::subscriber::DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    // Another test thread may have cached a callsite's interest before this subscriber
    // existed (tracing's interest cache is process-wide).
    tracing::callsite::rebuild_interest_cache();
    (captured, guard)
}

/// The `providers` blocks' problems are logged when the runtime
/// is built and on every publication.
#[tokio::test]
async fn selector_problems_are_logged_on_construction_and_publish() {
    let _logging = LOGGING.lock().await;
    let (captured, _guard) = capture();
    let rt = crate::testing::runtime(TEXT).await;
    let problem = "routing.providers: \"ghost\" matches no credential";
    assert_eq!(captured.text().matches(problem).count(), 1, "{}", captured.text());
    let mut next = Config::parse(&TEXT.replace("ghost", "phantom")).unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
    assert!(
        captured
            .text()
            .contains("routing.providers: \"phantom\" matches no credential")
    );
}

#[tokio::test]
async fn an_unsupported_profiler_enable_is_reported_at_startup_and_reload() {
    let _logging = LOGGING.lock().await;
    let (log, _guard) = capture();
    let on = "observability: {pprof: {enable: true}}\n";
    let rt = crate::testing::runtime(on).await;
    let warnings = || log.text().matches("this build lacks the profiler").count();
    let per_enable = usize::from(!cfg!(feature = "pprof"));
    assert_eq!(warnings(), per_enable);
    let publish = |text| {
        let mut next = Config::parse(text).unwrap();
        next.auth_dir = rt.config().auth_dir.clone();
        assert!(rt.publish_config(next));
    };
    publish(on);
    assert_eq!(warnings(), per_enable);
    publish("observability: {pprof: {enable: false}}\n");
    assert_eq!(warnings(), per_enable);
    publish(on);
    assert_eq!(warnings(), 2 * per_enable);
}

#[tokio::test]
async fn refused_payload_rule_is_not_published() {
    let _logging = LOGGING.lock().await;
    let rt = crate::testing::runtime("").await;
    let before = rt.config();
    let mut changes = rt.subscribe_config();
    let mut next = Config::parse(
        "requests:\n  payload:\n    filter:\n      - models: [{name: '*'}]\n        params: ['@reverse']\n",
    )
    .unwrap();
    next.auth_dir = before.auth_dir.clone();
    assert!(!rt.publish_config(next));
    assert!(Arc::ptr_eq(&before, &rt.config()));
    assert!(changes.try_next().is_none());
}

/// Old `publish_config`: a request's snapshot taken before a publication keeps its view and
/// rules; subscribers get every publication in order; a runtime bound to a persistent owner
/// refuses the volatile port without effects.
#[tokio::test]
async fn publication_swaps_the_view_for_later_requests_only() {
    let _logging = LOGGING.lock().await;
    let rt = crate::testing::runtime(TEXT).await;
    let mut changes = rt.subscribe_config();
    let (before, _) = rt.request_snapshot();
    let mut next = Config::parse(&TEXT.replace("[legacy-key]", "[other-key]")).unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
    assert!(before.resolve(b"legacy-key").is_ok());
    let (after, _) = rt.request_snapshot();
    assert!(after.resolve(b"legacy-key").is_err());
    assert!(after.resolve(b"other-key").is_ok());
    let change = changes.try_next().expect("the publication is delivered");
    assert_eq!(change.sequence, 1);
    assert!(Arc::ptr_eq(&change.config, after.config()));
    rt.bind_configuration(|| {});
    assert!(!rt.publish_config(Config::parse(TEXT).unwrap()));
    assert!(rt.request_snapshot().0.resolve(b"other-key").is_ok());
}

#[tokio::test]
async fn config_routing_drives_policy_at_startup_and_on_publish() {
    let _logging = LOGGING.lock().await;
    use ck_config::routing::Strategy;
    // The routing block reaches the scheduler.
    let rt = crate::testing::runtime(
        "routing:\n  strategy: fill-first\n  session-affinity-ttl: 250ms\n  retry:\n    request-retry: 2\n",
    )
    .await;
    let routing = rt.control.selector().routing();
    assert_eq!(routing.strategy, Strategy::FillFirst);
    assert_eq!(rt.request_snapshot().1.request_retry, 2);
    assert_eq!(routing.session_affinity_ttl, Duration::from_secs(1));

    rt.publish_config(Config::parse("routing:\n  strategy: weighted-round-robin\n").unwrap());
    let routing = rt.control.selector().routing();
    assert_eq!(routing.strategy, Strategy::WeightedRoundRobin);
    assert_eq!(rt.request_snapshot().1.request_retry, 0);
    assert_eq!(routing.session_affinity_ttl, Duration::from_secs(3600));
}

/// Standalone publications reach runtime consumers one by one, in
/// order, each with its own view; a dropped subscriber is pruned.
#[tokio::test]
async fn runtime_consumers_receive_every_publication_in_order() {
    let _logging = LOGGING.lock().await;
    let rt = crate::testing::runtime("server:\n  port: 8501\n").await;
    let mut kept = rt.subscribe_config();
    let dropped = rt.subscribe_config();
    assert_eq!(kept.current().config.port, 8501);
    let start = kept.current().sequence;
    drop(dropped);
    assert!(rt.publish_config(Config::parse("server:\n  port: 8502\n").unwrap()));
    assert!(rt.publish_config(Config::parse("server:\n  port: 8503\n").unwrap()));
    let first = kept.try_next().expect("the first publication");
    let second = kept.try_next().expect("the second publication");
    assert_eq!((first.sequence, first.config.port), (start + 1, 8502));
    assert_eq!((second.sequence, second.config.port), (start + 2, 8503));
    assert!(kept.try_next().is_none());
    // The view a consumer holds is its input, whatever was published later.
    assert_eq!(first.config.port, 8502);
    assert_eq!(rt.config().port, 8503);
    assert_eq!(rt.config_changes.lock().unwrap().subscribers.len(), 1);
}

/// A request's observation needs the generation of its configuration. Startup work that
/// subscribes at the same moment delays the answer; it does not make the observation go missing.
#[tokio::test]
async fn an_observed_generation_waits_for_a_subscriber() {
    let rt = crate::testing::runtime("server:\n  port: 8501\n").await;
    let config = rt.config();
    let current = rt.subscribe_config().current().sequence;
    let held = rt.config_changes.lock().unwrap();
    let ready = std::sync::Barrier::new(2);
    let observed = std::thread::scope(|scope| {
        let request = scope.spawn(|| {
            ready.wait();
            rt.observed_config_generation(&config)
        });
        ready.wait();
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        request.join().unwrap()
    });
    assert_eq!(observed, Some(current));
}

/// A request on an earlier view gets the registry of its own
/// configuration, built for it alone; the installed view's cached registry stays, so the
/// requests on it keep sharing one.
#[tokio::test]
async fn an_earlier_views_registry_leaves_the_installed_cache() {
    let text = "api-keys:\n  openai-compatibility:\n    - {name: mock, prefix: edge, base-url: 'http://127.0.0.1:9/v1', keys: [{api-key: sk-up}], models: [{name: up-model}]}\n";
    let rt = crate::testing::runtime(text).await;
    let earlier = rt.config();
    let mut next = Config::parse(&format!("{text}routing:\n  force-model-prefix: true\n")).unwrap();
    next.auth_dir = earlier.auth_dir.clone();
    assert!(rt.publish_config(next));
    let installed = rt.registry();
    let (epoch, credentials) = rt.store.epoch_snapshot();
    let old = rt.registry_for(&earlier, epoch, &credentials);
    assert_eq!(
        old.providers("up-model").len(),
        1,
        "the earlier view lists the bare name"
    );
    assert!(
        installed.providers("up-model").is_empty(),
        "the installed view does not"
    );
    assert!(
        Arc::ptr_eq(&installed, &rt.registry()),
        "the installed cache was replaced"
    );

    // Even with the installed config, a registry built for an older credential epoch
    // must not displace the live cache.
    let config = rt.config();
    rt.store.reconcile(Vec::new());
    let empty = rt.registry();
    assert!(empty.providers("edge/up-model").is_empty());
    let prior_epoch = rt.registry_for(&config, epoch, &credentials);
    assert_eq!(prior_epoch.providers("edge/up-model").len(), 1);
    assert!(
        Arc::ptr_eq(&empty, &rt.registry()),
        "a stale credential epoch replaced the cache"
    );
    rt.finish_shutdown().await.unwrap();
}

const SIGNATURE_CHILD: &str = "COOKER_SIGNATURE_CACHE_TEST_CHILD";

/// The signature cache settings reach the translators at startup and on publish. Their
/// flags are process-wide and every runtime sets them, so the assertions run alone.
#[tokio::test]
async fn signature_cache_settings_apply_at_startup_and_on_publish() {
    use ck_provider::cache::{signature_bypass_strict, signature_cache_enabled};
    if std::env::var_os(SIGNATURE_CHILD).is_none() {
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::config_publication::tests::signature_cache_settings_apply_at_startup_and_on_publish",
            ])
            .env(SIGNATURE_CHILD, "1")
            .output()
            .await
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success() && out.contains("1 passed"), "{out}");
        return;
    }
    const SET: &str =
        "oauth: {providers: {antigravity: {signature-cache-enabled: false, signature-bypass-strict: true}}}\n";
    let rt = crate::testing::runtime(SET).await;
    assert!(!signature_cache_enabled() && signature_bypass_strict());
    assert!(rt.publish_config(Config::parse("{}\n").unwrap()));
    assert!(signature_cache_enabled() && !signature_bypass_strict());
    assert!(rt.publish_config(Config::parse(SET).unwrap()));
    assert!(!signature_cache_enabled() && signature_bypass_strict());
}
