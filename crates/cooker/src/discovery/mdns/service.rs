//! The records the responder serves and the one packet a query gets back.
use std::net::IpAddr;
use std::time::Duration;

use tokio::time::Instant;

use super::super::dns::{
    CLASS_FLUSH, CLASS_IN, FLAGS_AUTHORITATIVE_RESPONSE, FLAGS_RESPONSE, Message, Question, RData, Record, TYPE_PTR,
};
use super::multicast::PORT;

pub(super) const TTL: u32 = 3200;
/// The highest TTL a plain DNS resolver is given (RFC 6762 section 6.7).
const LEGACY_TTL: u32 = 10;
/// A record is multicast at most once in this time (RFC 6762 section 6).
const MULTICAST_GAP: Duration = Duration::from_secs(1);
/// A packet with more questions than this is not answered, which bounds the work one
/// packet can cause.
const MAX_QUESTIONS: usize = 32;

// The record sets a question can ask for. `LOOKUP` holds the records of the other two.
const ENUMERATE: usize = 0;
const BROWSE: usize = 1;
const LOOKUP: usize = 2;

/// When each record was last multicast.
#[derive(Default)]
pub(super) struct Multicasts(Vec<(Record, Instant)>);

/// The class and TTL do not make it another record.
fn same(a: &Record, b: &Record) -> bool {
    a.name == b.name && a.data == b.data
}

impl Multicasts {
    fn recent(&self, record: &Record, now: Instant) -> bool {
        self.0
            .iter()
            .any(|(sent, at)| same(sent, record) && now.duration_since(*at) < MULTICAST_GAP)
    }

    fn enter(&mut self, packet: &Message, now: Instant) {
        for record in packet.answers.iter().chain(&packet.additional) {
            self.0.retain(|(sent, _)| !same(sent, record));
            self.0.push((record.clone(), now));
        }
    }
}

/// The names and records zeroconf's `RegisterProxy` serves.
#[derive(Clone)]
pub(super) struct Service {
    pub(super) service_name: String,
    pub(super) instance_name: String,
    pub(super) type_name: String,
    pub(super) subtypes: Vec<String>,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) text: Vec<String>,
    pub(super) ips: Vec<IpAddr>,
}

impl Service {
    pub(super) fn ptr(&self, name: &str, target: &str, ttl: u32) -> Record {
        Record {
            name: name.into(),
            class: CLASS_IN,
            ttl,
            data: RData::Ptr(target.into()),
        }
    }

    fn srv(&self, ttl: u32, class: u16) -> Record {
        Record {
            name: self.instance_name.clone(),
            class,
            ttl,
            data: RData::Srv {
                priority: 0,
                weight: 0,
                port: self.port,
                target: self.host.clone(),
            },
        }
    }

    fn txt(&self, ttl: u32, class: u16) -> Record {
        Record {
            name: self.instance_name.clone(),
            class,
            ttl,
            data: RData::Txt(self.text.clone()),
        }
    }

