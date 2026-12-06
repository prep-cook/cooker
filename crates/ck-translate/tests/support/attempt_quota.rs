use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Saved(Mutex<Option<ck_quota::Snapshot>>);

impl ck_quota::Store for Saved {
    fn load(&self) -> std::io::Result<Option<ck_quota::Snapshot>> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save(&self, snapshot: &ck_quota::Snapshot) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(snapshot.clone());
        Ok(())
    }
}

pub async fn starting_at_100() -> (ck_quota::Quota, ck_quota::Writer) {
    let store = Arc::new(Saved::default());
    ck_quota::initialize(&*store, "demo", 100).unwrap();
    ck_quota::start(store, Arc::new(ck_quota::TokioClock)).await.unwrap()
}
