//! The session members of a usage record.

use axum::http::HeaderMap;
use ck_data_control::lcp::Match;
use ck_provider::format::Format;
use ck_provider::session::{self, Session};

/// What the client's headers or body named, or the attempt's LCP pick. Empty for a
/// record without a client request.
#[derive(Clone, Default)]
pub(crate) struct SessionFacts {
    pub(super) id: String,
    pub(super) parent: String,
    pub(super) fork: bool,
    pub(super) node_kind: &'static str,
    pub(super) compaction: bool,
    /// [`Session::source`], or `lcp`.
    pub(super) source: &'static str,
}

impl SessionFacts {
    /// The request's session. A WebSocket's `execution` session names one the client did
    /// not, ahead of the derived identity and the LCP matcher.
    pub(crate) fn request(
        resolved: &Session,
        execution: Option<&str>,
        format: Format,
        headers: &HeaderMap,
        body: &[u8],
        caller: &str,
    ) -> Self {
        let named = execution
            .filter(|_| !resolved.explicit)
            .map(|id| session::resolve(format, headers, body, Some(id), caller));
        let session = named.as_ref().unwrap_or(resolved);
        Self {
            id: session.id.clone().unwrap_or_default(),
            parent: session.parent.clone().unwrap_or_default(),
            fork: session.fork,
            source: session.source,
            ..Self::default()
        }
    }

    /// Go `syncMetadataSessionToContext`: an LCP pick's session is the attempt's.
    pub(crate) fn picked(self, lcp: Option<&Match>) -> Self {
        let Some(m) = lcp.filter(|_| self.source != "execution") else {
            return self;
        };
        let (node_kind, fork, compaction) = m.node();
        Self {
            id: session::bound_session_identity(&m.session),
            parent: session::bound_session_identity(&m.parent),
            fork,
            node_kind,
            compaction,
            source: "lcp",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(source: &'static str) -> SessionFacts {
        SessionFacts {
            id: "header:own".into(),
            source,
            ..SessionFacts::default()
        }
    }

    #[test]
    fn an_lcp_pick_replaces_the_session_unless_the_execution_named_it() {
        let mut pick = Match::default();
        (pick.session, pick.parent) = ("lcp:v1:child".into(), "lcp:v1:parent".into());
        for (fork, compaction, kind) in [(true, false, "fork"), (false, true, "compaction"), (false, false, "")] {
            (pick.fork, pick.compaction) = (fork, compaction);
            let got = named("derived").picked(Some(&pick));
            assert_eq!(
                (got.id.as_str(), got.parent.as_str(), got.source),
                ("lcp:v1:child", "lcp:v1:parent", "lcp")
            );
            assert_eq!((got.node_kind, got.fork, got.compaction), (kind, fork, compaction));
        }
        let got = named("execution").picked(Some(&pick));
        assert_eq!((got.id.as_str(), got.source), ("header:own", "execution"));
    }
}
