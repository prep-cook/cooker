use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Saved(Mutex<ck_quota::Image>);

impl ck_quota::Store for Saved {
    fn load(&self) -> std::io::Result<ck_quota::Image> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save(&self, image: &ck_quota::Image) -> std::io::Result<()> {
        *self.0.lock().unwrap() = image.clone();
        Ok(())
    }
}

/// A ledger where the key `demo` has a limit of 100 tokens.
pub async fn limited_to_100() -> (ck_quota::Quota, ck_quota::Writer) {
    let store = Arc::new(Saved::default());
    let (quota, writer) = ck_quota::start(store, Arc::new(ck_quota::TokioClock)).await.unwrap();
    let limit = ck_quota::Limit {
        unit: ck_quota::Unit::Tokens,
        amount: 100,
        reset: ck_quota::Reset::Never,
    };
    quota.configure([("demo".to_owned(), limit)]);
    (quota, writer)
}
