//! Read and apply the three model catalogs using the existing provider stores.

use std::time::{Duration, Instant};

use ck_config::go_url::Escaped;
use ck_provider::proxy::{self, GoHeaders, Upstream};
use ck_provider::registry::{self, codex_client_models, devin};

use crate::codex_catalog::check_template_sizes;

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

/// Go `maxCodexClientModelsSize`, also used for the other catalog reads.
const MAX_SIZE: usize = 8 << 20;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests one catalog read may make, redirects included, as Go's client allows.
const MAX_HOPS: usize = 10;

/// The updater's internal embedded-catalog source. Configuration validation does not
/// accept this spelling; `--local-model` maps only empty configured sources to it.
pub const EMBED: &str = "embed";

/// The order of the three sources returned by `Config::catalog_sources`.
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
        let source = source.to_owned();
        tokio::task::spawn_blocking(move || read_file(&source))
            .await
            .map_err(|_| ReadError::File)??
    } else {
        read_remote(source).await?
    };
    if data.len() > MAX_SIZE {
        return Err(ReadError::TooLarge);
    }
    Ok(data)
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
    let response = get(source).await?;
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
async fn get(source: &str) -> Result<Upstream, ReadError> {
    let mut url = Escaped::parse(source).ok_or(ReadError::Rewritten)?;
    // http.NewRequest drops an empty port on the first hop.
    url.remove_empty_port();
    let approved: Vec<_> = std::iter::once(source)
        .chain(MODELS_URLS)
        .filter_map(|approved| origin(&Escaped::parse(approved)?))
        .collect();
    let client = proxy::default_client();
    // One deadline for every hop.
    let deadline = Instant::now() + FETCH_TIMEOUT;
    let mut next = source.to_owned();
    for _ in 0..MAX_HOPS {
        proxy::go_target(&url).ok_or(ReadError::Rewritten)?;
        let mut headers = GoHeaders::new();
        headers.exact_target();
        let left = deadline.saturating_duration_since(Instant::now());
        let response = proxy::request_once(&client, wreq::Method::GET, &next, headers, None, Some(left))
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
