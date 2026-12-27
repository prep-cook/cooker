//! Share a running grant exchange, never its completed result.

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use std::collections::BTreeMap;
use std::sync::Mutex;

type Flight<T, E> = Shared<BoxFuture<'static, Result<T, E>>>;

pub(crate) struct Flights<T, E>(Mutex<BTreeMap<String, Flight<T, E>>>);

impl<T, E> Flights<T, E>
where
    T: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    pub const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    pub async fn run(
        &'static self,
        key: String,
        exchange: impl Future<Output = Result<T, E>> + Send + 'static,
        failed: impl FnOnce() -> E + Send + 'static,
    ) -> Result<T, E> {
        let flight = {
            let mut flights = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            flights
                .entry(key.clone())
                .or_insert_with(|| {
                    // Even if every waiter leaves, finish spending the token and remove the entry.
                    let task = tokio::spawn(async move {
                        let result = exchange.await;
                        self.0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&key);
                        result
                    });
                    async move { task.await.map_err(|_| failed())? }.boxed().shared()
                })
                .clone()
        };
        flight.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_waiters_leave_the_grant_running_but_completed_results_are_not_reused() {
        static FLIGHTS: Flights<u8, ()> = Flights::new();
        let (send, receive) = tokio::sync::oneshot::channel();
        {
            let first = FLIGHTS.run("token".into(), async { receive.await.map_err(|_| ()) }, || ());
            tokio::pin!(first);
            assert!(futures_util::poll!(first).is_pending());
        }
        let join = FLIGHTS.run("token".into(), async { Ok(2) }, || ());
        tokio::pin!(join);
        assert!(futures_util::poll!(&mut join).is_pending());
        send.send(1).unwrap();
        assert_eq!(join.await, Ok(1));
        assert_eq!(FLIGHTS.run("token".into(), async { Ok(3) }, || ()).await, Ok(3));
    }
}
