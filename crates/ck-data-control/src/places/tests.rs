use super::*;

const SECOND: Duration = Duration::from_secs(1);

/// The places under `entries`, each a flow mapping of `access.api-keys`.
fn configured(places: &Places, entries: &str) {
    let config = Config::parse(&format!("access: {{api-keys: [other, {entries}]}}\n")).unwrap();
    places.configure(&config);
}

fn places(entries: &str) -> Places {
    let places = Places::default();
    configured(&places, entries);
    places
}

fn take(places: &Places, now: Instant) -> Result<Place, Full> {
    places.take("key-2", now).map(|place| place.expect("a limited key"))
}

#[test]
fn a_pattern_is_matched_without_case_and_thinking_suffix() {
    let patterns = ["claude-sonnet-*".to_owned(), "gpt-6-luna".to_owned()];
    for (model, want) in [
        ("claude-sonnet-5", true),
        (" Claude-Sonnet-5(high) ", true),
        ("gpt-6-luna(xhigh)", true),
        ("GPT-6-LUNA", true),
        ("gpt-6-luna-mini", false),
        ("claude-opus-5", false),
        ("", false),
    ] {
        assert_eq!(allowed(Some(&patterns), model), want, "{model}");
        assert!(allowed(None, model), "{model}");
        assert!(allowed(Some(&["*".to_owned()]), model), "{model}");
    }
}

#[test]
fn a_place_is_free_once_its_request_is_over() {
    let now = Instant::now();
    let places = places("{key: k, max-concurrent-requests: 2}");
    let first = take(&places, now).unwrap();
    let _second = take(&places, now).unwrap();
    assert_eq!(take(&places, now).err(), Some(Full::AtOnce));
    drop(first);
    let _third = take(&places, now).unwrap();
    assert_eq!(take(&places, now).err(), Some(Full::AtOnce));
    assert!(places.take("key-1", now).unwrap().is_none(), "a key without a limit");
}

#[test]
fn a_minute_moves_with_each_request() {
    let start = Instant::now();
    let places = places("{key: k, requests-per-minute: 2}");
    drop(take(&places, start).unwrap());
    drop(take(&places, start + 20 * SECOND).unwrap());
    let full = |wait| Some(Full::Minute { wait });
    assert_eq!(take(&places, start + 30 * SECOND).err(), full(30 * SECOND));
    assert_eq!(take(&places, start + 59 * SECOND).err(), full(SECOND));
    drop(take(&places, start + 60 * SECOND).unwrap());
    // The refused ones took no place: the next one is that of the second request.
    assert_eq!(take(&places, start + 61 * SECOND).err(), full(19 * SECOND));
    take(&places, start + 80 * SECOND).unwrap();
}

#[test]
fn a_withdrawn_request_does_not_count() {
    let now = Instant::now();
    let places = places("{key: k, requests-per-minute: 1, max-concurrent-requests: 1}");
    let refused = take(&places, now).unwrap();
    refused.withdraw();
    assert_eq!(take(&places, now).err(), Some(Full::AtOnce), "it is still under way");
    drop(refused);
    drop(take(&places, now).unwrap());
    assert_eq!(take(&places, now).err(), Some(Full::Minute { wait: MINUTE }));
}

#[test]
fn a_request_within_a_session_counts_towards_the_minute_alone() {
    let now = Instant::now();
    let places = places("{key: k, requests-per-minute: 2, max-concurrent-requests: 1}");
    let _session = take(&places, now).unwrap();
    let turn = places.count("key-2", now).unwrap().unwrap();
    assert_eq!(places.count("key-2", now).err(), Some(Full::Minute { wait: MINUTE }));
    turn.withdraw();
    drop(turn);
    assert!(places.count("key-2", now).is_ok());
    assert_eq!(take(&places, now).err(), Some(Full::AtOnce));
    assert!(places.count("key-2", now + MINUTE).is_ok());
    assert!(places.count("key-1", now).unwrap().is_none());
}

#[test]
fn two_requests_never_both_take_the_last_place() {
    for entry in [
        "{key: k, max-concurrent-requests: 1}",
        "{key: k, requests-per-minute: 1}",
    ] {
        let places = places(entry);
        let now = Instant::now();
        for _ in 0..200 {
            let start = std::sync::Barrier::new(2);
            let race = || {
                start.wait();
                take(&places, now)
            };
            let taken = std::thread::scope(|scope| {
                let other = scope.spawn(race);
                [race(), other.join().unwrap()]
            });
            assert_eq!(taken.iter().filter(|place| place.is_ok()).count(), 1, "{entry}");
            for place in taken.iter().flatten() {
                place.withdraw();
            }
        }
    }
}

#[test]
fn a_changed_entry_keeps_its_places() {
    let now = Instant::now();
    let places = places("{key: k, max-concurrent-requests: 3, requests-per-minute: 3}");
    let running: Vec<_> = (0..3u32).map(|n| take(&places, now + n * SECOND).unwrap()).collect();
    configured(&places, "{key: k, max-concurrent-requests: 1, requests-per-minute: 2}");
    let later = now + 10 * SECOND;
    assert_eq!(take(&places, later).err(), Some(Full::AtOnce));
    drop(running);
    // Two of the three have to leave the minute, the second of them a second after the first.
    assert_eq!(take(&places, later).err(), Some(Full::Minute { wait: 51 * SECOND }));
    configured(&places, "{key: k, max-concurrent-requests: 4}");
    take(&places, later).unwrap();
}

#[test]
fn a_removed_key_leaves_nothing_behind() {
    let now = Instant::now();
    let limited = "{key: k, max-concurrent-requests: 1}";
    let places = places(limited);
    let running = take(&places, now).unwrap();
    configured(&places, "k");
    assert!(lock(&places.0).is_empty());
    configured(&places, limited);
    let _new = take(&places, now).unwrap();
    // It was a place of the removed entry.
    drop(running);
    assert_eq!(take(&places, now).err(), Some(Full::AtOnce));
}
