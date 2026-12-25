//! The request query, read as Go reads it.

/// `url.ParseQuery` pairs in order: names and values decoded, malformed pairs skipped.
pub(in crate::management::api) struct Query(Vec<(String, String)>);

impl Query {
    pub(in crate::management::api) fn parse(raw: Option<String>) -> Self {
        let raw = raw.unwrap_or_default();
        let decode = |s: &str| -> Option<String> {
            let bytes = s.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'%' => {
                        let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
                        out.push(u8::from_str_radix(hex, 16).ok()?);
                        i += 3;
                    }
                    b'+' => {
                        out.push(b' ');
                        i += 1;
                    }
                    b => {
                        out.push(b);
                        i += 1;
                    }
                }
            }
            Some(String::from_utf8_lossy(&out).into_owned())
        };
        Self(
            raw.split('&')
                .filter(|p| !p.is_empty() && !p.contains(';'))
                .filter_map(|pair| {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    Some((decode(k)?, decode(v)?))
                })
                .collect(),
        )
    }

    pub(in crate::management::api) fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// gin `c.Query`: the first value, or empty.
    pub(in crate::management::api) fn first(&self, key: &str) -> &str {
        self.get(key).unwrap_or_default()
    }

    pub(in crate::management::api) fn all(&self, key: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}
