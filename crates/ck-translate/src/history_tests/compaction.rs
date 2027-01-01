use super::fixture::{CODEX_A, Rig, Source, To, attempt};
use crate::responses::history::{project, truncate};
use ck_provider::codec::document::Document;
use ck_stream::Writer;
use serde_json::json;

/// A compaction item stands for the history before it: of the stored turns only system
/// messages stay before it, the new input after it stays, and the replay entries of dropped
/// messages go with them. The compaction is found whichever protocol recorded the item type.
#[test]
fn compaction_truncates_the_history_before_it() {
    // (case, protocol recording the item's type, whether the client replayed the item itself)
    let rows = [
        ("Responses item type", "responses", false),
        ("item type another protocol recorded", "anthropic", false),
        ("compaction item the client replayed", "responses", true),
    ];
    let rig = Rig::new();
    for (case, protocol, replayed) in rows {
        let mut stored = json!([
            {"role": "developer", "content": "be brief"},
            {"type": "message", "id": "msg_0", "role": "user", "content": "old"}
        ]);
        let mut turns = vec![(Source::Responses, CODEX_A), (Source::Compaction, CODEX_A)];
        if replayed {
            stored
                .as_array_mut()
                .unwrap()
                .push(json!({"type": "compaction", "encrypted_content": "CMP=="}));
            turns.clear();
        }
        let (mut owner, mut doc, media) = rig.history(stored, &turns, usize::MAX);
        recorded_by(&mut doc, protocol);
        new_input(&mut owner, &mut doc, "new");
        truncate(&mut owner, &mut doc).unwrap();
        // No provenance entry outlives the message it described.
        let x = doc.required(doc.root(), "x_ck").unwrap();
        let mut links = ck_provider::codec::table::Table::new(&mut owner).unwrap();
        for list in ck_provider::codec::provenance::bound_lists(&doc, x)
            .unwrap()
            .into_iter()
            .flatten()
        {
            for entry in doc.children(list).unwrap() {
                if let Some((node, _)) = doc.origin(entry).unwrap() {
                    assert!(
                        ck_provider::codec::provenance::attached(&doc, node, &mut links).unwrap(),
                        "{case}: an orphaned entry"
                    );
                }
            }
        }
        let out = attempt(&mut owner, &mut doc, &media, CODEX_A, To::Responses).unwrap();
        let input = out["input"].as_array().unwrap();
        assert_eq!(input.len(), 3, "{case}: {out}");
        assert_eq!(input[0], json!({"role": "developer", "content": "be brief"}), "{case}");
        assert_eq!(input[1]["encrypted_content"], json!("CMP=="), "{case}");
        assert_eq!(input[2]["content"], json!("new"), "{case}");
    }
    // The projection does not read Anthropic's signed compaction block: it refuses the
    // block rather than misreading it.
    let (mut owner, mut doc, _) = rig.history(json!("old"), &[], usize::MAX);
    let stored = rig.stored(Source::SignedCompaction, usize::MAX);
    let mut allocator = stored.allocator();
    let mut reader = rig.store.reader(stored.id(), 0).unwrap();
    let answer = ck_provider::codec::event::LocalId::new("resp_test").unwrap();
    let projected = project(&mut owner, &mut doc, &mut allocator, &mut reader, CODEX_A, answer);
    assert!(
        matches!(projected, Err(ck_provider::codec::Error::Unsupported)),
        "{projected:?}"
    );
}

/// Moves the compaction item's recorded native type to `protocol`'s provenance.
fn recorded_by(doc: &mut Document, protocol: &'static str) {
    let x = doc.required(doc.root(), "x_ck").unwrap();
    let original = doc.required(x, "original").unwrap();
    let entries: Vec<usize> = doc.children(original).unwrap().collect();
    for entry in entries {
        if doc
            .member(entry, "value")
            .unwrap()
            .is_some_and(|v| doc.string_is(v, "compaction").unwrap())
        {
            let field = doc.required(entry, "protocol").unwrap();
            doc.replace(field, ck_provider::codec::document::Value::Text(protocol))
                .unwrap();
        }
    }
}

/// Appends the continuation's new input, as expansion puts it after the stored history.
fn new_input(owner: &mut Writer, doc: &mut Document, text: &str) {
    let message = serde_json::to_vec(&json!({"role": "user", "content": text})).unwrap();
    let lease = ck_provider::codec::encode::scratch(owner, |e| e.bytes(&message)).unwrap();
    let node = doc.import_json(owner, lease).unwrap();
    let messages = doc.required(doc.root(), "messages").unwrap();
    doc.append(messages, node).unwrap();
}

#[test]
fn continuation_republishes_oversized_text_in_both_turns() {
    let rig = Rig::new();
    let old = "old🦀".repeat(41000);
    let new = "new\n".repeat(68000);
    let instructions = "read this".repeat(2000);
    let request = rig.request(json!({"model":"m","input":old,"instructions":"discard"}));
    let response = rig.stored(Source::AnthropicText, 1024);
    let (_owner, doc, media) = rig.expand(
        json!({"model":"m","input":new,"instructions":instructions}),
        &request,
        &response,
        super::CLAUDE_A,
    );
    assert_eq!(media.entries().count(), 2);
    let messages = doc.required(doc.root(), "messages").unwrap();
    let messages: Vec<_> = doc.children(messages).unwrap().collect();
    for (message, expected) in [
        (messages[0], instructions),
        (messages[1], old),
        (*messages.last().unwrap(), new),
    ] {
        let content = doc.required(message, "content").unwrap();
        assert!(doc.string_is(content, &expected).unwrap());
    }
}
