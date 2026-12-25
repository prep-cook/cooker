use super::*;

fn spec() -> ServiceSpec {
    ServiceSpec {
        instance_name: "My Box-8F3B".into(),
        service_type: "_ai-gateway._tcp".into(),
        domain: "local.".into(),
        port: 8317,
        subtypes: vec!["_responses".into()],
        text_records: vec!["version=1".into(), "product=cooker".into()],
        interfaces: vec![],
        advertised_ips: vec!["192.0.2.7".parse().unwrap(), "fe80::7".parse().unwrap()],
    }
}

fn service() -> Service {
    let s = spec();
    Service {
        service_name: "_ai-gateway._tcp.local.".into(),
        instance_name: format!("{}._ai-gateway._tcp.local.", s.instance_name),
        type_name: "_services._dns-sd._udp.local.".into(),
        subtypes: vec!["_responses._sub._ai-gateway._tcp.local.".into()],
        host: "box.local.".into(),
        port: s.port,
        text: s.text_records,
        ips: s.advertised_ips,
    }
}

fn question(name: &str, qclass: u16) -> Message {
    Message {
        questions: vec![Question {
            name: name.into(),
            qtype: TYPE_PTR,
            qclass,
        }],
        ..Default::default()
    }
}

#[test]
fn responder_answers_round_trip_through_the_browser() {
    let svc = service();
    let query = question("_ai-gateway._tcp.local.", CLASS_IN);
    let resp = svc.answer(&query.questions[0], &query).unwrap();
    assert_eq!(resp.flags, FLAGS_AUTHORITATIVE_RESPONSE);
    let wire = resp.encode().unwrap();
    let mut browser = Browser {
        service: "_ai-gateway._tcp".into(),
        domain: "local.".into(),
        service_name: "_ai-gateway._tcp.local.".into(),
        sent: HashMap::new(),
    };
    let entries = browser.handle(&Message::decode(&wire).unwrap());
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    // miekg presentation form: the space in the instance label is escaped.
    assert_eq!(e.instance, "My\\ Box-8F3B");
    assert_eq!((e.host.as_str(), e.port), ("box.local.", 8317));
    assert_eq!(e.ipv4, vec!["192.0.2.7".parse::<IpAddr>().unwrap()]);
    assert_eq!(e.ipv6, vec!["fe80::7".parse::<IpAddr>().unwrap()]);
    // Emitted once per browse; a goodbye forgets it.
    assert!(browser.handle(&Message::decode(&wire).unwrap()).is_empty());
    let mut bye = Message::default();
    svc.lookup(&mut bye, 0, true);
    assert!(
        browser
            .handle(&Message::decode(&bye.encode().unwrap()).unwrap())
            .is_empty()
    );
    assert_eq!(browser.handle(&Message::decode(&wire).unwrap()).len(), 1);
}

/// Packets captured from Go's zeroconf advertiser on a dummy interface (README.md).
#[test]
fn decodes_compressed_packets_from_go_zeroconf() {
    let packets: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/discovery_go_packets.json")).unwrap();
    let decode = |k: &str| {
        let hex = packets[k].as_str().unwrap();
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        Message::decode(&bytes).unwrap_or_else(|| panic!("{k} decodes"))
    };
    let mut browser = Browser {
        service: "_ai-gateway._tcp".into(),
        domain: "local.".into(),
        service_name: "_ai-gateway._tcp.local.".into(),
        sent: HashMap::new(),
    };
    let entries = browser.handle(&decode("answer"));
    assert_eq!(entries.len(), 1);
    let svc = entry_to_discovered(&entries[0]);
    assert_eq!(svc.instance_name, "Go\\ Box-4DE2");
    assert_eq!((svc.host.as_str(), svc.port), ("e2b.local.", 18317));
    assert_eq!(svc.ipv4, vec!["10.77.0.1".parse::<IpAddr>().unwrap()]);
    assert_eq!(svc.raw_txt["instance_id"], "4DE2");
    assert_eq!(decode("announce").answers.len(), 11);
    assert!(decode("goodbye").answers.iter().all(|r| r.ttl == 0));
    assert_eq!(decode("probe").authority.len(), 2);
    // Our own encoding of the same announcement decodes to the same records.
    let announce = decode("announce");
    assert_eq!(Message::decode(&announce.encode().unwrap()).unwrap(), announce);
}

