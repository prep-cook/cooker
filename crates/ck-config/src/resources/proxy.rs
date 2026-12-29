//! Proxy passwords on ordinary reads and on writes that keep a password.
use super::SECRET;
use crate::parse_proxy_url;

pub const REENTER_PASSWORD: &str = "no matching stored proxy password; enter the proxy password again";

/// Preserve the written address, including explicit default ports and percent escapes.
pub fn masked_proxy(text: &str) -> String {
    let url = match parse_proxy_url(text) {
        Ok(None) => return text.into(),
        Ok(Some(url)) if url.query().is_none() && url.fragment().is_none() => url,
        _ => return SECRET.into(),
    };
    if url.password().is_none() {
        return text.into();
    }
    let (scheme, rest) = text.split_once("://").expect("parsed proxy has an authority");
    let Some((_, address)) = rest.rsplit_once('@') else {
        return SECRET.into();
    };
    format!("{scheme}://{}:{SECRET}@{address}", url.username())
}

fn is_mask(password: &str) -> bool {
    password == SECRET
        || password.contains('%') && crate::go_url::unescape_bytes(password).as_deref() == Some(SECRET.as_bytes())
}

pub(super) fn masked_password(text: &str) -> bool {
    url::Url::parse(text.trim()).is_ok_and(|url| url.password().is_some_and(is_mask))
}

/// Never copy a password into an unchecked authority. A normal round trip keeps the
/// original spelling because it also contributes to the credential's identity.
pub fn resolve_proxy_password(text: &str, stored: Option<&str>) -> Result<Option<String>, &'static str> {
    if !masked_password(text) {
        return Ok(None);
    }
    let parse = |s| {
        parse_proxy_url(s)
            .ok()
            .flatten()
            .filter(|url| url.query().is_none() && url.fragment().is_none())
            .ok_or(REENTER_PASSWORD)
    };
    let stored = stored.ok_or(REENTER_PASSWORD)?;
    let old = parse(stored)?;
    let mut new = parse(text)?;
    if new.scheme() != old.scheme()
        || new.username() != old.username()
        || new.host() != old.host()
        || new.port() != old.port()
        || old.password().is_none_or(is_mask)
    {
        return Err(REENTER_PASSWORD);
    }
    if new.path() == old.path() {
        return Ok(Some(stored.into()));
    }
    new.set_password(old.password()).map_err(|_| REENTER_PASSWORD)?;
    Ok(Some(new.into()))
}
