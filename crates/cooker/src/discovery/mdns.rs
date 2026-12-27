//! mDNS on UDP 5353, following libp2p/zeroconf v2.2.0 (Go's dependency): the browse
//! client loop and the `RegisterProxy` responder with its probe, announcement, answer
//! and goodbye packets.
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep_until};

use super::dns::{CLASS_IN, FLAGS_RESPONSE, Message, Question, RData, Record, TYPE_A, TYPE_AAAA, TYPE_PTR, TYPE_SRV};
mod multicast;
mod service;

use multicast::{join_v4, join_v6, multicast, recv};
use service::{Multicasts, Service, TTL};

use super::iface::Iface;
use super::{DiscoveredService, Entry, PRODUCT, ServiceSpec, entry_to_discovered, entry_within_limits};

const MAX_DISCOVERED_SERVICES: usize = 256;
const MAX_BROWSE_ENTRIES: usize = 256;

fn trim_dot(s: &str) -> &str {
    s.trim_matches('.')
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    u64::from_le_bytes(b)
}

/// An IP from an A/AAAA record; IPv4-mapped IPv6 behaves (and prints) as IPv4, like Go.
fn ip(data: &RData) -> Option<IpAddr> {
    match data {
        RData::A(a) => Some(IpAddr::V4(*a)),
        RData::Aaaa(a) => Some(IpAddr::V6(*a).to_canonical()),
        _ => None,
    }
}

/// zeroconf's browse client state.
struct Browser {
    service: String,
    domain: String,
    service_name: String,
    /// Emitted entries and their expiry (zeroconf `sentEntries`).
    sent: HashMap<String, std::time::Instant>,
}

/// zeroconf `cleanupFreq`.
const CLEANUP: Duration = Duration::from_secs(10);

impl Browser {
    /// zeroconf's cleanup tick: forget expired entries so they can be emitted again.
    fn sweep(&mut self, now: std::time::Instant) {
        self.sent.retain(|_, expiry| now <= *expiry);
    }
}

impl Browser {
    /// zeroconf `mainloop` for one message: entries assembled from this message only,
    /// emitted once each, and only with at least one address.
    fn handle(&mut self, msg: &Message) -> Vec<Entry> {
        type Slot = (Entry, std::time::Instant);
        let now = std::time::Instant::now();
        let mut order: Vec<String> = Vec::new();
        let mut entries: HashMap<String, Slot> = HashMap::new();
        let records: Vec<&Record> = msg
            .answers
            .iter()
            .chain(&msg.authority)
            .chain(&msg.additional)
            .collect();
        let (service, domain) = (&self.service, &self.domain);
        let slot = |entries: &'_ mut HashMap<String, Slot>, order: &mut Vec<String>, key: &str, instance: String| {
            if !entries.contains_key(key) {
                order.push(key.to_owned());
                let entry = Entry {
                    instance: trim_dot(&instance).to_owned(),
                    service: service.clone(),
                    domain: domain.clone(),
                    ..Default::default()
                };
                entries.insert(key.to_owned(), (entry, now));
            }
        };
        for rr in &records {
            let expiry = now + Duration::from_secs(rr.ttl.into());
            // miekg's zero-value records for empty RDATA.
            let empty_srv = RData::Srv {
                priority: 0,
                weight: 0,
                port: 0,
                target: String::new(),
            };
            let data = match &rr.data {
                RData::Empty(TYPE_PTR) => &RData::Ptr(String::new()),
                RData::Empty(TYPE_SRV) => &empty_srv,
                data => data,
            };
            let key = match data {
                RData::Ptr(ptr) if rr.name == self.service_name => {
                    slot(&mut entries, &mut order, ptr, ptr.replace(&rr.name, ""));
                    ptr
                }
                RData::Srv { .. } | RData::Txt(_) if rr.name.ends_with(&self.service_name) => {
                    slot(
                        &mut entries,
                        &mut order,
                        &rr.name,
                        rr.name.replacen(&self.service_name, "", 1),
                    );
                    &rr.name
                }
                _ => continue,
            };
            let e = entries.get_mut(key).expect("slot inserted");
            match data {
                RData::Srv { port, target, .. } => {
                    e.0.host.clone_from(target);
                    e.0.port = (*port).into();
                }
                RData::Txt(text) => e.0.text.clone_from(text),
                _ => {}
            }
            e.1 = expiry;
        }
        for rr in &records {
            if let RData::Empty(TYPE_A | TYPE_AAAA) = rr.data {
                for (e, _) in entries.values_mut() {
                    e.nil_addr |= e.host == rr.name;
                }
                continue;
            }
            let Some(addr) = ip(&rr.data) else { continue };
            for (e, _) in entries.values_mut() {
                if e.host == rr.name {
                    match rr.data {
                        RData::A(_) => e.ipv4.push(addr),
                        _ => e.ipv6.push(addr),
                    }
                }
            }
        }
        let mut out = Vec::new();
        for key in order {
            let (e, expiry) = entries.remove(&key).expect("ordered key");
            if expiry <= now {
                self.sent.remove(&key);
                continue;
            }
            if self.sent.contains_key(&key) || (e.ipv4.is_empty() && e.ipv6.is_empty() && !e.nil_addr) {
                continue;
            }
            self.sent.insert(key, expiry);
            out.push(e);
        }
        out
    }
}