    /// zeroconf `appendAddrs`: A/AAAA records live 120 s (0 for goodbyes).
    fn addrs(&self, ttl: u32, flush: bool) -> impl Iterator<Item = Record> + '_ {
        let ttl = if ttl > 0 { 120 } else { 0 };
        let class = if flush { CLASS_IN | CLASS_FLUSH } else { CLASS_IN };
        let v4 = self.ips.iter().filter(|i| i.is_ipv4());
        let v6 = self.ips.iter().filter(|i| i.is_ipv6());
        v4.chain(v6).map(move |ip| Record {
            name: self.host.clone(),
            class,
            ttl,
            data: match ip {
                IpAddr::V4(a) => RData::A(*a),
                IpAddr::V6(a) => RData::Aaaa(*a),
            },
        })
    }

    /// zeroconf `probe`: asks for our own instance name and states what we claim.
    pub(super) fn probe(&self) -> Message {
        Message {
            questions: vec![Question {
                name: self.instance_name.clone(),
                qtype: TYPE_PTR,
                qclass: CLASS_IN,
            }],
            authority: vec![self.srv(TTL, CLASS_IN), self.txt(TTL, CLASS_IN)],
            ..Default::default()
        }
    }

    /// zeroconf `composeBrowsingAnswers`.
    pub(super) fn browsing(&self, resp: &mut Message) {
        resp.answers
            .push(self.ptr(&self.service_name, &self.instance_name, TTL));
        resp.additional.push(self.srv(TTL, CLASS_IN));
        resp.additional.push(self.txt(TTL, CLASS_IN));
        resp.additional.extend(self.addrs(TTL, false));
    }

    /// zeroconf `composeLookupAnswers`.
    pub(super) fn lookup(&self, resp: &mut Message, ttl: u32, flush: bool) {
        resp.answers.push(self.srv(ttl, CLASS_IN | CLASS_FLUSH));
        resp.answers.push(self.txt(ttl, CLASS_IN | CLASS_FLUSH));
        resp.answers
            .push(self.ptr(&self.service_name, &self.instance_name, ttl));
        resp.answers.push(self.ptr(&self.type_name, &self.service_name, ttl));
        for sub in &self.subtypes {
            resp.answers.push(self.ptr(sub, &self.instance_name, ttl));
        }
        resp.answers.extend(self.addrs(ttl, flush));
    }

    /// zeroconf's unsolicited announcement, or with a TTL of 0 its goodbye. It is
    /// entered in `sent`, so a query right after it does not repeat its records.
    pub(super) fn announcement(&self, ttl: u32, sent: &mut Multicasts, now: Instant) -> Message {
        let mut m = Message {
            flags: FLAGS_RESPONSE,
            ..Default::default()
        };
        self.lookup(&mut m, ttl, true);
        sent.enter(&m, now);
        m
    }

    /// The record set `name` asks for. Subtype queries are answered with the browsing
    /// set; zeroconf v2.2.0 builds the subtype name twice
    /// (`_x._sub.<type>._sub.<type>`) and never matches them.
    fn asked(&self, name: &str) -> Option<usize> {
        if name == self.type_name {
            Some(ENUMERATE)
        } else if name == self.service_name || self.subtypes.iter().any(|s| s == name) {
            Some(BROWSE)
        } else {
            (name == self.instance_name).then_some(LOOKUP)
        }
    }

    /// Known-answer suppression: the sender holds the set's PTR with at least half of
    /// its TTL left.
    fn known(&self, set: usize, query: &Message) -> bool {
        let target = match set {
            ENUMERATE => &self.service_name,
            BROWSE => &self.instance_name,
            _ => return false,
        };
        query
            .answers
            .iter()
            .any(|k| matches!(&k.data, RData::Ptr(p) if p == target && k.ttl >= TTL / 2))
    }

    /// The one packet `query`, sent from `port`, gets, and whether it goes to the sender
    /// alone rather than to the group. All questions share it and each record set
    /// appears once, so a packet cannot multiply the answers. The group is not sent a
    /// record again within `MULTICAST_GAP`.
    pub(super) fn respond(
        &self,
        query: &Message,
        port: u16,
        sent: &mut Multicasts,
        now: Instant,
    ) -> Option<(Message, bool)> {
        if query.questions.len() > MAX_QUESTIONS {
            return None;
        }
        // A sender on another port is a plain resolver (RFC 6762 section 6.7).
        let legacy = port != PORT;
        let mut wanted = [false; 3];
        let mut all_unicast = true;
        for q in &query.questions {
            let Some(set) = self.asked(&q.name) else { continue };
            if self.known(set, query) {
                continue;
            }
            all_unicast &= q.qclass & CLASS_FLUSH != 0;
            wanted[set] = true;
        }
        let unicast = legacy || all_unicast;
        let mut resp = Message {
            id: query.id,
            flags: FLAGS_AUTHORITATIVE_RESPONSE | (query.flags & 0x7810),
            ..Default::default()
        };
        if wanted[LOOKUP] {
            self.lookup(&mut resp, TTL, false);
        } else {
            if wanted[BROWSE] {
                self.browsing(&mut resp);
            }
            if wanted[ENUMERATE] {
                resp.answers.push(self.ptr(&self.type_name, &self.service_name, TTL));
            }
        }
        if !unicast {
            resp.answers.retain(|r| !sent.recent(r, now));
            resp.additional.retain(|r| !sent.recent(r, now));
        }
        if resp.answers.is_empty() {
            return None;
        }
        if !unicast {
            sent.enter(&resp, now);
        }
        if legacy {
            // A conventional DNS answer: the question section repeated, short TTLs, no flush bit.
            resp.questions = query.questions.clone();
            for r in resp.answers.iter_mut().chain(&mut resp.additional) {
                r.ttl = r.ttl.min(LEGACY_TTL);
                r.class &= !CLASS_FLUSH;
            }
        }
        Some((resp, unicast))
    }
}
