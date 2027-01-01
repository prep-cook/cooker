//! Continuation expansion: one expanded canonical request, published as the
//! request records of a fresh stream, from the stored turn and the client's new request.
//!
//! The expanded request keeps the new request's options, tools and instructions. Its messages
//! are, in order: the new instructions, the stored request's messages without its instructions,
//! the stored response's output projected by [`super::project`], and the new input. The
//! continuation itself goes: no `previous_response_id`, and `store: false` upstream. A
//! compaction item in the result truncates the history before it ([`super::truncate`]).
//!
//! The records are trusted canonical records, so `codec::chat::request::read_request` rebuilds
//! the same document, provenance tags and bindings included, for every attempt and for resume.
use ck_provider::codec::{
    Error, OwnedRequest, RequestView, Result,
    document::{Document, Value},
    encode,
    event::{Identity, LocalId},
    media::{Encoding, Registry},
    provenance::{self, Producer},
    table::Table,
};
use ck_stream::{Reader, Writer};

/// A stored turn: stream handles and readers from the start of its request and response
/// streams, and the account that produced the response.
pub struct Stored<'a> {
    pub request: (&'a Writer, &'a mut Reader),
    pub response: (&'a Writer, &'a mut Reader),
    pub producer: Producer<'a>,
    pub answer: LocalId,
}

/// Publishes the expansion of `new` over `stored` into `target`, a fresh request stream, as
/// request records ending with `done`. `identity` is the exchange's request identity.
///
/// Binary payloads cannot cross streams. Text is copied through the canonical document.
pub fn expand(target: &mut Writer, identity: Identity, new: OwnedRequest, stored: Stored<'_>) -> Result<()> {
    let operation = new.operation;
    let (mut doc, earlier) = documents(target, new, stored.request)?;
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    let earlier_x = doc.required(earlier, "x_ck")?;
    provenance::restore_bindings(&mut doc)?;
    provenance::restore_bindings_from(&mut doc, earlier, earlier_x)?;

    let messages = doc.required(root, "messages")?;
    // Each turn numbers its replay entries in its own list; name them by node before the lists
    // merge, then number them again in the final message order.
    let mut named = Table::new(target)?;
    replayed(target, &doc, doc.children(messages)?, x, &mut named)?;
    let stored_messages = doc.children(doc.required(earlier, "messages")?)?;
    replayed(target, &doc, stored_messages, earlier_x, &mut named)?;
    let original = doc.member(x, "original")?;
    let mut input = Table::new(target)?;
    for _ in 0..doc.children(messages)?.count() {
        let message = doc.node(messages)?.first.ok_or(Error::Schema)?;
        doc.detach(messages, message)?;
        if matches!(original, Some(list) if marked(&doc, list, message)?) {
            doc.append(messages, message)?;
        } else {
            input.push(message)?;
        }
    }
    adopt(&mut doc, earlier, earlier_x, x, messages)?;
    let before = doc.children(messages)?.count();
    let (response, reader) = stored.response;
    let mut decoder = response.decoder_for(target)?;
    super::project(target, &mut doc, &mut decoder, reader, stored.producer, stored.answer)?;
    replayed(target, &doc, doc.children(messages)?.skip(before), x, &mut named)?;
    let first_new = input.first().copied();
    for &message in input.iter() {
        doc.append(messages, message)?;
    }
    drop(input);
    renumber(target, &mut doc, x, messages, &named)?;
    drop(named);

    doc.remove(x, "session")?;
    match doc.member(root, "store")? {
        Some(store) => doc.replace(store, Value::Bool(false))?,
        None => {
            doc.set(root, "store", Value::Bool(false))?;
        }
    }
    super::truncate(target, &mut doc)?;
    doc.remove(x, "native_input_start")?;
    if let Some(first) = first_new
        && let Some(position) = doc.children(messages)?.position(|item| item == first)
    {
        doc.set(x, "native_input_start", Value::Unsigned(position as u64))?;
    }
    refresh_bindings(target, &mut doc, x)?;
    let media = Registry::new(target)?;
    crate::request_records::publish(
        target,
        identity,
        RequestView {
            document: &doc,
            media: &media,
            operation,
        },
    )
}

fn refresh_bindings(target: &mut Writer, doc: &mut Document, x: usize) -> Result<()> {
    for list in provenance::bound_lists(doc, x)?.into_iter().flatten() {
        let mut next = doc.node(list)?.first;
        while let Some(entry) = next {
            next = doc.node(entry)?.next;
            doc.remove(entry, "binding")?;
            doc.remove(entry, "carrier")?;
        }
    }
    provenance::bindings(doc, target)
}

/// Appends `(part, entry)` for every content part of `messages` that names an entry of `replay`
/// by its `replay_index`.
fn replayed(
    owner: &mut Writer,
    doc: &Document,
    messages: impl Iterator<Item = usize>,
    x: usize,
    out: &mut Table<(usize, usize)>,
) -> Result<()> {
    let mut entries = Table::new(owner)?;
    if let Some(list) = doc.member(x, "replay")? {
        for entry in doc.children(list)? {
            entries.push(entry)?;
        }
    }
    for message in messages {
        let Some(content) = doc.member(message, "content")? else {
            continue;
        };
        for part in doc.children(content)? {
            if !matches!(doc.node(part)?.value, Value::Object) {
                continue;
            }
            if let Some(index) = doc.member(part, "replay_index")? {
                let index = usize::try_from(doc.unsigned(index)?).map_err(|_| Error::Schema)?;
                out.push((part, *entries.get(index).ok_or(Error::Schema)?))?;
            }
        }
    }
    Ok(())
}

