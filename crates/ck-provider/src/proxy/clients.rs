//! The cached upstream clients.

use super::*;

/// Go standard-transport clients keyed by effective proxy, most recently used first.
pub struct GoClients {
    pub(super) hooks: Hooks,
    /// Injected default (tests point it at local mocks); used for Inherit.
    pub(super) default: Option<wreq::Client>,
    pub(super) cache: Mutex<Vec<(Proxy, wreq::Client)>>,
    /// The clients of [`Self::get_public`], built when a download first needs one.
    pub(super) public_cache: Mutex<Vec<(Proxy, wreq::Client)>>,
    /// Test-only, as [`Hooks`]: private addresses that stand for public ones.
    public: Vec<std::net::IpAddr>,
    /// Never offer HTTP/2 (Go transports with `ForceAttemptHTTP2` off and an empty
    /// `TLSNextProto`, as Antigravity's).
    http1: bool,
    /// Idle connections kept per host and how long (Go `MaxIdleConnsPerHost` and
    /// `IdleConnTimeout`); `None` keeps wreq's defaults.
    pub(super) pool: Option<(usize, Option<std::time::Duration>)>,
    /// The clients tell timed requests whether they dialled ([`watch_connections`]).
    pub(super) timed: bool,
}

impl GoClients {
    pub fn new(hooks: Hooks) -> Self {
        Self {
            hooks,
            default: None,
            cache: Mutex::default(),
            public_cache: Mutex::default(),
            public: Vec::new(),
            http1: false,
            pool: None,
            timed: false,
        }
    }

    /// Clients keeping at most `max_idle_per_host` idle connections per host (0 closes
    /// each connection after its response), each for at most `idle_timeout`. Additive
    /// (Antigravity's connection pool settings).
    pub fn pool(mut self, max_idle_per_host: usize, idle_timeout: Option<std::time::Duration>) -> Self {
        self.pool = Some((max_idle_per_host, idle_timeout));
        self
    }

    /// Clients that speak only HTTP/1.1. Additive (Antigravity).
    pub fn http1_only(mut self) -> Self {
        self.http1 = true;
        self
    }

    /// Every unproxied request uses `client` (local mock servers in tests).
    pub fn with_default(client: wreq::Client) -> Self {
        Self {
            default: Some(client),
            ..Self::new(Hooks::default())
        }
    }

    /// [`Self::download`] takes `address` for a public one, so that a local server can stand for
    /// a public host in tests.
    pub(crate) fn taking_for_public(mut self, address: std::net::IpAddr) -> Self {
        self.public.push(address);
        self
    }

    /// Clients for an executor that times its requests (`send_routed` with a usage
    /// sink): they report whether a request dialled its connection.
    pub fn timed(mut self) -> Self {
        self.timed = true;
        self
    }

    pub fn get(&self, proxy: &Proxy) -> wreq::Client {
        if let (Some(default), Proxy::Inherit) = (&self.default, proxy) {
            return default.clone();
        }
        if matches!(proxy, Proxy::Invalid) {
            tracing::warn!("unusable proxy configuration; the request is refused");
        }
        self.try_get(proxy).unwrap_or_else(|| {
            tracing::warn!(proxy = %logged(proxy), "proxy client failed; the request is refused");
            self.try_get(&Proxy::Invalid).expect("refusing HTTP client")
        })
    }

    /// The client for exactly `proxy`, or `None` when it cannot be built; never falls
    /// back to another transport (management `api-call` applies Go's own fallbacks).
    pub fn try_get(&self, proxy: &Proxy) -> Option<wreq::Client> {
        self.cached(&self.cache, proxy, |builder| self.hooks.apply(builder))
    }

    pub(super) fn public_only(&self, proxy: &Proxy) -> PublicOnly {
        let proxies = match proxy {
            Proxy::Inherit => EnvProxy::current().hosts(),
            _ => Vec::new(),
        };
        PublicOnly::new(self.hooks.resolve.clone(), self.public.clone(), &proxies)
    }

    /// The client of a checked [`Self::download`]: it dials public addresses only. With a proxy
    /// URL every request goes to the proxy, so that is the client of [`Self::get`].
    pub(super) fn get_public(&self, proxy: &Proxy) -> wreq::Client {
        if matches!(proxy, Proxy::Url(_) | Proxy::Invalid) {
            return self.get(proxy);
        }
        // A pin applied to the builder would bypass the resolver, which knows the pins.
        let hooks = Hooks {
            resolve: Vec::new(),
            ..self.hooks.clone()
        };
        let resolver = self.public_only(proxy);
        self.cached(&self.public_cache, proxy, |builder| {
            hooks.apply(builder).dns_resolver(resolver)
        })
        .unwrap_or_else(|| self.get(&Proxy::Invalid))
    }

    /// The client for `proxy` in `cache`, built with `routing` when it is not there.
    fn cached(
        &self,
        cache: &Mutex<Vec<(Proxy, wreq::Client)>>,
        proxy: &Proxy,
        routing: impl FnOnce(wreq::ClientBuilder) -> wreq::ClientBuilder,
    ) -> Option<wreq::Client> {
        let mut cache = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(i) = cache.iter().position(|(p, _)| p == proxy) {
            let entry = cache.remove(i);
            let client = entry.1.clone();
            cache.insert(0, entry);
            return Some(client);
        }
        let mut builder = wreq::Client::builder().redirect(wreq::redirect::Policy::none());
        if self.timed {
            builder = watch_connections(builder);
        }
        let mut builder = routing(builder);
        if self.http1 {
            builder = builder.http1_only();
        }
        if let Some((max_idle, idle_timeout)) = self.pool {
            builder = builder.pool_max_idle_per_host(max_idle).pool_idle_timeout(idle_timeout);
        }
        let built = proxy.apply(builder, true).and_then(wreq::ClientBuilder::build);
        let client = built.ok()?;
        cache.insert(0, (proxy.clone(), client.clone()));
        cache.truncate(CACHE_CAPACITY);
        Some(client)
    }
}

/// A plain client whose redirects are followed by [`send`], not by wreq, with Go's
/// environment proxy rules.
pub fn default_client() -> wreq::Client {
    plain_client(false)
}

fn plain_client(timed: bool) -> wreq::Client {
    let mut builder = wreq::Client::builder().redirect(wreq::redirect::Policy::none());
    if timed {
        builder = watch_connections(builder);
    }
    EnvProxy::current()
        .apply(builder)
        .and_then(wreq::ClientBuilder::build)
        .expect("default HTTP client")
}
