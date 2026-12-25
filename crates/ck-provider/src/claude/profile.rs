//! Claude Code software identity (helps/claude_device_profile.go).
//!
//! The measured CLI release lives in exactly one place: [`BASELINE`]. Anthropic
//! rejected the older 2.1.220 identity on 2026-09-12 and required 2.1.251 or newer;
//! bumping the CLI version is a one-line change to `BASELINE.user_agent` plus the
//! matching Stainless/runtime values when a fresh native capture shows they moved.
//! The billing `cc_version` and the native-client version floor derive from it.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use http::HeaderMap;
use sha2::{Digest, Sha256};

use super::detect::{NATIVE_ENTRYPOINTS, header, native_user_agent, raw_header, user_agent_details};
use super::settings::Settings;

/// Claude Code 2.1.280 / @anthropic-ai/sdk 0.112.1 on Node v26.3.0, macOS arm64.
pub(crate) const BASELINE: Baseline = Baseline {
    user_agent: "claude-cli/2.1.280 (external, cli)",
    package_version: "0.112.1",
    runtime_version: "v26.3.0",
    os: "MacOS",
    arch: "arm64",
};

/// Stabilized profiles live for seven days after last use.
pub(crate) const PROFILE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

pub(crate) struct Baseline {
    pub user_agent: &'static str,
    pub package_version: &'static str,
    pub runtime_version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Profile {
    pub user_agent: String,
    pub package_version: String,
    pub runtime_version: String,
    pub os: String,
    pub arch: String,
}

pub(crate) type Version = (u64, u64, u64);

/// `^claude-cli/(\d+)\.(\d+)\.(\d+)` on the trimmed User-Agent.
pub(crate) fn version(user_agent: &str) -> Option<Version> {
    let rest = user_agent.trim().strip_prefix("claude-cli/")?;
    let mut parts = rest.splitn(3, '.');
    let major = digits(parts.next()?)?;
    let minor = digits(parts.next()?)?;
    let tail = parts.next()?;
    let end = tail.find(|c: char| !c.is_ascii_digit()).unwrap_or(tail.len());
    Some((major, minor, digits(&tail[..end])?))
}

fn digits(s: &str) -> Option<u64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok())?
}

impl Profile {
    /// `defaultClaudeDeviceProfile`: configured header defaults over the baseline.
    pub fn default_for(settings: &Settings) -> Self {
        let pick = |configured: &str, fallback: &str| {
            let configured = configured.trim();
            if configured.is_empty() { fallback } else { configured }.to_owned()
        };
        let h = &settings.header_defaults;
        Self {
            user_agent: pick(&h.user_agent, BASELINE.user_agent),
            package_version: pick(&h.package_version, BASELINE.package_version),
            runtime_version: pick(&h.runtime_version, BASELINE.runtime_version),
            os: pick(&h.os, BASELINE.os),
            arch: pick(&h.arch, BASELINE.arch),
        }
    }

    fn version(&self) -> Option<Version> {
        version(&self.user_agent)
    }

    /// Exact software tuple of the measured baseline.
    fn meets(&self, baseline: &Profile) -> bool {
        matches!((self.version(), baseline.version()), (Some(a), Some(b)) if a == b)
            && self.package_version == baseline.package_version
            && self.runtime_version == baseline.runtime_version
    }
}

/// `DefaultClaudeVersion`: the billing `cc_version` prefix.
pub(crate) fn default_version(settings: &Settings) -> String {
    match Profile::default_for(settings).version() {
        Some((a, b, c)) => format!("{a}.{b}.{c}"),
        None => "2.1.280".into(),
    }
}

/// Native Claude Code at or above the baseline within the baseline's major version
/// keeps native passthrough. Go accepts only patch releases of the baseline's
/// major.minor line, so a newer minor release was rewritten to the older baseline
/// identity and cloaked like a third-party client.
/// With `stabilize-device-profile` Go's rule stays: a stabilized profile forwards only
/// the exact baseline tuple, so a newer release would send its body under baseline
/// headers.
pub(crate) fn plausible_user_agent(user_agent: &str, settings: &Settings) -> bool {
    let user_agent = user_agent.trim();
    if !native_user_agent(user_agent) {
        return false;
    }
    match (version(user_agent), Profile::default_for(settings).version()) {
        (Some(c), Some(b)) if settings.header_defaults.stabilize_device_profile => {
            c.0 == b.0 && c.1 == b.1 && c.2 >= b.2
        }
        (Some(c), Some(b)) => c.0 == b.0 && c >= b,
        _ => false,
    }
}