/// Go `ZeroconfBrowser.Browse`'s collector: bounded, deduplicated by name/type/domain.
#[derive(Default)]
struct Collector {
    discovered: Vec<DiscoveredService>,
    seen: HashMap<(String, String, String), usize>,
    entries: usize,
}

impl Collector {
    /// Returns true once the entry budget is spent (Go cancels the browse then).
    fn add(&mut self, e: &Entry) -> bool {
        if self.entries >= MAX_BROWSE_ENTRIES {
            return true;
        }
        self.entries += 1;
        if entry_within_limits(e) {
            let svc = entry_to_discovered(e);
            if svc.port != 0 && !(svc.ipv4.is_empty() && svc.ipv6.is_empty()) {
                let key = (svc.instance_name.clone(), svc.service_type.clone(), svc.domain.clone());
                if let Some(&i) = self.seen.get(&key) {
                    super::merge_discovered(&mut self.discovered[i], &svc);
                } else if self.discovered.len() < MAX_DISCOVERED_SERVICES {
                    self.seen.insert(key, self.discovered.len());
                    self.discovered.push(svc);
                }
            }
        }
        self.entries == MAX_BROWSE_ENTRIES
    }
}

/// Go `BrowseWithFallbackServiceType` over zeroconf `Browse`: queries at once, again
/// after 1 s, after another 4 s and then with zeroconf's jittered backoff, until `timeout`.
/// The second query reaches a responder that answered someone else just before the first and
/// so sends the group nothing for a second (RFC 6762 section 6). CPA instances
/// come first. Errors carry Go's `discovery: browse query failed:` prefix.
pub async fn browse(service_type: &str, ifaces: &[Iface], timeout: Duration) -> Result<Vec<DiscoveredService>, String> {
    let fail = |e: String| format!("discovery: browse query failed: {e}");
    let service_type = if service_type.trim().is_empty() {
        super::DEFAULT_SERVICE_TYPE
    } else {
        service_type
    };
    let mut parts = service_type.split(',');
    let service = parts.next().unwrap_or_default().to_owned();
    let service_name = format!("{}.local.", trim_dot(&service));
    let query_name = parts
        .next()
        .map(|sub| format!("{}._sub.{service_name}", trim_dot(sub)))
        .unwrap_or_else(|| service_name.clone());
    let query = Message {
        questions: vec![Question {
            name: query_name,
            qtype: TYPE_PTR,
            qclass: CLASS_IN,
        }],
        ..Default::default()
    }
    .encode()
    .ok_or_else(|| fail("dns: bad domain name".into()))?;
    let v4 = join_v4(ifaces).map_err(fail)?;
    let v6 = join_v6(ifaces).map_err(fail)?;
    let browser = Browser {
        service,
        domain: super::DEFAULT_DOMAIN.into(),
        service_name,
        sent: HashMap::new(),
    };
    Ok(listen(browser, &query, Some(&v4), Some(&v6), ifaces, timeout).await)
}

/// [`browse`]'s client loop over sockets already joined on `ifaces`.
async fn listen(
    mut browser: Browser,
    query: &[u8],
    v4: Option<&UdpSocket>,
    v6: Option<&UdpSocket>,
    ifaces: &[Iface],
    timeout: Duration,
) -> Vec<DiscoveredService> {
    let mut collector = Collector::default();
    let start = Instant::now();
    let mut cleanup = tokio::time::interval_at(start + CLEANUP, CLEANUP);
    let deadline = start + timeout;
    let mut interval = Duration::ZERO;
    let mut next = start + Duration::from_secs(1);
    multicast(v4, v6, ifaces, query).await;
    let (mut buf4, mut buf6) = (vec![0u8; 65536], vec![0u8; 65536]);
    loop {
        let packet = tokio::select! {
            _ = sleep_until(deadline) => break,
            t = cleanup.tick() => {
                browser.sweep(t.into_std());
                continue;
            }
            _ = sleep_until(next) => {
                multicast(v4, v6, ifaces, query).await;
                let max = Duration::from_secs(60);
                if interval.is_zero() {
                    interval = Duration::from_secs(4);
                } else if interval != max {
                    let jitter = random_u64() % interval.as_nanos() as u64;
                    interval = (interval + Duration::from_nanos(jitter) + interval / 2).min(max);
                }
                next = Instant::now() + interval;
                continue;
            }
            r = recv(v4, &mut buf4, ifaces) => r.ok().map(|(n, _)| buf4[..n].to_vec()),
            r = recv(v6, &mut buf6, ifaces) => r.ok().map(|(n, _)| buf6[..n].to_vec()),
        };
        let Some(msg) = packet.as_deref().and_then(Message::decode) else {
            continue;
        };
        if browser.handle(&msg).iter().any(|e| collector.add(e)) {
            break;
        }
    }
    let (cpa, other): (Vec<_>, Vec<_>) = collector.discovered.into_iter().partition(|g| g.product == PRODUCT);
    cpa.into_iter().chain(other).collect()
}

