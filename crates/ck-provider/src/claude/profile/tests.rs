#[test]
fn stainless_host_names() {
    assert_eq!(stainless_os("macos"), "MacOS");
    assert_eq!(stainless_os("plan9"), "Other::plan9");
    assert_eq!(stainless_arch("aarch64"), "arm64");
    assert_eq!(stainless_arch("riscv64"), "other::riscv64");
}
use super::*;

#[test]
fn version_parsing_and_patch_floor() {
    assert_eq!(version("claude-cli/2.1.280 (external, cli)"), Some((2, 1, 280)));
    assert_eq!(version(" claude-cli/10.0.3x"), Some((10, 0, 3)));
    assert_eq!(version("claude-cli/2.1"), None);
    let s = Settings::default();
    assert!(plausible_user_agent("claude-cli/2.1.280 (external, cli)", &s));
    assert!(plausible_user_agent("claude-cli/2.1.299 (external, sdk-cli)", &s));
    // The rejected 2.1.220 identity and other release lines are not native.
    assert!(!plausible_user_agent("claude-cli/2.1.220 (external, cli)", &s));
    assert!(!plausible_user_agent("claude-cli/2.1.279 (external, cli)", &s));
    // Newer minor releases of the same major pass (Go refuses them); another major
    // and non-native shapes do not.
    assert!(plausible_user_agent("claude-cli/2.2.0 (external, cli)", &s));
    assert!(plausible_user_agent("claude-cli/2.10.3 (external, cli)", &s));
    assert!(!plausible_user_agent("claude-cli/3.0.0 (external, cli)", &s));
    assert!(!plausible_user_agent("claude-cli/1.9.999 (external, cli)", &s));
    assert!(!plausible_user_agent("claude-cli/2.1.280", &s));
    assert!(!newer_than_baseline("claude-cli/2.1.280 (external, cli)", &s));
    assert!(newer_than_baseline("claude-cli/2.1.281 (external, cli)", &s));
    assert!(newer_than_baseline("claude-cli/2.2.0 (external, cli)", &s));
    assert!(!newer_than_baseline("claude-cli/3.0.0 (external, cli)", &s));
    assert_refusals_are_logged_once(&s);
    assert_refusal_lines_name_the_cause(&s);
    assert_eq!(default_version(&s), "2.1.280");
}

