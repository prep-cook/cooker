// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/provider_policy.rs
// (matches, excludes, excludes_direct, out_of_scope, rank :92-138) and scheduler.rs
// (scope :456-462; pick_unbound's tier choice :1147-1153). New: `load-balancers` tiers
// (slice-2-plan §4.2).
//! Which candidates are in scope and in which tier (slice-2-plan §2.1 `balance`).

use ck_config::routing::{Providers, eq_fold};

use super::{Candidate, RouteMatch};

/// Old `Providers::matches` over the candidate's selector names: an `api-keys` entry name,
/// and for a login file its type and `type/file` forms, compared like Go `EqualFold`.
fn matches(selector: &str, c: &dyn Candidate) -> bool {
    c.selector_names().iter().any(|n| eq_fold(n, selector))
}

/// Old `Providers::excludes`.
pub fn excludes(providers: &Providers, c: &dyn Candidate) -> bool {
    providers.exclude.iter().any(|s| matches(s, c))
}

/// Old `Providers::excludes_direct`: a model named with the candidate's prefix
/// (`provider-a/model`) still reaches it (old `strip_prefix(model, c).len() == model.len()`).
pub fn excludes_direct(providers: &Providers, c: &dyn Candidate, model: &str) -> bool {
    let prefix = c.prefix();
    let named = !prefix.is_empty() && !model.is_empty() && model.starts_with(&format!("{prefix}/"));
    excludes(providers, c) && !named
}

/// Old `Providers::out_of_scope` without a model router (5.5): the global
/// `routing.providers` for a request that names `model`. A `load-balancers` route keeps the
/// global exclusions too (D9); its name has no `/`, so no prefix can name around them.
pub fn out_of_scope(providers: &Providers, c: &dyn Candidate, model: &str) -> bool {
    excludes_direct(providers, c, model)
}

/// Old `Providers::rank`: listed tiers outrank every unlisted candidate, which keeps its
/// `priority`.
pub fn rank(providers: &Providers, c: &dyn Candidate) -> (bool, i64) {
    match providers
        .order
        .iter()
        .position(|tier| tier.iter().any(|s| matches(s, c)))
    {
        Some(i) => (true, -(i as i64)),
        None => (false, c.priority()),
    }
}

/// The tiers of `candidates` (indexes into it), best first. A `load-balancers` route has
/// one tier per target, left to right, each holding the candidates of that target's entry;
/// any other route groups by [`rank`], highest first (old `pick_unbound` takes the
/// highest).
pub fn tiers(route: &RouteMatch, providers: &Providers, candidates: &[&dyn Candidate]) -> Vec<Vec<usize>> {
    if let Some(targets) = &route.load_balancer {
        return targets
            .iter()
            .map(|t| {
                (0..candidates.len())
                    .filter(|i| matches(t, candidates[*i]))
                    .collect::<Vec<_>>()
            })
            .filter(|tier| !tier.is_empty())
            .collect();
    }
    let mut ranks: Vec<(bool, i64)> = candidates.iter().map(|c| rank(providers, *c)).collect();
    ranks.sort();
    ranks.dedup();
    ranks
        .iter()
        .rev()
        .map(|r| {
            (0..candidates.len())
                .filter(|i| rank(providers, candidates[*i]) == *r)
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ck_quota::upstream::{Member, Windows};

    struct Named(Vec<String>);

    impl Member for Named {
        fn id(&self) -> &str {
            "id"
        }
        fn provider(&self) -> &str {
            "p"
        }
        fn weight(&self) -> i64 {
            1
        }
        fn model(&self) -> &str {
            "m"
        }
        fn windows(&self) -> &Windows {
            const W: Windows = Windows {
                weekly_reset: None,
                rolled_over: None,
                exhausted: false,
            };
            &W
        }
        fn tokens(&self) -> &str {
            ""
        }
    }

    impl Candidate for Named {
        fn selector_names(&self) -> &[String] {
            &self.0
        }
        fn prefix(&self) -> &str {
            ""
        }
        fn priority(&self) -> i64 {
            0
        }
        fn disabled(&self) -> bool {
            false
        }
        fn retry_limit(&self) -> Option<usize> {
            None
        }
        fn cooling_disabled(&self) -> bool {
            false
        }
        fn revision(&self) -> u64 {
            0
        }
    }

    // Review fixes (2026-11-19): selectors match like Go `strings.EqualFold` (simple
    // folding), never through Rust's full case expansions.
    #[test]
    fn selectors_match_by_simple_folding() {
        let (_, providers) = {
            let (r, _) =
                ck_config::routing("routing:\n  providers:\n    exclude: [s, i, I]\n    order: [\"\u{212A}\"]\n")
                    .unwrap();
            ((), r.providers)
        };
        for name in ["ß", "İ", "ı"] {
            let c = Named(vec![name.to_owned()]);
            assert!(!excludes(&providers, &c), "{name}");
            assert_eq!(rank(&providers, &c), (false, 0), "{name}");
        }
        for name in ["S", "i", "I"] {
            assert!(excludes(&providers, &Named(vec![name.to_owned()])), "{name}");
        }
        for name in ["K", "k"] {
            assert_eq!(rank(&providers, &Named(vec![name.to_owned()])), (true, 0), "{name}");
        }
    }
}