/// A running advertisement; [`Responder::shutdown`] sends the goodbye.
pub struct Responder {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Responder {
    /// zeroconf `RegisterProxy` for `spec`, host name `host` (`.local.` is appended).
    pub fn register(spec: &ServiceSpec, host: &str) -> Result<Responder, String> {
        let domain = if spec.domain.is_empty() { "local" } else { &spec.domain };
        let service_type = if spec.service_type.is_empty() {
            super::DEFAULT_SERVICE_TYPE
        } else {
            &spec.service_type
        };
        let service_name = format!("{}.{}.", trim_dot(service_type), trim_dot(domain));
        let host = if trim_dot(host).ends_with(domain) {
            host.to_owned()
        } else {
            format!("{}.{}.", trim_dot(host), trim_dot(domain))
        };
        let service = Service {
            instance_name: format!("{}.{service_name}", trim_dot(&spec.instance_name)),
            type_name: format!("_services._dns-sd._udp.{}.", trim_dot(domain)),
            subtypes: spec
                .subtypes
                .iter()
                .map(|s| format!("{}._sub.{service_name}", trim_dot(s)))
                .collect(),
            service_name,
            host,
            port: spec.port,
            text: spec.text_records.clone(),
            ips: spec.advertised_ips.clone(),
        };
        let ifaces = spec.interfaces.clone();
        let v4 = join_v4(&ifaces).inspect_err(|e| tracing::debug!("[zeroconf] no suitable IPv4 interface: {e}"));
        let v6 = join_v6(&ifaces).inspect_err(|e| tracing::debug!("[zeroconf] no suitable IPv6 interface: {e}"));
        if v4.is_err() && v6.is_err() {
            return Err("no supported interface".into());
        }
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(serve(service, ifaces, v4.ok(), v6.ok(), stopped));
        Ok(Responder { stop, task })
    }

    /// zeroconf `Shutdown`: goodbye records (TTL 0) on every interface, then close.
    pub async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

async fn serve(
    service: Service,
    ifaces: Vec<Iface>,
    v4: Option<UdpSocket>,
    v6: Option<UdpSocket>,
    mut stopped: tokio::sync::oneshot::Receiver<()>,
) {
    let (v4, v6) = (v4.as_ref(), v6.as_ref());
    // zeroconf `probe`: three probes 250 ms apart after a 0-250 ms delay, then two
    // announcements one and two seconds apart. Conflicts are not resolved (as in Go).
    let start = Instant::now() + Duration::from_millis(random_u64() % 250);
    let mut schedule: Vec<(Instant, bool)> = (0..3u32)
        .map(|i| (start + Duration::from_millis(250) * i, false))
        .chain([
            (start + Duration::from_millis(750), true),
            (start + Duration::from_millis(1750), true),
        ])
        .collect();
    schedule.reverse();
    let probe = service.probe().encode();
    let (mut buf4, mut buf6) = (vec![0u8; 65536], vec![0u8; 65536]);
    let mut sent = Multicasts::default();
    loop {
        let next = schedule.last().map(|s| s.0);
        let (packet, from) = tokio::select! {
            _ = &mut stopped => break,
            _ = async { sleep_until(next.unwrap()).await }, if next.is_some() => {
                let (_, is_announcement) = schedule.pop().expect("scheduled");
                let packet = if is_announcement {
                    service.announcement(TTL, &mut sent, Instant::now()).encode()
                } else {
                    probe.clone()
                };
                if let Some(packet) = packet {
                    multicast(v4, v6, &ifaces, &packet).await;
                }
                continue;
            }
            r = recv(v4, &mut buf4, &ifaces) => match r {
                Ok((n, from)) => (buf4[..n].to_vec(), from),
                Err(_) => continue,
            },
            r = recv(v6, &mut buf6, &ifaces) => match r {
                Ok((n, from)) => (buf6[..n].to_vec(), from),
                Err(_) => continue,
            },
        };
        let Some(query) = Message::decode(&packet) else {
            continue;
        };
        // Probes are left alone, and a response's questions are ignored (section 6).
        if !query.authority.is_empty() || query.flags & FLAGS_RESPONSE != 0 {
            continue;
        }
        let answer = service.respond(&query, from.port(), &mut sent, Instant::now());
        let Some((packet, unicast)) = answer.and_then(|(resp, unicast)| Some((resp.encode()?, unicast))) else {
            continue;
        };
        let sock = if from.is_ipv4() { v4 } else { v6 };
        if !unicast {
            multicast(v4, v6, &ifaces, &packet).await;
        } else if let Some(sock) = sock {
            let _ = sock.send_to(&packet, from).await;
        }
    }
    if let Some(goodbye) = service.announcement(0, &mut sent, Instant::now()).encode() {
        multicast(v4, v6, &ifaces, &goodbye).await;
    }
}

#[cfg(test)]
mod tests;
