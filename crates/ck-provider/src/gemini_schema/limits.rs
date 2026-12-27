//! The limits that keep one schema from exhausting the process, and what a schema past
//! them becomes.

use super::*;

/// The deepest JSON nesting the passes recurse into, and the deepest a chain of
/// definitions expands. Real schemas nest a few dozen levels.
pub(super) const MAX_SCHEMA_DEPTH: usize = 4096;

/// Deeper than this, recursion leaves the caller's stack (a 2 MiB async worker).
const SHALLOW_SCHEMA_DEPTH: usize = 128;

/// The passes hold one path per match, so a long name above many keywords is held once
/// per keyword. Real schemas total well under 1 MiB of paths.
const MAX_SCHEMA_PATH_BYTES: usize = 64 << 20;

/// The nodes times bytes that cleaning the schemas of one request may cost: the passes
/// re-read the document for each match. The dearest keyword, `enum`, is at most half of
/// the nodes and takes about 8 reads of half the document on average, which is 2 bytes
/// read per unit. The limit is then 2^31 * 2 = 4.3e9 bytes, 2 to 4 s at 1 to 2 GB/s.
///
/// 128 tools of 8 KiB and 250 nodes cost 128 * 8,192 * 250 = 2.6e8, and one of 200 KB
/// with 500 properties and 2,000 nodes costs 4e8. A schema whose short definitions fill
/// the inlining budget costs 2.0e9 (6,002 nodes, 339,296 bytes), so the limit is no lower.
const MAX_SCHEMA_WORK: u64 = 1 << 31;

/// The hint text one schema may quote from itself. Without it, the escapes of JSON quoted
/// in the descriptions of nested unions and type lists double at each level.
const MAX_QUOTED_BYTES: usize = 64 << 10;

/// The subschemas the passes may copy within one schema. Without it, branches lifted out
/// of nested conditionals double at each level. A definition that inlining expands may be
/// copied once more, so this is the inlining budget.
const MAX_COPIED_BYTES: usize = MAX_INLINED_SCHEMA_BYTES;

/// What cleaning the schemas of one request may still cost. Every schema of the request
/// is cleaned with the same one.
pub struct SchemaWork(u64);

impl Default for SchemaWork {
    fn default() -> Self {
        Self(MAX_SCHEMA_WORK)
    }
}

/// A schema that cannot be cleaned within the limits.
#[derive(Debug)]
pub(super) struct OverLimit;

/// What the passes may still add to one schema, and its size so far: what one pass adds,
/// the later ones read again for each match.
pub(super) struct Allowance<'a> {
    work: &'a mut SchemaWork,
    nodes: u64,
    bytes: u64,
    path_bytes: usize,
    quoted: usize,
    copied: usize,
}

impl<'a> Allowance<'a> {
    /// Takes the cost of cleaning `json` from `work`.
    pub(super) fn new(json: &[u8], work: &'a mut SchemaWork) -> Result<Self, OverLimit> {
        let bytes = json.len() as u64;
        let (nodes, path_bytes) = measure(json, 0, work.0 / bytes.max(1), MAX_SCHEMA_PATH_BYTES)?;
        work.0 -= nodes * bytes;
        Ok(Self {
            work,
            nodes,
            bytes,
            path_bytes: MAX_SCHEMA_PATH_BYTES - path_bytes,
            quoted: MAX_QUOTED_BYTES,
            copied: MAX_COPIED_BYTES,
        })
    }

    /// Whether a hint may quote `bytes`; one that may not is left out.
    pub(super) fn quote(&mut self, bytes: usize) -> bool {
        let Some(left) = self.quoted.checked_sub(bytes) else {
            return false;
        };
        if self.grow(0, bytes).is_err() {
            return false;
        }
        self.quoted = left;
        true
    }