/// Both Stainless version headers are well formed in their first value, the one
/// forwarding reads. A forwarded release newer than the baseline needs them, so its SDK
/// and runtime versions go upstream with its User-Agent instead of baseline values
/// that release never sends.
pub(crate) fn stainless_versions_ok(headers: &HeaderMap) -> bool {
    stainless_versions(headers) == (true, true)
}

/// Whether the first `X-Stainless-Package-Version` and `X-Stainless-Runtime-Version`
/// values are well formed, in that order.
fn stainless_versions(headers: &HeaderMap) -> (bool, bool) {
    let first = |name: &str| raw_header(headers, name).trim();
    (
        package_version_ok(first("x-stainless-package-version")),
        runtime_version_ok(first("x-stainless-runtime-version")),
    )
}

/// The one rule for treating a caller's User-Agent as Claude Code's own: a plausible
/// native release, and for one newer than the baseline also well-formed Stainless
/// version headers. Detection and the refused-version log both use it.
pub(crate) fn accepted_user_agent(headers: &HeaderMap, user_agent: &str, settings: &Settings) -> bool {
    plausible_user_agent(user_agent, settings)
        && (!newer_than_baseline(user_agent, settings) || stainless_versions_ok(headers))
}

/// The `cc_version` of a billing block cooker adds: the forwarded release's own
/// version for a confirmed caller newer than the baseline, else the baseline's.
pub(crate) fn billing_version(user_agent: &str, confirmed: bool, settings: &Settings) -> String {
    match version(user_agent.trim()) {
        Some((a, b, c)) if confirmed && newer_than_baseline(user_agent, settings) => format!("{a}.{b}.{c}"),
        _ => default_version(settings),
    }
}

/// A passed-through caller newer than the baseline: its own Stainless package and
/// runtime versions go upstream with its User-Agent, so the three agree. Go pins both
/// to the baseline values whatever the User-Agent says. Never with
/// `stabilize-device-profile`: a stabilized profile sends only the baseline tuple, so
/// nothing newer is forwarded and Go's rules apply.
pub(crate) fn newer_than_baseline(user_agent: &str, settings: &Settings) -> bool {
    !settings.header_defaults.stabilize_device_profile
        && plausible_user_agent(user_agent, settings)
        && version(user_agent.trim()) > Profile::default_for(settings).version()
}

/// Refused `claude-cli` versions already logged, by a 64-bit hash of the credential
/// ID: one bit per version hash mod 64. Two versions on the same bit share one line,
/// so a collision can drop the line for a different version.
static REFUSED: OnceLock<Mutex<HashMap<u64, u64>>> = OnceLock::new();

fn hash64(value: &impl std::hash::Hash) -> u64 {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    BuildHasherDefault::<DefaultHasher>::default().hash_one(value)
}

