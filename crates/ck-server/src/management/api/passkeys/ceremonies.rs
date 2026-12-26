//! The ceremonies under way: what the server asked a browser to sign, until the answer comes.
//!
//! A ceremony is answered once. [`Ceremonies::take`] removes it before anything of the answer is
//! checked, so a wrong answer spends it and of two equal answers one finds nothing. Anyone who
//! reaches the sign-in may begin one without a credential, so their number is bounded, and so
//! is how often an address may ask ([`Budget`]).
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use webauthn_rs::prelude::{DiscoverableAuthentication, PasskeyRegistration, Uuid};

use crate::management::api::session::random_id;

/// How long a browser has to answer.
pub(crate) const LIFETIME: Duration = Duration::from_secs(5 * 60);
const MAX_PENDING: usize = 256;
const MAX_PENDING_PER_ADDRESS: usize = 8;

const WINDOW: Duration = Duration::from_secs(60);
const MAX_REQUESTS: u32 = 300;
const MAX_REQUESTS_PER_ADDRESS: u32 = 30;

/// What a ceremony is for, with what its answer has to come with.
pub(crate) enum Purpose {
    /// A new passkey, for the holder of the session that began it.
    Enrol {
        /// Digest of the session's id.
        session: [u8; 32],
        label: String,
        user_handle: Uuid,
        state: PasskeyRegistration,
    },
    /// A sign-in, in the browser that began it.
    SignIn {
        /// Digest of the browser's cookie.
        browser: [u8; 32],
        /// `Sessions::generation` when it began.
        generation: u64,
        lifetime: Duration,
        path: String,
        state: DiscoverableAuthentication,
    },
}

/// One ceremony. No `Debug`, so that no log line can hold a challenge.
pub(crate) struct Ceremony {
    /// The origin that its options were made for.
    pub(crate) origin: String,
    pub(crate) purpose: Purpose,
}

struct Pending {
    address: String,
    expires: Instant,
    ceremony: Ceremony,
}

#[derive(Default)]
pub(crate) struct Ceremonies(Mutex<HashMap<String, Pending>>);

