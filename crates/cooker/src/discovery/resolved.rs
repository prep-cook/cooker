use std::collections::BTreeMap;
use std::net::IpAddr;

use serde_json::{Value, json};

use super::{
    MAX_BROWSE_TXT_BYTES, MAX_BROWSE_TXT_RECORDS, MAX_DISCOVERED_ADDRESSES, MAX_METADATA_ITEM_BYTES,
    MAX_METADATA_ITEMS, MAX_TXT_RECORD_BYTES, go_trim, parse_txt_records,
};

/// Go `DiscoveredService`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveredService {
    pub instance_name: String,
    pub service_type: String,
    pub domain: String,
    pub host: String,
    pub port: u16,
    pub ipv4: Vec<IpAddr>,
    pub ipv6: Vec<IpAddr>,
    pub protocols: Vec<String>,
    pub features: Vec<String>,
    pub product: String,
    pub auth_required: bool,
    pub auth_methods: Vec<String>,
    pub endpoints: BTreeMap<String, String>,
    pub node_role: String,
    pub version: String,
    pub raw_txt: BTreeMap<String, String>,
}

impl DiscoveredService {
    /// Go's JSON shape: struct order, `omitempty` where Go has it.
    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("instance_name".into(), json!(self.instance_name));
        m.insert("service_type".into(), json!(self.service_type));
        m.insert("domain".into(), json!(self.domain));
        m.insert("host".into(), json!(self.host));
        m.insert("port".into(), json!(self.port));
        let ips = |v: &[IpAddr]| Value::from(v.iter().map(|ip| ip.to_string()).collect::<Vec<_>>());
        m.insert("ipv4".into(), ips(&self.ipv4));
        m.insert("ipv6".into(), ips(&self.ipv6));
        let mut opt = |k: &str, v: Value, keep: bool| {
            if keep {
                m.insert(k.into(), v);
            }
        };
        opt("protocols", json!(self.protocols), !self.protocols.is_empty());
        opt("features", json!(self.features), !self.features.is_empty());
        opt("product", json!(self.product), !self.product.is_empty());
        opt("auth_required", json!(self.auth_required), true);
        opt("auth_methods", json!(self.auth_methods), !self.auth_methods.is_empty());
        opt("endpoints", json!(self.endpoints), !self.endpoints.is_empty());
        opt("node_role", json!(self.node_role), !self.node_role.is_empty());
        opt("version", json!(self.version), !self.version.is_empty());
        opt("raw_txt", json!(self.raw_txt), !self.raw_txt.is_empty());
        Value::Object(m)
    }
}

/// One resolved zeroconf `ServiceEntry`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub instance: String,
    pub service: String,
    pub domain: String,
    pub host: String,
    pub port: i64,
    pub ipv4: Vec<IpAddr>,
    pub ipv6: Vec<IpAddr>,
    pub text: Vec<String>,
    /// A zero-length A/AAAA matched this host: zeroconf appends a nil IP, which counts
    /// as "resolved" for emission but is dropped by `filterUsableIPs`.
    pub nil_addr: bool,
}

/// Go `browseEntryWithinLimits`.
pub fn entry_within_limits(e: &Entry) -> bool {
    if e.text.len() > MAX_BROWSE_TXT_RECORDS {
        return false;
    }
    let mut total = 0;
    for record in &e.text {
        if record.len() > MAX_TXT_RECORD_BYTES {
            return false;
        }
        total += record.len() + 1;
        if total > MAX_BROWSE_TXT_BYTES {
            return false;
        }
    }
    true
}

fn usable_ips(ips: &[IpAddr]) -> Vec<IpAddr> {
    ips.iter()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .take(MAX_DISCOVERED_ADDRESSES)
        .copied()
        .collect()
}

/// Go `appendUniqueStrings`.
fn append_unique(dst: &mut Vec<String>, src: &[String]) {
    for value in src {
        let value = go_trim(value);
        if value.is_empty()
            || value.len() > MAX_METADATA_ITEM_BYTES
            || dst.len() >= MAX_METADATA_ITEMS
            || dst.iter().any(|d| d == value)
        {
            continue;
        }
        dst.push(value.to_owned());
    }
}