/// Logs at most once per credential and Claude Code version when a `claude-cli` User-Agent is
/// refused and the baseline identity is sent instead, so the refused client is
/// visible. The caller decides that the identity is replaced. Cost per call: a prefix
/// check on the User-Agent; a refused version also takes one lock and keeps 16 bytes
/// per credential (key hash and seen mask), however many versions it sends. The line
/// names the credential by its auth index, never its file name (which can hold the
/// account email). Returns whether it logged.
pub(crate) fn note_refused(
    credential: &crate::credential::Credential,
    headers: &HeaderMap,
    settings: &Settings,
) -> bool {
    // The value detection judged (`detect`), not the first non-empty one.
    let user_agent = raw_header(headers, "user-agent").trim();
    if !user_agent
        .get(..11)
        .is_some_and(|p| p.eq_ignore_ascii_case("claude-cli/"))
        || accepted_user_agent(headers, user_agent, settings)
    {
        return false;
    }
    let seen = version(user_agent);
    let bit = 1u64 << (hash64(&seen) % 64);
    {
        let mut logged = REFUSED.get_or_init(Mutex::default).lock().expect("refused versions");
        let mask = logged.entry(hash64(&credential.id)).or_default();
        if *mask & bit != 0 {
            return false;
        }
        *mask |= bit;
    }
    let baseline = Profile::default_for(settings).user_agent;
    let version = seen.map_or_else(|| "an unknown version".to_owned(), |(a, b, c)| format!("{a}.{b}.{c}"));
    let index = crate::credentials::auth_index(credential);
    // A plausible release is refused only for its Stainless versions: Claude Code sends
    // both, so something on the way removed or changed them.
    let advice = if plausible_user_agent(user_agent, settings) {
        let (missing, these, them) = match stainless_versions(headers) {
            (false, false) => (
                "X-Stainless-Package-Version and X-Stainless-Runtime-Version headers",
                "these headers",
                "them",
            ),
            (false, true) => ("X-Stainless-Package-Version header", "this header", "it"),
            _ => ("X-Stainless-Runtime-Version header", "this header", "it"),
        };
        format!(
            "It is missing a well-formed {missing}, which a release newer than that one needs. \
             Claude Code sends {these}, so the client or a proxy in front of cooker is \
             stripping or rewriting {them}."
        )
    } else {
        let rule = if settings.header_defaults.stabilize_device_profile {
            "at or above that version within the same major and minor version (stabilize-device-profile)"
        } else {
            "at or above that version within the same major version"
        };
        format!(
            "Native passthrough needs a native claude-cli User-Agent {rule}. Update Claude Code, \
             or set upstream.claude.header-defaults user-agent, package-version and runtime-version \
             to a newer release."
        )
    };
    tracing::warn!(
        "claude: Claude Code {version} on credential {index} is not passed through; requests \
         use the {baseline} identity. {advice}"
    );
    true
}

/// Whether `note_refused` already logged something for this credential.
#[cfg(test)]
pub(crate) fn refused_logged(credential_id: &str) -> bool {
    REFUSED.get().is_some_and(|m| {
        m.lock()
            .unwrap()
            .get(&hash64(&credential_id.to_owned()))
            .is_some_and(|b| *b != 0)
    })
}

/// The host the Stainless headers describe. Unit tests pin Linux x64, the host the
/// Go fixtures were recorded on, so they compare the same on every machine.
#[cfg(not(test))]
const HOST: (&str, &str) = (std::env::consts::OS, std::env::consts::ARCH);
#[cfg(test)]
const HOST: (&str, &str) = ("linux", "x86_64");

/// Stainless OS/arch names for this host (`mapStainlessOS`, `mapStainlessArch`).
pub(crate) fn host_os() -> String {
    stainless_os(HOST.0)
}
pub(crate) fn host_arch() -> String {
    stainless_arch(HOST.1)
}

fn stainless_os(os: &str) -> String {
    match os {
        "macos" => "MacOS".into(),
        "windows" => "Windows".into(),
        "linux" => "Linux".into(),
        "freebsd" => "FreeBSD".into(),
        other => format!("Other::{other}"),
    }
}

fn stainless_arch(arch: &str) -> String {
    match arch {
        "x86_64" => "x64".into(),
        "aarch64" => "arm64".into(),
        "x86" => "x86".into(),
        other => format!("other::{other}"),
    }
}

pub(crate) fn package_version_ok(s: &str) -> bool {
    let parts: Vec<_> = s.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}
pub(crate) fn runtime_version_ok(s: &str) -> bool {
    s.strip_prefix('v').is_some_and(package_version_ok)
}

/// `extractClaudeDeviceProfile`: a native-looking caller's own software tuple.
fn candidate(headers: &HeaderMap, settings: &Settings) -> Option<Profile> {
    let user_agent = header(headers, "user-agent").trim().to_owned();
    version(&user_agent)?;
    if !native_user_agent(&user_agent) {
        return None;
    }
    let baseline = Profile::default_for(settings);
    let or = |name: &str, fallback: &str| {
        let value = header(headers, name).trim();
        if value.is_empty() {
            fallback.to_owned()
        } else {
            value.to_owned()
        }
    };
    let mut package_version = or("x-stainless-package-version", &baseline.package_version);
    if !package_version_ok(&package_version) {
        package_version = baseline.package_version.clone();
    }
    let mut runtime_version = or("x-stainless-runtime-version", &baseline.runtime_version);
    if !runtime_version_ok(&runtime_version) {
        runtime_version = baseline.runtime_version.clone();
    }
    Some(Profile {
        user_agent,
        package_version,
        runtime_version,
        os: or("x-stainless-os", &baseline.os),
        arch: or("x-stainless-arch", &baseline.arch),
    })
}