#[test]
fn expired_entries_are_swept_and_emitted_again() {
    let svc = service();
    let mut resp = Message::default();
    svc.browsing(&mut resp);
    let wire = Message::decode(&resp.encode().unwrap()).unwrap();
    let mut browser = Browser {
        service: "_ai-gateway._tcp".into(),
        domain: "local.".into(),
        service_name: "_ai-gateway._tcp.local.".into(),
        sent: HashMap::new(),
    };
    assert_eq!(browser.handle(&wire).len(), 1);
    browser.sweep(std::time::Instant::now());
    assert!(browser.handle(&wire).is_empty(), "TTL 3200 has not expired");
    browser.sweep(std::time::Instant::now() + Duration::from_secs(3201));
    assert_eq!(browser.handle(&wire).len(), 1);
    // A zero-length A record resolves the entry (Go's nil IP) without an address.
    let mut nil_only = wire.clone();
    nil_only
        .additional
        .retain(|r| !matches!(r.data, RData::A(_) | RData::Aaaa(_)));
    nil_only.additional.push(Record {
        name: "box.local.".into(),
        class: CLASS_IN,
        ttl: 120,
        data: RData::Empty(TYPE_A),
    });
    browser.sent.clear();
    let entries = browser.handle(&nil_only);
    assert!(entries[0].nil_addr && entries[0].ipv4.is_empty());
    assert!(entry_to_discovered(&entries[0]).ipv4.is_empty());
}

#[test]
fn known_answers_suppress_and_unknown_names_are_ignored() {
    let svc = service();
    let mut query = question("_ai-gateway._tcp.local.", CLASS_IN);
    query
        .answers
        .push(svc.ptr(&svc.service_name, &svc.instance_name, TTL / 2));
    assert!(svc.answer(&query.questions[0], &query).is_none());
    query.answers[0].ttl = TTL / 2 - 1;
    assert!(svc.answer(&query.questions[0], &query).is_some());
    let other = question("_other._tcp.local.", CLASS_IN);
    assert!(svc.answer(&other.questions[0], &other).is_none());
    // Go compares the unescaped instance name with the escaped presentation name
    // it decoded, so an instance with a space never matches; neither do we.
    let lookup = question("My\\ Box-8F3B._ai-gateway._tcp.local.", CLASS_IN);
    assert!(svc.answer(&lookup.questions[0], &lookup).is_none());
    let sub = question("_responses._sub._ai-gateway._tcp.local.", CLASS_IN);
    assert_eq!(svc.answer(&sub.questions[0], &sub).unwrap().answers.len(), 1);
    let enumerate = question("_services._dns-sd._udp.local.", CLASS_IN);
    let resp = svc.answer(&enumerate.questions[0], &enumerate).unwrap();
    assert_eq!(resp.answers[0].data, RData::Ptr("_ai-gateway._tcp.local.".into()));
}

#[test]
fn lookup_answers_match_zeroconf_order_and_flush_bits() {
    let svc = service();
    let mut m = Message::default();
    svc.lookup(&mut m, TTL, true);
    let kinds: Vec<(u16, u32)> = m.answers.iter().map(|r| (r.class, r.ttl)).collect();
    assert_eq!(
        kinds,
        vec![
            (CLASS_IN | CLASS_FLUSH, TTL),
            (CLASS_IN | CLASS_FLUSH, TTL),
            (CLASS_IN, TTL),
            (CLASS_IN, TTL),
            (CLASS_IN, TTL),
            (CLASS_IN | CLASS_FLUSH, 120),
            (CLASS_IN | CLASS_FLUSH, 120),
        ]
    );
    let mut bye = Message::default();
    svc.lookup(&mut bye, 0, true);
    assert!(bye.answers.iter().all(|r| r.ttl == 0));
}

#[test]
fn collector_stops_after_256_entries_and_merges_duplicates() {
    let mut c = Collector::default();
    let e = Entry {
        instance: "a".into(),
        service: "_ai-gateway._tcp".into(),
        domain: "local.".into(),
        port: 1,
        ipv4: vec!["192.0.2.1".parse().unwrap()],
        text: vec!["product=x".into()],
        ..Default::default()
    };
    let mut second = e.clone();
    second.ipv4 = vec!["192.0.2.2".parse().unwrap()];
    assert!(!c.add(&e));
    assert!(!c.add(&second));
    assert_eq!(c.discovered.len(), 1);
    assert_eq!(c.discovered[0].ipv4.len(), 2);
    let stops: Vec<bool> = (2..256).map(|_| c.add(&e)).collect();
    assert_eq!(stops.iter().filter(|s| **s).count(), 1);
    assert!(stops[253]);
}