fn append_unique_ips(dst: &mut Vec<IpAddr>, src: &[IpAddr]) {
    for ip in src {
        if dst.len() < MAX_DISCOVERED_ADDRESSES && !dst.contains(ip) {
            dst.push(*ip);
        }
    }
}

/// Go `parseTXTList`.
pub fn parse_txt_list(mut value: &str) -> Vec<String> {
    let mut out = Vec::new();
    while !value.is_empty() && out.len() < MAX_METADATA_ITEMS {
        let item;
        (item, value) = value.split_once(',').unwrap_or((value, ""));
        let item = go_trim(item);
        if !item.is_empty() && item.len() <= MAX_METADATA_ITEM_BYTES {
            append_unique(&mut out, &[item.to_owned()]);
        }
    }
    out
}

/// Go `sanitizeEndpointPath`.
pub fn sanitize_endpoint_path(p: &str) -> String {
    let p = go_trim(p);
    let bad = !p.starts_with('/')
        || p.starts_with("//")
        || p.contains('\\')
        || p.contains("://")
        || p.contains("..")
        || p.chars().any(|c| c < ' ' || c == '\x7f');
    if bad { String::new() } else { p.to_owned() }
}

/// Go `entryToDiscovered`.
pub fn entry_to_discovered(e: &Entry) -> DiscoveredService {
    let parsed = parse_txt_records(&e.text);
    let get = |k: &str| parsed.get(k).cloned().unwrap_or_default();
    let mut svc = DiscoveredService {
        instance_name: e.instance.clone(),
        service_type: e.service.clone(),
        domain: e.domain.clone(),
        host: e.host.clone(),
        port: u16::try_from(e.port).ok().filter(|p| *p >= 1).unwrap_or(0),
        ipv4: usable_ips(&e.ipv4),
        ipv6: usable_ips(&e.ipv6),
        product: get("product"),
        version: get("version"),
        node_role: get("node_role"),
        auth_required: parsed.get("auth_required").is_some_and(|v| v == "true"),
        auth_methods: parse_txt_list(&get("auth_methods")),
        protocols: parse_txt_list(&get("protocols")),
        features: parse_txt_list(&get("features")),
        ..Default::default()
    };
    for (key, txt) in [
        ("openai", "api_openai"),
        ("anthropic", "api_anthropic"),
        ("gemini", "api_gemini"),
    ] {
        if let Some(path) = parsed
            .get(txt)
            .map(|v| sanitize_endpoint_path(v))
            .filter(|p| !p.is_empty())
        {
            svc.endpoints.insert(key.into(), path);
        }
    }
    svc.raw_txt = parsed;
    svc
}

/// Go `mergeDiscoveredService`.
pub fn merge_discovered(dst: &mut DiscoveredService, src: &DiscoveredService) {
    let take = |d: &mut String, s: &String| {
        if !s.is_empty() {
            d.clone_from(s);
        }
    };
    take(&mut dst.host, &src.host);
    if src.port != 0 {
        dst.port = src.port;
    }
    append_unique_ips(&mut dst.ipv4, &src.ipv4);
    append_unique_ips(&mut dst.ipv6, &src.ipv6);
    take(&mut dst.product, &src.product);
    take(&mut dst.version, &src.version);
    take(&mut dst.node_role, &src.node_role);
    let mut total: usize = dst.raw_txt.iter().map(|(k, v)| k.len() + v.len() + 1).sum();
    for (key, value) in &src.raw_txt {
        if key.is_empty() {
            continue;
        }
        let replaced = match dst.raw_txt.get(key) {
            Some(old) => key.len() + old.len() + 1,
            None if dst.raw_txt.len() >= MAX_BROWSE_TXT_RECORDS => continue,
            None => 0,
        };
        let next = total - replaced + key.len() + value.len() + 1;
        if next > MAX_BROWSE_TXT_BYTES {
            continue;
        }
        dst.raw_txt.insert(key.clone(), value.clone());
        total = next;
    }
    if let Some(v) = dst.raw_txt.get("auth_required") {
        dst.auth_required = go_trim(v).eq_ignore_ascii_case("true");
    }
    append_unique(&mut dst.auth_methods, &src.auth_methods);
    append_unique(&mut dst.protocols, &src.protocols);
    append_unique(&mut dst.features, &src.features);
    for (k, v) in &src.endpoints {
        dst.endpoints.insert(k.clone(), v.clone());
    }
}