    /// Takes a copy of the subschema `value` to `key` under `parent`. A schema without the
    /// copy would mean something else, so one that does not fit gives up the whole schema.
    pub(super) fn copy(&mut self, parent: &[u8], key: &[u8], value: &[u8]) -> Result<(), OverLimit> {
        let bytes = key.len() + value.len();
        self.copied = self.copied.checked_sub(bytes).ok_or(OverLimit)?;
        let (nodes, path_bytes) = measure(value, parent.len() + key.len(), u64::MAX, self.path_bytes)?;
        self.path_bytes -= path_bytes;
        self.grow(nodes + 1, bytes)
    }

    /// Takes the difference that `nodes` and `bytes` more make to nodes times bytes.
    fn grow(&mut self, nodes: u64, bytes: usize) -> Result<(), OverLimit> {
        let bytes = bytes as u64;
        let cost = self.nodes * bytes + nodes * (self.bytes + bytes);
        self.work.0 = self.work.0.checked_sub(cost).ok_or(OverLimit)?;
        self.nodes += nodes;
        self.bytes += bytes;
        Ok(())
    }
}

/// The deepest container nesting of `json`, counted without recursion.
pub(super) fn nesting_depth(json: &[u8]) -> usize {
    let (mut depth, mut deepest, mut in_string, mut escaped) = (0usize, 0, false, false);
    for &c in json {
        if in_string {
            in_string = escaped || c != b'"';
            escaped = !escaped && c == b'\\';
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// Runs `f` on a scoped thread with Go's maximum goroutine stack (1 GiB, reserved, not
/// committed) when `schema` nests deeply or holds a `"$ref"`. Inlining nests each expansion
/// inside its reference, so a chain of definitions in a shallow input expands to thousands
/// of levels, and the passes recurse per level like Go's, whose stacks grow. Cost: one
/// thread spawn per such schema.
pub(super) fn on_deep_stack<T: Send>(schema: &[u8], depth: usize, f: impl FnOnce() -> T + Send) -> T {
    if depth <= SHALLOW_SCHEMA_DEPTH && !contains_seq(schema, br#""$ref""#) {
        return f();
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("schema-clean".into())
            .stack_size(1 << 30)
            .spawn_scoped(scope, f)
            .expect("spawn the schema cleaning thread");
        handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The nodes and path bytes that `walk_fields` would list for `json` under a path of
/// `prefix` bytes, counted without building a path.
fn measure(json: &[u8], prefix: usize, max_nodes: u64, max_path_bytes: usize) -> Result<(u64, usize), OverLimit> {
    let (mut nodes, mut path_bytes) = (0u64, 0usize);
    // Each value with the length of its path and whether it maps names to subschemas.
    let mut stack = vec![(gj::parse(json), prefix, false)];
    while let Some((value, prefix, names)) = stack.pop() {
        value.each(|key, child| {
            let key = key.bytes();
            let length = prefix + escape_key(&key).len() + 1;
            nodes += 1;
            path_bytes += length;
            if child.kind == Kind::Json && (names || !is_literal_value_keyword(&key)) {
                stack.push((child, length, !names && is_name_map(&key)));
            }
            nodes <= max_nodes && path_bytes <= max_path_bytes
        });
        if nodes > max_nodes || path_bytes > max_path_bytes {
            return Err(OverLimit);
        }
    }
    Ok((nodes, path_bytes))
}

/// What a schema past the limits becomes: as a reference past the inlining budget does,
/// it keeps its type. The `{"schema": ...}` carrier stays around it.
pub(super) fn degraded(schema: &[u8]) -> Vec<u8> {
    let root = gj::parse(schema);
    match root.map().as_slice() {
        [(key, inner)] if key.as_slice() == b"schema" && inner.is_object() => {
            [&br#"{"schema":"#[..], &type_only(inner), b"}"].concat()
        }
        _ => type_only(&root),
    }
}

fn type_only(schema: &Res<'_>) -> Vec<u8> {
    let declared = schema.get("type");
    if declared.kind == Kind::String && declared.raw().len() <= MAX_FALLBACK_TYPE_BYTES {
        [&br#"{"type":"#[..], declared.raw(), b"}"].concat()
    } else {
        br#"{"type":"object"}"#.to_vec()
    }
}
