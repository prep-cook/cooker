use std::net::{SocketAddr, SocketAddrV6};

use super::super::dns::{CLASS_FLUSH, FLAGS_AUTHORITATIVE_RESPONSE};
use super::super::iface::{interfaces, on_link};
use super::multicast::PORT;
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

/// The answer to `query` sent from the mDNS port with nothing multicast before.
fn ask(svc: &Service, query: &Message) -> Option<Message> {
    let answer = svc.respond(query, PORT, &mut Multicasts::default(), Instant::now());
    answer.map(|(resp, _)| resp)
}

fn lan(addr: &str, mask: &str) -> Iface {
    let addr: IpAddr = addr.parse().unwrap();
    Iface {
        index: 2,
        name: "eth0".into(),
        up: true,
        loopback: false,
        point_to_point: false,
        multicast: true,
        addrs: vec![addr],
        nets: vec![(addr, mask.parse().unwrap())],
    }
}

fn browser() -> Browser {
    Browser {
        service: "_ai-gateway._tcp".into(),
        domain: "local.".into(),
        service_name: "_ai-gateway._tcp.local.".into(),
        sent: HashMap::new(),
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
    let resp = ask(&svc, &query).unwrap();
    assert_eq!(resp.flags, FLAGS_AUTHORITATIVE_RESPONSE);
    let wire = resp.encode().unwrap();
    let mut browser = browser();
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
    let mut browser = browser();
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
    let mut browser = browser();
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
    assert!(ask(&svc, &query).is_none());
    query.answers[0].ttl = TTL / 2 - 1;
    assert!(ask(&svc, &query).is_some());
    let other = question("_other._tcp.local.", CLASS_IN);
    assert!(ask(&svc, &other).is_none());
    // Go compares the unescaped instance name with the escaped presentation name
    // it decoded, so an instance with a space never matches; neither do we.
    let lookup = question("My\\ Box-8F3B._ai-gateway._tcp.local.", CLASS_IN);
    assert!(ask(&svc, &lookup).is_none());
    let sub = question("_responses._sub._ai-gateway._tcp.local.", CLASS_IN);
    assert_eq!(ask(&svc, &sub).unwrap().answers.len(), 1);
    let enumerate = question("_services._dns-sd._udp.local.", CLASS_IN);
    let resp = ask(&svc, &enumerate).unwrap();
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

#[test]
fn all_questions_share_one_answer_with_each_record_set_once() {
    let svc = service();
    let mut query = question(&svc.service_name, CLASS_IN);
    query.questions = vec![query.questions[0].clone(); 29];
    query
        .questions
        .extend(question("_responses._sub._ai-gateway._tcp.local.", CLASS_IN).questions);
    query.questions.extend(question(&svc.type_name, CLASS_IN).questions);
    let resp = ask(&svc, &query).unwrap();
    assert_eq!((resp.answers.len(), resp.additional.len()), (2, 4));
    // The lookup set holds the records of the other two.
    query.questions.extend(question(&svc.instance_name, CLASS_IN).questions);
    let resp = ask(&svc, &query).unwrap();
    assert_eq!((resp.answers.len(), resp.additional.len()), (7, 0));
    assert_eq!(query.questions.len(), 32);
    query.questions.push(query.questions[0].clone());
    assert!(ask(&svc, &query).is_none());
}

#[test]
fn the_answer_is_unicast_only_when_every_answered_question_asks_for_it() {
    let svc = service();
    let mut sent = Multicasts::default();
    let mut query = question(&svc.service_name, CLASS_IN | CLASS_FLUSH);
    query
        .questions
        .extend(question("_other._tcp.local.", CLASS_IN).questions);
    assert!(svc.respond(&query, PORT, &mut sent, Instant::now()).unwrap().1);
    query.questions.extend(question(&svc.type_name, CLASS_IN).questions);
    assert!(!svc.respond(&query, PORT, &mut sent, Instant::now()).unwrap().1);
}

#[test]
fn a_record_is_multicast_at_most_once_per_second() {
    let svc = service();
    let mut sent = Multicasts::default();
    let start = Instant::now();
    let mut send = |name: &str, qclass, after_ms| {
        let at = start + Duration::from_millis(after_ms);
        let answer = svc.respond(&question(name, qclass), PORT, &mut sent, at);
        answer.map(|(resp, _)| resp.answers.len())
    };
    let (browse, types, lookup) = (&svc.service_name, &svc.type_name, &svc.instance_name);
    assert_eq!(send(browse, CLASS_IN, 0), Some(1));
    assert_eq!(send(browse, CLASS_IN, 999), None);
    assert_eq!(send(lookup, CLASS_IN, 999), Some(2), "the two PTRs not sent yet");
    assert_eq!(send(types, CLASS_IN, 999), None, "the lookup answer sent it");
    assert_eq!(send(browse, CLASS_IN | CLASS_FLUSH, 999), Some(1), "unicast");
    assert_eq!(send(browse, CLASS_IN, 1000), Some(1));
    assert_eq!(send(lookup, CLASS_IN, 5000), Some(7));
    assert_eq!(send(browse, CLASS_IN, 5999), None);
    assert_eq!(send(types, CLASS_IN, 5999), None);
}

#[test]
fn only_records_that_went_out_are_held_back() {
    let svc = service();
    let mut sent = Multicasts::default();
    let start = Instant::now();
    let types = question(&svc.type_name, CLASS_IN);
    assert!(svc.respond(&types, PORT, &mut sent, start).is_some());
    let lookup = question(&svc.instance_name, CLASS_IN);
    let later = start + Duration::from_millis(500);
    let (resp, _) = svc.respond(&lookup, PORT, &mut sent, later).unwrap();
    assert_eq!(resp.answers.len(), 6);
    assert!(resp.answers.iter().all(|r| r.name != svc.type_name));
}

#[test]
fn an_announcement_counts_as_a_multicast() {
    let svc = service();
    let mut sent = Multicasts::default();
    let start = Instant::now();
    svc.announcement(TTL, &mut sent, start);
    let query = question(&svc.service_name, CLASS_IN);
    let soon = start + Duration::from_millis(999);
    assert!(svc.respond(&query, PORT, &mut sent, soon).is_none());
    let later = start + Duration::from_secs(1);
    assert!(svc.respond(&query, PORT, &mut sent, later).is_some());
}

#[test]
fn a_plain_resolver_gets_a_conventional_unicast_answer() {
    let svc = service();
    let mut query = question(&svc.instance_name, CLASS_IN);
    query.id = 7;
    let answer = svc.respond(&query, 40000, &mut Multicasts::default(), Instant::now());
    let (resp, unicast) = answer.unwrap();
    assert!(unicast);
    assert_eq!((resp.id, &resp.questions), (7, &query.questions));
    assert!(resp.answers.iter().all(|r| r.ttl <= 10 && r.class == CLASS_IN));
}

#[test]
fn only_sources_on_a_network_of_an_interface_are_on_link() {
    let ifaces = [
        lan("192.0.2.2", "255.255.255.0"),
        lan("2001:db8::2", "ffff:ffff:ffff:ffff::"),
    ];
    let near = |from: &str| on_link(&ifaces, from.parse().unwrap());
    assert!(near("192.0.2.200:5353") && near("[2001:db8::9]:5353"));
    assert!(!near("192.0.3.1:5353") && !near("198.51.100.7:5353") && !near("[2001:db8:0:1::9]:5353"));
    // A link-local source is on the link it arrived on, which its scope names.
    let local = |scope| SocketAddr::V6(SocketAddrV6::new("fe80::9".parse().unwrap(), PORT, 0, scope));
    assert!(on_link(&ifaces, local(2)));
    assert!(!on_link(&ifaces, local(3)));
}

#[test]
fn interface_netmasks_are_read_from_the_host() {
    let lo: Vec<Iface> = interfaces().unwrap().into_iter().filter(|i| i.loopback).collect();
    assert!(on_link(&lo, "127.1.2.3:5353".parse().unwrap()));
    assert!(!on_link(&lo, "192.0.2.1:5353".parse().unwrap()));
}

#[tokio::test]
async fn datagrams_from_other_networks_are_dropped() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = server.local_addr().unwrap();
    let mut buf = [0u8; 16];
    client.send_to(b"far", to).await.unwrap();
    let far = [lan("192.0.2.2", "255.255.255.0")];
    let wait = Duration::from_millis(100);
    let got = tokio::time::timeout(wait, recv(Some(&server), &mut buf, &far)).await;
    assert!(got.is_err());
    client.send_to(b"near", to).await.unwrap();
    let near = [lan("127.0.0.1", "255.0.0.0")];
    let (n, _) = recv(Some(&server), &mut buf, &near).await.unwrap();
    assert_eq!(&buf[..n], b"near");
}

#[tokio::test]
async fn browse_drops_datagrams_from_other_networks() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = server.local_addr().unwrap();
    for (from, instance) in [("127.0.0.2:0", "far"), ("127.0.0.1:0", "near")] {
        let mut svc = service();
        svc.instance_name = format!("{instance}.{}", svc.service_name);
        let mut response = Message {
            flags: FLAGS_RESPONSE,
            ..Default::default()
        };
        svc.lookup(&mut response, TTL, true);
        let peer = UdpSocket::bind(from).await.unwrap();
        peer.send_to(&response.encode().unwrap(), to).await.unwrap();
    }
    let mut iface = lan("127.0.0.1", "255.255.255.255");
    // Without an address to send from, the query is not multicast.
    iface.addrs.clear();
    let wait = Duration::from_millis(200);
    let found = listen(browser(), &[], Some(&server), None, &[iface], wait).await;
    let names: Vec<&str> = found.iter().map(|s| s.instance_name.as_str()).collect();
    assert_eq!(names, ["near"]);
}

#[tokio::test]
async fn one_query_packet_gets_one_reply_and_a_response_gets_none() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let to = server.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let ifaces = vec![lan("127.0.0.1", "255.0.0.0")];
    let task = tokio::spawn(serve(service(), ifaces, Some(server), None, stopped));
    let mut query = question("_ai-gateway._tcp.local.", CLASS_IN);
    query.questions = vec![query.questions[0].clone(); 32];
    let mut response = query.clone();
    (response.id, response.flags) = (1, FLAGS_RESPONSE);
    query.id = 2;
    client.send_to(&response.encode().unwrap(), to).await.unwrap();
    client.send_to(&query.encode().unwrap(), to).await.unwrap();
    let mut buf = [0u8; 4096];
    let first = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buf)).await;
    let (n, _) = first.unwrap().unwrap();
    assert_eq!(Message::decode(&buf[..n]).unwrap().id, 2);
    let second = tokio::time::timeout(Duration::from_millis(200), client.recv_from(&mut buf)).await;
    assert!(second.is_err());
    stop.send(()).unwrap();
    task.await.unwrap();
}