fn ua_headers(ua: &str, extra: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("user-agent", ua.parse().unwrap());
    for (k, v) in extra {
        h.insert(http::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
    }
    h
}

fn cred(id: &str) -> crate::credential::Credential {
    crate::credentials::from_document(
        std::path::Path::new("/fake"),
        &std::path::Path::new("/fake").join(id),
        serde_json::json!({"type": "claude"}).as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap()
}

/// Refused claude-cli versions are logged at most once per credential and version.
fn assert_refusals_are_logged_once(s: &Settings) {
    let (a, b) = (cred("refused-a.json"), cred("refused-b.json"));
    let old = "claude-cli/2.1.220 (external, cli)";
    assert!(note_refused(&a, &ua_headers(old, &[]), s));
    assert!(!note_refused(&a, &ua_headers(old, &[]), s));
    assert!(note_refused(&b, &ua_headers(old, &[]), s));
    assert!(note_refused(
        &a,
        &ua_headers("claude-cli/3.0.0 (external, cli)", &[]),
        s
    ));
    assert!(!note_refused(
        &a,
        &ua_headers(
            "claude-cli/2.2.0 (external, cli)",
            &[
                ("x-stainless-package-version", "0.120.4"),
                ("x-stainless-runtime-version", "v27.0.1")
            ]
        ),
        s
    ));
    assert!(!note_refused(&a, &ua_headers("OpenAI/Python 1.0", &[]), s));
    // A client cycling versions costs one fixed entry per credential. Other tests
    // write to the same global map concurrently, so only this key is checked.
    let cycling = cred("refused-cycling.json");
    let logged = (0..1000)
        .filter(|n| {
            let ua = format!("claude-cli/2.0.{n} (external, cli)");
            note_refused(&cycling, &ua_headers(&ua, &[]), s)
        })
        .count();
    assert!(logged <= 64, "{logged}");
    let mask = REFUSED.get().unwrap().lock().unwrap()[&hash64(&cycling.id)];
    assert!(mask != 0 && mask.count_ones() as usize == logged, "{mask:b} {logged}");
}

fn assert_refusal_lines_name_the_cause(s: &Settings) {
    let old = "claude-cli/2.1.220 (external, cli)";
    // A newer release without its Stainless versions is refused, and the line names
    // exactly the headers missing or malformed, and where they were lost.
    let capture = crate::kimi_fixture::LogCapture::default();
    let guard = capture.install();
    let line = |id: &str, headers: &HeaderMap| {
        capture.0.lock().unwrap().clear();
        assert!(note_refused(&cred(id), headers, s), "{id}");
        capture.0.lock().unwrap().concat()
    };
    let newer = "claude-cli/2.2.3 (external, cli)";
    let both = line("refused-bare.json", &ua_headers(newer, &[]));
    assert!(
        both.contains("missing a well-formed X-Stainless-Package-Version and X-Stainless-Runtime-Version headers,"),
        "{both}"
    );
    assert!(
        both.contains("rewriting them.") && !both.contains("Update Claude Code"),
        "{both}"
    );
    let runtime = line(
        "refused-runtime.json",
        &ua_headers(newer, &[("x-stainless-package-version", "0.120.4")]),
    );
    assert!(
        runtime.contains("missing a well-formed X-Stainless-Runtime-Version header,")
            && !runtime.contains("Package-Version"),
        "{runtime}"
    );
    let package = line(
        "refused-package.json",
        &ua_headers(
            newer,
            &[
                ("x-stainless-package-version", "0.120"),
                ("x-stainless-runtime-version", "v27.0.1"),
            ],
        ),
    );
    assert!(
        package.contains("missing a well-formed X-Stainless-Package-Version header,")
            && !package.contains("Runtime-Version"),
        "{package}"
    );
    // A release refused for its version gets the update advice instead.
    let outdated = line("refused-outdated.json", &ua_headers(old, &[]));
    assert!(
        outdated.contains("Update Claude Code")
            && outdated.contains("set upstream.claude.header-defaults")
            && !outdated.contains("X-Stainless"),
        "{outdated}"
    );
    drop(guard);
    // Detection reads the first User-Agent value even when it is empty, so a
    // claude-cli value after it was never judged and is not logged.
    let mut second = HeaderMap::new();
    second.append("user-agent", http::HeaderValue::from_static(""));
    second.append("user-agent", http::HeaderValue::from_static(old));
    assert!(!note_refused(&cred("refused-second.json"), &second, s));
    let bare = cred("refused-bare.json");
    let full = [
        ("x-stainless-package-version", "0.120.4"),
        ("x-stainless-runtime-version", "v27.0.1"),
    ];
    assert!(!note_refused(
        &bare,
        &ua_headers("claude-cli/2.2.4 (external, cli)", &full),
        s
    ));
}

/// A stabilized device profile forwards only the exact baseline tuple, so Go's
/// 2.1 patch rule stays: a newer minor release is cloaked as on master.
#[test]
fn stabilized_profiles_keep_go_patch_rule() {
    let mut s = Settings::default();
    s.header_defaults.stabilize_device_profile = true;
    assert!(!plausible_user_agent("claude-cli/2.2.0 (external, cli)", &s));
    assert!(plausible_user_agent("claude-cli/2.1.290 (external, cli)", &s));
    assert!(!newer_than_baseline("claude-cli/2.2.0 (external, cli)", &s));
    // Nothing newer is forwarded under a stabilized profile, so Go's rules apply:
    // baseline billing, and no Stainless requirement.
    let newer_patch = "claude-cli/2.1.290 (external, cli)";
    assert!(!newer_than_baseline(newer_patch, &s));
    assert_eq!(billing_version(newer_patch, true, &s), "2.1.280");
    let mut bare = HeaderMap::new();
    bare.insert("user-agent", newer_patch.parse().unwrap());
    assert!(accepted_user_agent(&bare, newer_patch, &s));
}

#[test]
fn billing_version_follows_a_confirmed_newer_release() {
    let s = Settings::default();
    let newer = "claude-cli/2.2.3 (external, cli)";
    assert_eq!(billing_version(newer, true, &s), "2.2.3");
    assert_eq!(
        billing_version(newer, false, &s),
        "2.1.280",
        "cloaked keeps the baseline"
    );
    assert_eq!(
        billing_version("claude-cli/2.1.280 (external, cli)", true, &s),
        "2.1.280"
    );
    assert_eq!(billing_version("OpenAI/Python 1.0", true, &s), "2.1.280");
}