/// Orders `x_ck.replay` by the final position of the message each entry describes, keeping the
/// order within a message, and points every part in `named` at its entry's new position. The
/// request egress walks the entries once in increasing order and checks each one's binding.
fn renumber(owner: &mut Writer, doc: &mut Document, x: usize, messages: usize, named: &[(usize, usize)]) -> Result<()> {
    let Some(replay) = doc.member(x, "replay")? else {
        return Ok(());
    };
    let mut positions = Table::new(owner)?;
    for (i, message) in doc.children(messages)?.enumerate() {
        positions.push((message, i))?;
    }
    positions.sort_unstable();
    let mut entries = Table::new(owner)?;
    while let Some(entry) = doc.node(replay)?.first {
        let mut key = usize::MAX;
        if let Some((mut node, _)) = doc.origin(entry)? {
            while let Some(parent) = doc.node(node)?.parent {
                if parent == messages {
                    if let Ok(i) = positions.binary_search_by_key(&node, |&(message, _)| message) {
                        key = positions[i].1;
                    }
                    break;
                }
                node = parent;
            }
        }
        // The old ordinal preserves ties without a separate allocation for a stable sort.
        entries.push((key, entries.len(), entry))?;
        doc.detach(replay, entry)?;
    }
    drop(positions);
    entries.sort_unstable();
    for (i, item) in entries.iter_mut().enumerate() {
        doc.append(replay, item.2)?;
        item.1 = i;
    }
    entries.sort_unstable_by_key(|item| item.2);
    let mut links = Table::new(owner)?;
    for &(part, entry) in named {
        match entries.binary_search_by_key(&entry, |item| item.2) {
            Ok(i) => {
                let field = doc.required(part, "replay_index")?;
                doc.replace(field, Value::Unsigned(entries[i].1 as u64))?;
            }
            // A part of the stored instructions left with its message.
            Err(_) if !provenance::attached(doc, part, &mut links)? => {}
            Err(_) => return Err(Error::Schema),
        }
    }
    Ok(())
}

/// Rebuild the two inputs in the new exchange. Release each source document before
/// decoding the next so they cannot compete for the shared budget across exchanges.
fn documents(
    target: &mut Writer,
    new: OwnedRequest,
    (request, records): (&Writer, &mut Reader),
) -> Result<(Document, usize)> {
    let copy = |owner: &mut Writer, doc: Document, media: Registry| {
        if media.entries().any(|entry| !matches!(entry.encoding, Encoding::Utf8)) {
            return Err(Error::Unsupported);
        }
        encode::scratch(owner, |e| doc.write(doc.root(), e))
    };
    let current = copy(target, new.document, new.media)?;
    let mut decoder = request.decoder_for(target)?;
    let (previous, media) = ck_provider::codec::chat::request::read_request(&mut decoder, records)?;
    let previous = copy(target, previous, media)?;
    let mut doc = Document::streaming(target)?;
    let root = doc.import_json(target, current)?;
    doc.transplant(doc.root(), root)?;
    let earlier = doc.import_json(target, previous)?;
    Ok((doc, earlier))
}

/// Whether the developer message `message` carries the Responses `instructions`, as the
/// `x_ck.original` list `original` records it.
fn marked(doc: &Document, original: usize, message: usize) -> Result<bool> {
    for entry in doc.origins(message)? {
        if doc.node(entry)?.parent != Some(original) {
            continue;
        }
        let Some(pointer) = doc.member(entry, "pointer")? else {
            continue;
        };
        let Value::String(text) = doc.node(pointer)?.value else {
            return Err(Error::Schema);
        };
        if doc.name_is(doc.pointer_name(text)?, "instructions")? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Moves the stored request's messages, without its instructions, to the end of `messages`,
/// with every provenance entry bound inside them into the same list of `x`. Entries bound
/// elsewhere in the stored request (its tools, its options) are discarded.
fn adopt(doc: &mut Document, earlier: usize, earlier_x: usize, x: usize, messages: usize) -> Result<()> {
    let from = doc.required(earlier, "messages")?;
    let original = doc.member(earlier_x, "original")?;
    // Move messages first. Their new parent identifies the entries that go with them.
    while let Some(message) = doc.node(from)?.first {
        doc.detach(from, message)?;
        if !matches!(original, Some(list) if marked(doc, list, message)?) {
            doc.append(messages, message)?;
        }
    }
    let lists = provenance::bound_lists(doc, earlier_x)?;
    for (slot, list) in lists.into_iter().enumerate() {
        let Some(list) = list else {
            continue;
        };
        while let Some(entry) = doc.node(list)?.first {
            doc.detach(list, entry)?;
            if let Some((node, _)) = doc.origin(entry)?
                && within(doc, node, messages)?
            {
                let target = target_list(doc, x, slot)?;
                doc.append(target, entry)?;
            }
        }
    }
    Ok(())
}

fn within(doc: &Document, mut node: usize, messages: usize) -> Result<bool> {
    while let Some(parent) = doc.node(node)?.parent {
        if parent == messages {
            return Ok(true);
        }
        node = parent;
    }
    Ok(false)
}

/// The list of `x` matching slot `slot` of [`provenance::bound_lists`], created on first use.
fn target_list(doc: &mut Document, x: usize, slot: usize) -> Result<usize> {
    match provenance::BOUND_LISTS.get(slot) {
        Some(&key) => match doc.member(x, key)? {
            Some(list) => Ok(list),
            None => doc.set(x, key, Value::Array),
        },
        None => {
            let (provider, key) = provenance::ISOLATED_LISTS[slot - provenance::BOUND_LISTS.len()];
            provenance::isolated_list(doc, provider, key)
        }
    }
}
