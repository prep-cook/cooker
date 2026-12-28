//! Fetch or read model catalogs under the same transport and size limits.

use std::time::{Duration, Instant};

use ck_config::go_url::Escaped;
use ck_provider::proxy::{self, GoHeaders, Upstream};
use ck_provider::registry::{self, codex_client_models, devin};

use crate::codex_catalog::check_template_sizes;
use crate::metadata::prices::LivePrices;

const MODELS_URLS: [&str; 2] = [
    "https://raw.githubusercontent.com/router-for-me/models/refs/heads/main/models.json",
    "https://models.router-for.me/models.json",
];
const CODEX_URLS: [&str; 2] = [
    "https://raw.githubusercontent.com/router-for-me/models/refs/heads/main/codex_client_models.json",
    "https://models.router-for.me/codex_client_models.json",
];
const DEVIN_URLS: [&str; 2] = [
    "https://raw.githubusercontent.com/router-for-me/models/refs/heads/main/devin_models.json",
    "https://models.router-for.me/devin_models.json",
];

pub const PRICES_URL: &str = "https://models.dev/api.json";

/// The largest accepted catalog body, including when its length is not known up front.
const MAX_SIZE: usize = 8 << 20;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests one catalog read may make, redirects included, as Go's client allows.
const MAX_HOPS: usize = 10;

/// The updater's internal embedded-catalog source. Configuration validation does not
/// accept this spelling; `--local-model` maps only empty configured sources to it.
pub const EMBED: &str = "embed";

/// The provider catalogs, in configuration order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Catalog {
    Models,
    Codex,
    Devin,
}

impl Catalog {
    pub const ALL: [Self; 3] = [Self::Models, Self::Codex, Self::Devin];

    fn defaults(self) -> &'static [&'static str] {
        match self {
            Self::Models => &MODELS_URLS,
            Self::Codex => &CODEX_URLS,
            Self::Devin => &DEVIN_URLS,
        }
    }

    fn validate(self, data: &[u8]) -> Result<(), String> {
        match self {
            Self::Models => registry::validate_catalog_json(&String::from_utf8_lossy(data)),
            Self::Codex => codex_client_models::validate(data).and_then(|()| check_template_sizes(data)),
            Self::Devin => devin::validate(data).map(drop),
        }
    }

    fn embedded(self) -> &'static [u8] {
        match self {
            Self::Models => registry::MODELS_JSON.as_bytes(),
            Self::Codex => codex_client_models::CLIENT_MODELS_JSON.as_bytes(),
            Self::Devin => devin::EMBEDDED,
        }
    }

    /// Finds the first valid candidate without publishing it, so the service can fence
    /// the result against source changes and shutdown. `EMBED` reads the catalog already
    /// compiled into this binary; it is never a default remote candidate.
    pub async fn fetch(self, source: &str) -> Option<Vec<u8>> {
        if source == EMBED {
            return Some(self.embedded().to_vec());
        }
        self.fetch_candidates(if source.is_empty() {
            self.defaults()
        } else {
            std::slice::from_ref(&source)
        })
        .await
    }

    pub async fn fetch_candidates(self, sources: &[&str]) -> Option<Vec<u8>> {
        for source in sources {
            match read_source(source)
                .await
                .and_then(|data| self.validate(&data).map(|()| data).map_err(|_| ReadError::Invalid))
            {
                Ok(data) => return Some(data),
                Err(reason) => tracing::debug!(?self, ?reason, "model catalog source failed"),
            }
        }
        None
    }

    /// Each store validates before swapping and retains its previous catalog on error.
    pub fn publish(self, data: &[u8]) -> Result<(), String> {
        match self {
            Self::Models => {
                let changed = registry::refresh_catalog(&String::from_utf8_lossy(data))?;
                if !changed.is_empty() {
                    tracing::info!(?changed, "model catalog updated");
                }
                Ok(())
            }
            Self::Codex => codex_client_models::load(data).map(drop),
            Self::Devin => devin::global().load(data, "catalog").map(drop),
        }
    }
}

/// Log categories only; paths, redirect targets, and error details can carry secrets.
#[derive(Debug, PartialEq, Eq)]
enum ReadError {
    File,
    Request,
    Rewritten,
    Redirect,
    Status(u16),
    Body,
    TooLarge,
    Invalid,
}

async fn read_source(source: &str) -> Result<Vec<u8>, ReadError> {
    let data = if ck_config::go_is_abs(source, cfg!(windows)) {
        read_local(source).await?
    } else {
        read_remote(source).await?
    };
    limited(data)
}

fn limited(data: Vec<u8>) -> Result<Vec<u8>, ReadError> {
    if data.len() > MAX_SIZE {
        return Err(ReadError::TooLarge);
    }
    Ok(data)
}

async fn read_local(source: &str) -> Result<Vec<u8>, ReadError> {
    let source = source.to_owned();
    tokio::task::spawn_blocking(move || read_file(&source))
        .await
        .map_err(|_| ReadError::File)?
}

