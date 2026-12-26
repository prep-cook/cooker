//! Replay storage limits for buffered turns.

use super::*;

/// A buffered turn behind a large envelope (here 9 MiB of legal whitespace) is still cached:
/// only its `content` counts against the cache's limit (`validClaudeThinkingReplayContent`), as
/// on the `execute` path, which reads `content` out of the whole body.
#[tokio::test]
async fn a_buffered_turn_behind_a_large_envelope_is_still_cached() {
    let mut padded = " ".repeat((9 << 20) + 1);
    padded.push_str(&message(&signed("sig-p1", "toolu_p1")));
    let upstream = StreamUpstream::start([Reply::json(padded), Reply::json(MESSAGE)]).await;
    let mut fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0011-4222-8333-444455556666");
    fixture.streams = Streams::with_all_limits(4096, 32 << 20, 16 << 20);
    let key = ReplayKey::new(&fixture);
    let attempt = key.attempt(&fixture);
    turn(&fixture, &attempt, &opening(false)).await.unwrap();
    turn(&fixture, &attempt, &next(&unsigned("toolu_p1"), false))
        .await
        .unwrap();
    assert_eq!(assistant_sent(&upstream, 1), signed("sig-p1", "toolu_p1"));
}

/// A buffered turn whose `content` is past the cache's limit is not cached. A replayable one
/// leaves the turns cached before it; any other clears them, as every unreplayable answer does
/// (the `execute` path's `store`, which reads `content` out of the whole body).
#[tokio::test]
async fn a_buffered_turn_past_the_content_limit_is_stored_as_the_old_route_stored_it() {
    let filler = json!({"type": "text", "text": "x".repeat(9 << 20)});
    let mut replayable = signed("sig-big", "toolu_big");
    replayable.as_array_mut().unwrap().insert(1, filler.clone());
    for (session, big, kept) in [
        ("5a1f3c2e-0012-4222-8333-444455556666", replayable, true),
        ("5a1f3c2e-0013-4222-8333-444455556666", json!([filler]), false),
    ] {
        let replies = [
            Reply::json(message(&signed("sig-k1", "toolu_k1"))),
            Reply::json(message(&big)),
            Reply::json(MESSAGE),
        ];
        let upstream = StreamUpstream::start(replies).await;
        let mut fixture = session_fixture(&upstream, SONNET, session);
        fixture.streams = Streams::with_all_limits(4096, 32 << 20, 16 << 20);
        let key = ReplayKey::new(&fixture);
        let attempt = key.attempt(&fixture);
        turn(&fixture, &attempt, &opening(false)).await.unwrap();
        let second = next(&unsigned("toolu_k1"), false);
        turn(&fixture, &attempt, &second).await.unwrap();
        assert_eq!(assistant_sent(&upstream, 1), signed("sig-k1", "toolu_k1"));
        turn(&fixture, &attempt, &second).await.unwrap();
        let expected = if kept {
            signed("sig-k1", "toolu_k1")
        } else {
            unsigned("toolu_k1")
        };
        assert_eq!(assistant_sent(&upstream, 2), expected, "replayable: {kept}");
    }
}
