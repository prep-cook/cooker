// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/codec/chat/request_records.rs (its test
// module: it parses with the client-side `Ingress`, now in this crate, and reads back with
// ck-provider's `read_request`)
use ck_provider::codec::chat::request::{ChatCapability, read_request};
use ck_provider::codec::{
    Operation, RequestIngress,
    event::{Direction, Identity, LocalId},
    provenance::COMPARED,
};
use ck_translate::chat::request::Ingress;

/// Resolving each field's parent through objects with n members compares a bounded number
/// of names per field, rather than scanning the members before it.
#[test]
fn object_valued_metadata_keys_resolve_in_linear_comparisons() {
    let n = 4000;
    let keys: Vec<_> = (0..n).map(|i| format!(r#""k{i}":{{"a":1}}"#)).collect();
    let input = format!(
        r#"{{"model":"m","metadata":{{{}}},"messages":[{{"role":"user","content":"hi"}}]}}"#,
        keys.join(",")
    );
    let directory = std::env::temp_dir().join(format!("ck-records-members-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.workers = 1;
    let mut store =
        ck_stream::Store::with_clock(config, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let mut owner = store.create().unwrap();
    let identity = Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction: Direction::Request,
    };
    let mut ingress = Ingress::new(&mut owner, &store, identity, Operation::Generate, 1 << 30).unwrap();
    ingress.advance(&mut owner, input.as_bytes()).unwrap();
    ingress.finish(&mut owner, &ChatCapability).unwrap();
    drop(ingress);
    let mut reader = store.reader(owner.id(), 0).unwrap();
    let before = COMPARED.with(|compared| compared.get());
    let (doc, _) = read_request(&mut owner, &mut reader).unwrap();
    let compared = COMPARED.with(|compared| compared.get()) - before;
    assert!(compared <= 4 * n, "{compared} name comparisons for {n} keys");
    let metadata = doc.required(doc.root(), "metadata").unwrap();
    assert_eq!(doc.children(metadata).unwrap().count(), n);
    drop((doc, reader, owner));
    store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}