struct Entry {
    profile: Profile,
    expires: Instant,
}

fn cache() -> &'static Mutex<HashMap<[u8; 32], Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Entry>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// Go `claudeDeviceProfileScopedKey`.
fn scope_string(credential_id: &str, api_key: &str, profile: &Profile) -> String {
    let mut key = if !credential_id.trim().is_empty() {
        format!("auth:{}", credential_id.trim())
    } else if !api_key.trim().is_empty() {
        format!("api_key:{}", api_key.trim())
    } else {
        "global".into()
    };
    // Distinct first-party subclients keep separate stabilized profiles.
    let (entrypoint, _) = user_agent_details(&profile.user_agent);
    if !entrypoint.is_empty() && entrypoint != "cli" {
        key.push_str("|subclient:");
        key.push_str(if NATIVE_ENTRYPOINTS.contains(&entrypoint.as_str()) {
            &entrypoint
        } else {
            "other"
        });
    }
    key
}

fn scope_key(credential_id: &str, api_key: &str, profile: &Profile) -> [u8; 32] {
    Sha256::digest(scope_string(credential_id, api_key, profile).as_bytes()).into()
}

/// Go `normalizeClaudeDeviceProfile`: the configured platform, and the baseline
/// software unless the tuple matches it exactly.
fn normalize(mut profile: Profile, baseline: &Profile) -> Profile {
    profile.os = baseline.os.clone();
    profile.arch = baseline.arch.clone();
    if !profile.meets(baseline) {
        profile.user_agent = baseline.user_agent.clone();
        profile.package_version = baseline.package_version.clone();
        profile.runtime_version = baseline.runtime_version.clone();
    }
    profile
}

/// Go `shouldUpgradeClaudeDeviceProfile`.
fn should_upgrade(candidate: &Profile, current: &Profile) -> bool {
    match (candidate.version(), current.version()) {
        (Some(c), Some(e)) => c > e,
        (Some(_), None) => true,
        _ => false,
    }
}

/// The confirmed caller's own tuple, platform pinned, when it is exactly the baseline.
fn baseline_candidate(headers: &HeaderMap, settings: &Settings, baseline: &Profile) -> Option<Profile> {
    candidate(headers, settings)
        .map(|mut c| {
            c.os = baseline.os.clone();
            c.arch = baseline.arch.clone();
            c
        })
        .filter(|c| c.meets(baseline))
}

/// `resolveClaudeDeviceProfileLocal`: per-credential stabilized profile, 7-day TTL.
/// Only an exact baseline tuple from a confirmed caller may populate or refresh it.
pub(crate) fn resolve(credential_id: &str, api_key: &str, headers: &HeaderMap, settings: &Settings) -> Profile {
    let now = Instant::now();
    let baseline = Profile::default_for(settings);
    let candidate = baseline_candidate(headers, settings, &baseline);
    let key = scope_key(
        credential_id,
        api_key,
        candidate.as_ref().unwrap_or(&Profile::default()),
    );
    let mut cache = cache().lock().expect("device profile cache");
    cache.retain(|_, e| e.expires > now);
    let cached = cache.get_mut(&key).filter(|e| !e.profile.user_agent.is_empty());
    match (candidate, cached) {
        (Some(candidate), Some(entry)) => {
            entry.profile = normalize(entry.profile.clone(), &baseline);
            entry.expires = now + PROFILE_TTL;
            if !should_upgrade(&candidate, &entry.profile) {
                return entry.profile.clone();
            }
            entry.profile = candidate.clone();
            candidate
        }
        (Some(candidate), None) => {
            cache.insert(
                key,
                Entry {
                    profile: candidate.clone(),
                    expires: now + PROFILE_TTL,
                },
            );
            candidate
        }
        (None, Some(entry)) => {
            entry.profile = normalize(entry.profile.clone(), &baseline);
            entry.expires = now + PROFILE_TTL;
            entry.profile.clone()
        }
        (None, None) => baseline,
    }
}

#[cfg(test)]
mod tests;