impl Ceremonies {
    fn pending(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `ceremony` for [`LIFETIME`] and returns its id. Where too many wait, of this address
    /// or of all, how long until one of those ends.
    pub(crate) fn begin(&self, address: &str, ceremony: Ceremony, now: Instant) -> Result<String, Duration> {
        let mut pending = self.pending();
        pending.retain(|_, held| now < held.expires);
        // When the first of the ceremonies of `address`, or of all, ends if `most` of them wait.
        let full = |address: Option<&str>, most: usize| {
            let held = pending
                .values()
                .filter(|held| address.is_none_or(|address| held.address == address));
            let ends: Vec<Instant> = held.map(|held| held.expires).collect();
            (ends.len() >= most).then(|| ends.into_iter().min()).flatten()
        };
        let full = full(Some(address), MAX_PENDING_PER_ADDRESS).or_else(|| full(None, MAX_PENDING));
        if let Some(ends) = full {
            return Err(ends - now);
        }
        let id = random_id();
        let held = Pending {
            address: address.to_owned(),
            expires: now + LIFETIME,
            ceremony,
        };
        pending.insert(id.clone(), held);
        Ok(id)
    }

    /// Removes the ceremony `id` and returns it, unless its time is over.
    pub(crate) fn take(&self, id: &str, now: Instant) -> Option<Ceremony> {
        let held = self.pending().remove(id)?;
        (now < held.expires).then_some(held.ceremony)
    }

    /// Whether a sign-in of the browser whose cookie has this digest waits for its answer.
    pub(crate) fn waits_for(&self, cookie: &[u8; 32], now: Instant) -> bool {
        self.pending().values().any(|held| {
            now < held.expires && matches!(&held.ceremony.purpose, Purpose::SignIn { browser, .. } if browser == cookie)
        })
    }

    /// Drops every ceremony, when every session is ended: none could be finished any more.
    pub(crate) fn end_all(&self) {
        self.pending().clear();
    }

    /// Drops what no browser answered; runs from the hourly purge.
    pub(crate) fn purge(&self, now: Instant) {
        self.pending().retain(|_, held| now < held.expires);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.pending().len()
    }
}

struct Window {
    since: Instant,
    requests: u32,
    by_address: HashMap<String, u32>,
}

/// The sign-in requests in the current minute, of all addresses and of each. It is apart from
/// the count of wrong management keys, so a flood here leaves the key usable. The map holds at
/// most one entry for each request that was admitted.
#[derive(Default)]
pub(crate) struct Budget(Mutex<Option<Window>>);

impl Budget {
    /// Counts one request of `address`. Where it is one too many, how long the window still lasts.
    pub(crate) fn admit(&self, address: &str, now: Instant) -> Result<(), Duration> {
        let mut window = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let window = match &mut *window {
            Some(window) if now.duration_since(window.since) < WINDOW => window,
            window => window.insert(Window {
                since: now,
                requests: 0,
                by_address: HashMap::new(),
            }),
        };
        let sent = window.by_address.get(address).copied().unwrap_or_default();
        if window.requests >= MAX_REQUESTS || sent >= MAX_REQUESTS_PER_ADDRESS {
            return Err(WINDOW - now.duration_since(window.since));
        }
        window.requests += 1;
        window.by_address.insert(address.to_owned(), sent + 1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::api::passkeys::verifier::Verifier;

    fn ceremony() -> Ceremony {
        let (_, state) = Verifier::new("https://a.example").unwrap().start_sign_in();
        Ceremony {
            origin: "https://a.example".into(),
            purpose: Purpose::SignIn {
                browser: [0; 32],
                generation: 0,
                lifetime: WINDOW,
                path: "/".into(),
                state,
            },
        }
    }

    #[test]
    fn a_ceremony_is_taken_once_and_within_its_time() {
        let (ceremonies, now) = (Ceremonies::default(), Instant::now());
        let begin = || ceremonies.begin("192.0.2.1", ceremony(), now).unwrap();
        let (id, late) = (begin(), begin());
        let last = now + LIFETIME - Duration::from_secs(1);
        assert!(ceremonies.take(&id, last).is_some());
        assert!(ceremonies.take(&id, last).is_none(), "taken twice");
        assert!(ceremonies.take(&late, now + LIFETIME).is_none(), "taken after its time");
        assert!(ceremonies.take(&late, now).is_none(), "an earlier instant revives none");
        begin();
        ceremonies.purge(last);
        assert_eq!(ceremonies.len(), 1);
        ceremonies.purge(now + LIFETIME);
        assert_eq!(ceremonies.len(), 0);
    }

    #[test]
    fn the_ceremonies_under_way_are_bounded_for_an_address_and_in_all() {
        let (ceremonies, now) = (Ceremonies::default(), Instant::now());
        let begin = |address: usize, now| ceremonies.begin(&format!("192.0.2.{address}"), ceremony(), now);
        for _ in 0..8 {
            assert!(begin(0, now).is_ok());
        }
        let later = now + LIFETIME / 5;
        assert_eq!(begin(0, later).err(), Some(LIFETIME * 4 / 5));
        for sent in 8..256 {
            assert!(begin(sent / 8, later).is_ok(), "{sent}");
        }
        assert_eq!(begin(200, later).err(), Some(LIFETIME * 4 / 5));
        assert_eq!(ceremonies.len(), 256);
        assert!(begin(0, now + LIFETIME).is_ok(), "the first eight are over");
        assert_eq!(ceremonies.len(), 249);
    }

    #[test]
    fn requests_are_held_to_a_limit_for_an_address_and_in_all() {
        let (budget, start) = (Budget::default(), Instant::now());
        for _ in 0..30 {
            assert_eq!(budget.admit("192.0.2.1", start), Ok(()));
        }
        let later = start + WINDOW / 4;
        assert_eq!(budget.admit("192.0.2.1", later), Err(WINDOW * 3 / 4));
        for address in 0..270 {
            assert_eq!(budget.admit(&format!("2001:db8::{address}"), later), Ok(()));
        }
        assert_eq!(budget.admit("192.0.2.2", later), Err(WINDOW * 3 / 4));
        let held = budget.0.lock().unwrap().as_ref().unwrap().by_address.len();
        assert_eq!(held, 271, "a refused address is not kept");
        assert_eq!(budget.admit("192.0.2.1", start + WINDOW), Ok(()));
    }
}