pub enum PriceRefresh {
    NotModified,
    Updated { prices: LivePrices, etag: Option<String> },
}

/// The caller keeps the prior validator until a replacement is both valid and published.
pub async fn fetch_prices(source: &str, etag: Option<&str>, proxy_url: &str) -> Result<PriceRefresh, &'static str> {
    fetch_price_source(source, etag, proxy_url)
        .await
        .map_err(|reason| match reason {
            ReadError::Invalid => "price list is invalid or has no usable prices",
            ReadError::TooLarge => "price list exceeds the size limit",
            _ => "could not read the price list",
        })
}

async fn fetch_price_source(source: &str, etag: Option<&str>, proxy_url: &str) -> Result<PriceRefresh, ReadError> {
    let (data, etag) = if ck_config::go_is_abs(source, cfg!(windows)) {
        (limited(read_local(source).await?)?, None)
    } else {
        let client = match proxy::Proxy::parse(proxy_url) {
            proxy::Proxy::Inherit => proxy::default_client(),
            proxy::Proxy::Invalid => return Err(ReadError::Request),
            proxy => proxy::GoClients::new(proxy::Hooks::default())
                .try_get(&proxy)
                .ok_or(ReadError::Request)?,
        };
        let response = get(&client, source, etag, &[]).await?;
        if response.status == 304 && etag.is_some() {
            return Ok(PriceRefresh::NotModified);
        }
        let etag = response
            .headers
            .get("etag")
            .and_then(|tag| std::str::from_utf8(tag.as_bytes()).ok())
            .map(str::to_owned);
        (limited(read_body(response).await?)?, etag)
    };
    let prices = LivePrices::parse(&data).ok_or(ReadError::Invalid)?;
    Ok(PriceRefresh::Updated { prices, etag })
}

fn read_file(source: &str) -> Result<Vec<u8>, ReadError> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO with no writer must not strand a blocking worker at shutdown.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(source).map_err(|_| ReadError::File)?;
    if !file.metadata().map_err(|_| ReadError::File)?.is_file() {
        return Err(ReadError::File);
    }
    let mut data = Vec::new();
    file.take(MAX_SIZE as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| ReadError::File)?;
    Ok(data)
}

async fn read_remote(source: &str) -> Result<Vec<u8>, ReadError> {
    read_body(get(&proxy::default_client(), source, None, &MODELS_URLS).await?).await
}

async fn read_body(response: Upstream) -> Result<Vec<u8>, ReadError> {
    if response.status != 200 {
        return Err(ReadError::Status(response.status));
    }
    proxy::read_all(response.body, MAX_SIZE + 1, false)
        .await
        .map(|data| data.to_vec())
        .map_err(|_| ReadError::Body)
}

/// GETs `source`, following redirects only to an approved origin: the source's own or a
/// built-in catalog's. A catalog host could otherwise send the server anywhere it reaches.
async fn get(
    client: &wreq::Client,
    source: &str,
    etag: Option<&str>,
    redirects: &[&str],
) -> Result<Upstream, ReadError> {
    let mut url = Escaped::parse(source).ok_or(ReadError::Rewritten)?;
    // http.NewRequest drops an empty port on the first hop.
    url.remove_empty_port();
    let approved: Vec<_> = std::iter::once(source)
        .chain(redirects.iter().copied())
        .filter_map(|approved| origin(&Escaped::parse(approved)?))
        .collect();
    // One deadline for every hop.
    let deadline = Instant::now() + FETCH_TIMEOUT;
    let mut next = source.to_owned();
    for _ in 0..MAX_HOPS {
        proxy::go_target(&url).ok_or(ReadError::Rewritten)?;
        let mut headers = GoHeaders::new();
        headers.exact_target();
        if let Some(etag) = etag {
            headers.set("If-None-Match", etag);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let response = proxy::request_once(client, wreq::Method::GET, &next, headers, None, Some(left))
            .await
            .map_err(|_| ReadError::Request)?;
        if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let location = response
            .headers
            .get("location")
            .and_then(|value| std::str::from_utf8(value.as_bytes()).ok())
            .filter(|location| !location.is_empty());
        let Some(location) = location else {
            return Ok(response);
        };
        url = url.join(location).ok_or(ReadError::Request)?;
        let target = proxy::go_target(&url).ok_or(ReadError::Rewritten)?;
        if !origin(&url).is_some_and(|origin| approved.contains(&origin)) {
            return Err(ReadError::Redirect);
        }
        next = target.to_string();
    }
    Err(ReadError::Request)
}

/// Scheme, host and port of a URL the client sends as written.
fn origin(url: &Escaped) -> Option<(String, String, u16)> {
    let target = proxy::go_target(url)?;
    let scheme = target.scheme_str()?.to_ascii_lowercase();
    let port = target.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, target.host()?.to_ascii_lowercase(), port))
}

#[cfg(test)]
#[path = "catalog_sources_tests.rs"]
mod tests;
