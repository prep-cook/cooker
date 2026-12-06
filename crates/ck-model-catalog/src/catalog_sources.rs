// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/model_updater.rs
//! Read and apply the three model catalogs using the existing provider stores.

use std::time::Duration;

use ck_provider::proxy::{self, GoHeaders};
use ck_provider::registry::{self, codex_client_models, devin};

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
            Self::Codex => codex_client_models::validate(data),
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
    let mut url = ck_config::go_url::Escaped::parse(source).ok_or(ReadError::Rewritten)?;
    // http.NewRequest drops an empty port on the first hop.
    url.remove_empty_port();
    proxy::go_target(&url).ok_or(ReadError::Rewritten)?;
    let client = proxy::default_client();
    let mut headers = GoHeaders::new();
    headers.exact_target();
    // The deadline covers redirects, headers and body, not just opening the request.
    let response = proxy::request(&client, wreq::Method::GET, source, headers, None, Some(FETCH_TIMEOUT))
        .await
        .map_err(|_| ReadError::Request)?;
    if response.status != 200 {
        return Err(ReadError::Status(response.status));
    }
    proxy::read_all(response.body, MAX_SIZE + 1, false)
        .await
        .map(|data| data.to_vec())
        .map_err(|_| ReadError::Body)
}
