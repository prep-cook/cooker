//! The ceremonies under way: what the server asked a browser to sign, until the answer comes.
//!
//! A ceremony is answered once. [`Ceremonies::take`] removes it before anything of the answer is
//! checked, so a wrong answer spends it and of two equal answers one finds nothing. Anyone who
//! reaches the sign-in may begin one without a credential, so their number is bounded, and so
//! is how often an address may ask ([`Budget`]). When all places are taken, a new ceremony takes
//! that of the address with the most, so that waiting ones keep nobody out. Enrolments, which
//! need the management key, are bounded apart, so that sign-ins cannot take their places.
//! Addresses are grouped as for the ban ([`counted`]).
use std::cmp::Reverse;
use std::collections::HashMap;
use std::mem::discriminant;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use webauthn_rs::prelude::{DiscoverableAuthentication, PasskeyRegistration, Uuid};

use crate::management::api::access::counted;
use crate::management::api::session::random_id;

/// How long a browser has to answer.
pub(crate) const LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Of one [`Purpose`], as the limit for each address is.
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
    address: Option<IpAddr>,
    expires: Instant,
    ceremony: Ceremony,
}

#[derive(Default)]
pub(crate) struct Ceremonies(Mutex<HashMap<String, Pending>>);

impl Ceremonies {
    fn pending(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `ceremony` for [`LIFETIME`] and returns its id. Where too many of its purpose wait
    /// of this address, how long until one of those ends. Where too many wait of all, the oldest
    /// of the address that has the most is dropped.
    pub(crate) fn begin(&self, address: &str, ceremony: Ceremony, now: Instant) -> Result<String, Duration> {
        let mut pending = self.pending();
        pending.retain(|_, held| now < held.expires);
        let (address, purpose) = (counted(address), discriminant(&ceremony.purpose));
        // Of each address how many wait, and when the oldest of them ends, with its id.
        let mut waiting: HashMap<Option<IpAddr>, (usize, Instant, &String)> = HashMap::new();
        for (id, held) in pending.iter() {
            if discriminant(&held.ceremony.purpose) == purpose {
                let (count, first, oldest) = waiting.entry(held.address).or_insert((0, held.expires, id));
                *count += 1;
                if held.expires < *first {
                    (*first, *oldest) = (held.expires, id);
                }
            }
        }
        if let Some((count, first, _)) = waiting.get(&address)
            && *count >= MAX_PENDING_PER_ADDRESS
        {
            return Err(*first - now);
        }
        let full = waiting.values().map(|(count, ..)| count).sum::<usize>() >= MAX_PENDING;
        let most = waiting
            .into_values()
            .max_by_key(|(count, first, _)| (*count, Reverse(*first)));
        if let Some(oldest) = most.filter(|_| full).map(|(.., id)| id.clone()) {
            pending.remove(&oldest);
        }
        let id = random_id();
        let held = Pending {
            address,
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
    by_address: HashMap<Option<IpAddr>, u32>,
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
        let address = counted(address);
        let sent = window.by_address.get(&address).copied().unwrap_or_default();
        if window.requests >= MAX_REQUESTS || sent >= MAX_REQUESTS_PER_ADDRESS {
            return Err(WINDOW - now.duration_since(window.since));
        }
        window.requests += 1;
        window.by_address.insert(address, sent + 1);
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

    fn enrolment() -> Ceremony {
        let (_, state) = Verifier::new("https://a.example")
            .unwrap()
            .start_enrolment(Uuid::nil(), Vec::new());
        Ceremony {
            origin: "https://a.example".into(),
            purpose: Purpose::Enrol {
                session: [0; 32],
                label: "Laptop".into(),
                user_handle: Uuid::nil(),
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
        assert!(begin(200, later).is_ok(), "a new address finds a place");
        assert_eq!(ceremonies.len(), 256);
        // Enrolments have places of their own, as many for an address.
        for _ in 0..8 {
            assert!(ceremonies.begin("192.0.2.0", enrolment(), later).is_ok());
        }
        let ninth = ceremonies.begin("192.0.2.0", enrolment(), later);
        assert_eq!(ninth.err(), Some(LIFETIME));
        assert_eq!(ceremonies.len(), 264);
        // One of the first eight made room for the new address.
        assert!(begin(0, now + LIFETIME).is_ok(), "the other seven are over");
        assert_eq!(ceremonies.len(), 258);
    }

    #[test]
    fn a_full_pool_drops_the_oldest_ceremony_of_the_address_with_the_most() {
        let (ceremonies, now) = (Ceremonies::default(), Instant::now());
        let at = |second| now + Duration::from_secs(second);
        let enrolment = ceremonies.begin("192.0.2.0", enrolment(), now).unwrap();
        let alone = ceremonies.begin("198.51.100.1", ceremony(), now).unwrap();
        // 31 addresses with eight each, and one with seven.
        let crowd: Vec<String> = (0..255)
            .map(|sent| {
                let address = format!("192.0.2.{}", sent / 8);
                ceremonies.begin(&address, ceremony(), at(1 + sent)).unwrap()
            })
            .collect();
        let new = ceremonies.begin("198.51.100.2", ceremony(), at(256)).unwrap();
        assert_eq!(ceremonies.len(), 257);
        assert!(ceremonies.take(&crowd[0], at(256)).is_none(), "made room");
        for kept in [&enrolment, &alone, &crowd[1], &new] {
            assert!(ceremonies.take(kept, at(256)).is_some());
        }
    }

    #[test]
    fn the_addresses_of_a_64_share_their_limits() {
        let (ceremonies, budget, now) = (Ceremonies::default(), Budget::default(), Instant::now());
        let address = |host: u32| format!("2001:db8:1:2::{host}");
        for host in 0..8 {
            assert!(ceremonies.begin(&address(host), ceremony(), now).is_ok());
        }
        assert!(ceremonies.begin(&address(8), ceremony(), now).is_err());
        assert!(ceremonies.begin("2001:db8:1:3::1", ceremony(), now).is_ok());
        for host in 0..30 {
            assert_eq!(budget.admit(&address(host), now), Ok(()));
        }
        assert!(budget.admit(&address(30), now).is_err());
        assert_eq!(budget.admit("2001:db8:1:3::1", now), Ok(()));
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
            assert_eq!(budget.admit(&format!("2001:db8:0:{address}::1"), later), Ok(()));
        }
        assert_eq!(budget.admit("192.0.2.2", later), Err(WINDOW * 3 / 4));
        let held = budget.0.lock().unwrap().as_ref().unwrap().by_address.len();
        assert_eq!(held, 271, "a refused address is not kept");
        assert_eq!(budget.admit("192.0.2.1", start + WINDOW), Ok(()));
    }
}
