//! How far apart the writer saves, and what a wait between saves does not delay.

use super::super::*;

async fn pass(millis: u64) {
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

/// How often the store was written, and the count it holds.
fn written(store: &MemoryStore) -> (usize, Option<u64>) {
    (store.saves.load(Ordering::SeqCst), store.saved_use("demo"))
}

#[tokio::test(start_paused = true)]
async fn a_quiet_time_saves_at_once_and_what_follows_is_gathered_for_five_seconds() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started_with(&store, 100, Arc::new(TokioClock)).await;
    settle(&quota, total(1));
    pass(1).await;
    assert_eq!(written(&store), (1, Some(1)));
    settle(&quota, total(2));
    settle(&quota, total(3));
    pass(4_900).await;
    assert_eq!(written(&store), (1, Some(1)));
    pass(200).await;
    assert_eq!(written(&store), (2, Some(6)));
    pass(10_000).await;
    settle(&quota, total(1));
    pass(1).await;
    assert_eq!(written(&store), (3, Some(7)));
}

#[tokio::test(start_paused = true)]
async fn a_stop_saves_what_was_gathered_without_waiting() {
    let store = MemoryStore::with(&[]);
    let (quota, writer) = started_with(&store, 100, Arc::new(TokioClock)).await;
    settle(&quota, total(1));
    pass(1).await;
    settle(&quota, total(2));
    let began = tokio::time::Instant::now();
    writer.shutdown().await.unwrap();
    assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
    assert_eq!(written(&store), (2, Some(3)));
}

/// Retries at once and never ends the wait that follows a save.
struct Gathering;

impl Clock for Gathering {
    fn today(&self) -> NaiveDate {
        TokioClock.today()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        match duration.as_secs() {
            5 => Box::pin(std::future::pending()),
            _ => Box::pin(tokio::task::yield_now()),
        }
    }
}

#[tokio::test]
async fn a_retry_that_succeeds_resumes_admission_before_later_charges_are_saved() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started_with(&store, 100, Arc::new(Gathering)).await;
    let mut running = admit(&quota).scope();
    running.observe(total(2));
    store.fail(true);
    settle(&quota, total(1));
    eventually("the fault", || quota.fault().is_some()).await;
    store.hold();
    eventually("a held retry", || store.stopped_at_gate.load(Ordering::SeqCst) == 1).await;
    quota.settle(&mut running).unwrap();
    store.fail(false);
    store.release();
    eventually("admission", || quota.fault().is_none()).await;
    assert_eq!((quota.revisions().live, quota.revisions().saved), (2, 1));
    admit(&quota);
}
