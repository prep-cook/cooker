//! Source records and their last-segment indexes (`indexData`, model-metadata.ts:598-824),
//! stored flat so the bundled snapshot is static data (`bundled.rs`): every string is a
//! span of one text blob, every table a sorted or insertion-ordered `u32` array. Nothing is
//! parsed or allocated at startup; a lookup is a binary search, and the separator/case
//! pass of the internal query reads only the segments that share the query's skeleton.

use serde_json::Value;

use super::{Access, Fields, Site, canon_char, is_separator};

/// "No string" in a span reference.
pub(crate) const NONE: u32 = u32::MAX;

/// Field keys by their 3-bit code in a packed field (`code << 29 | value span`).
pub(crate) const FIELD_KEYS: [&str; 8] = [
    "name",
    "context_window",
    "max_input_tokens",
    "max_output_tokens",
    "input_modalities",
    "output_modalities",
    "supported_reasoning_levels",
    "default_reasoning_level",
];
pub(crate) const FIELD_SPAN_BITS: u32 = 29;

/// Index ids of the three whole-site segment indexes.
pub(crate) const SEG_MODELS_DEV: usize = 0;
pub(crate) const SEG_CANONICAL: usize = 1;
pub(crate) const SEG_MODELPARAMS: usize = 2;

/// A hit's access group: a modelparams auth type, or `catalog` for models.dev records and
/// modelparams records with another auth type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum HitAccess {
    Typed(Access),
    Catalog,
}

impl HitAccess {
    fn as_str(self) -> &'static str {
        match self {
            HitAccess::Typed(a) => a.as_str(),
            HitAccess::Catalog => "catalog",
        }
    }

    /// The stored access code (`index_build` writes it).
    fn from_code(code: u32) -> Self {
        match code {
            0 => HitAccess::Typed(Access::Subscription),
            1 => HitAccess::Typed(Access::ApiKey),
            _ => HitAccess::Catalog,
        }
    }
}

/// Record origin of a hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Provider,
    Canonical,
    Params,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Provider => "provider",
            Kind::Canonical => "canonical",
            Kind::Params => "params",
        }
    }
}

/// `IndexedHit`: one source-record hit of the internal query.
#[derive(Clone, Debug)]
pub(crate) struct Hit<'a> {
    pub site: Site,
    pub provider: &'a str,
    pub access: HitAccess,
    pub kind: Kind,
    /// The full source key or id spelling that matched.
    pub source_id: &'a str,
    pub source_key: &'a str,
    /// 0 exact, 1 separator/case regex, 2 date-stripped.
    pub level: u8,
    pub canonical: Option<&'a str>,
    pub record: u32,
    pub unified: bool,
}

impl Hit<'_> {
    /// The identity `collectHits` dedupes on.
    pub fn identity(&self) -> String {
        format!("{}|{}", self.physical_key(), self.source_id)
    }

    /// The identity without the matched spelling (`selectFromHits`' physical key).
    pub fn physical_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.site.as_str(),
            self.provider,
            self.access.as_str(),
            self.kind.as_str(),
            self.source_key
        )
    }
}

/// `SourceRecord`, as stored: site, provider and key live on the hits that point at it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Record<'a> {
    pub model_id: &'a str,
    pub canonical_model_id: Option<&'a str>,
    /// Packed fields in source order.
    fields: &'a [u32],
    index: Index<'a>,
}

impl Record<'_> {
    pub fn fields(&self) -> Fields {
        self.fields
            .iter()
            .map(|packed| {
                let key = FIELD_KEYS[(packed >> FIELD_SPAN_BITS) as usize];
                let text = self.index.str(packed & ((1 << FIELD_SPAN_BITS) - 1));
                (
                    key.to_owned(),
                    serde_json::from_str(text).expect("index field values are JSON"),
                )
            })
            .collect()
    }

    /// `capabilitySignature`: the fields without `name`, as JSON text.
    pub fn capability_signature(&self) -> String {
        let mut fields = self.fields();
        fields.shift_remove("name");
        Value::Object(fields).to_string()
    }
}

/// The flat index, borrowed from [`IndexData`] or from the generated statics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Index<'a> {
    pub text: &'a str,
    /// `[offset, len]` into `text`.
    pub spans: &'a [[u32; 2]],
    /// `[model id, canonical id | NONE, first field]`; a record's fields run to the next
    /// record's first field.
    pub records: &'a [[u32; 3]],
    /// Packed fields: `key code << 29 | JSON value span`.
    pub fields: &'a [u32],
    /// `[site | access << 1 | kind << 3 | unified << 5, provider, source id, source key,
    /// canonical | NONE, record]`.
    pub hits: &'a [[u32; 6]],
    /// Hit ids, each segment's run in insertion order.
    pub hit_refs: &'a [u32],
    /// `[segment, skeleton, first hit ref, hit count]`, each index's segments in insertion order.
    pub segs: &'a [[u32; 4]],
    /// Per index, its segment ids sorted by segment text (aligned with `segs`).
    pub seg_by_name: &'a [u32],
    /// Per index, its segment ids sorted by (skeleton, insertion order).
    pub seg_by_skeleton: &'a [u32],
    /// `[first segment, segment count]` of the three site indexes.
    pub indexes: &'a [[u32; 2]],
    /// `[provider, model id, record]` sorted by (provider, model id).
    pub models_dev: &'a [[u32; 3]],
    /// models.dev provider spans, sorted.
    pub models_dev_providers: &'a [u32],
    /// `[canonical id, record]` sorted.
    pub canonical: &'a [[u32; 2]],
    /// `[provider|auth, model id, record]` sorted.
    pub modelparams: &'a [[u32; 3]],
    /// modelparams provider spans, sorted.
    pub modelparams_providers: &'a [u32],
    /// List prices of models.dev records (`prices::Prices`), sorted by record, then `above`.
    pub prices: &'a [[u32; 6]],
}

/// `skeleton`: the segment without separators, case-canonicalized. Every key the
/// separator/case query pattern matches has the query's skeleton.
pub(crate) fn skeleton(s: &str) -> String {
    s.chars().filter(|c| !is_separator(*c)).map(canon_char).collect()
}

impl<'a> Index<'a> {
    pub fn str(&self, span: u32) -> &'a str {
        let [offset, len] = self.spans[span as usize];
        &self.text[offset as usize..(offset + len) as usize]
    }

    fn opt(&self, span: u32) -> Option<&'a str> {
        (span != NONE).then(|| self.str(span))
    }

    pub fn record(&self, r: u32) -> Record<'a> {
        let [model_id, canonical, first] = self.records[r as usize];
        let end = self
            .records
            .get(r as usize + 1)
            .map_or(self.fields.len(), |next| next[2] as usize);
        Record {
            model_id: self.str(model_id),
            canonical_model_id: self.opt(canonical),
            fields: &self.fields[first as usize..end],
            index: *self,
        }
    }

    fn hit(&self, row: &[u32; 6], level: u8) -> Hit<'a> {
        let packed = row[0];
        Hit {
            site: if packed & 1 == 0 {
                Site::ModelsDev
            } else {
                Site::Modelparams
            },
            provider: self.str(row[1]),
            access: HitAccess::from_code((packed >> 1) & 3),
            kind: match (packed >> 3) & 3 {
                0 => Kind::Provider,
                1 => Kind::Canonical,
                _ => Kind::Params,
            },
            source_id: self.str(row[2]),
            source_key: self.str(row[3]),
            level,
            canonical: self.opt(row[4]),
            record: row[5],
            unified: (packed >> 5) & 1 == 1,
        }
    }

    fn seg_hits(&self, seg: u32, level: u8) -> impl Iterator<Item = Hit<'a>> + '_ {
        let [_, _, first, count] = self.segs[seg as usize];
        self.hit_refs[first as usize..(first + count) as usize]
            .iter()
            .map(move |&h| self.hit(&self.hits[h as usize], level))
    }

    fn range(&self, index: usize) -> std::ops::Range<usize> {
        let [first, count] = self.indexes[index];
        first as usize..(first + count) as usize
    }

    /// The hits filed under exactly `segment`, at `level`.
    pub fn get(&self, index: usize, segment: &str, level: u8) -> Vec<Hit<'a>> {
        let ids = &self.seg_by_name[self.range(index)];
        match ids.binary_search_by(|&s| self.str(self.segs[s as usize][0]).cmp(segment)) {
            Ok(i) => self.seg_hits(ids[i], level).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Segments of `index` whose skeleton is `skel`, in insertion order.
    pub fn same_skeleton(&self, index: usize, skel: &str) -> impl Iterator<Item = (&'a str, u32)> + '_ {
        let ids = &self.seg_by_skeleton[self.range(index)];
        let key = |s: u32| self.str(self.segs[s as usize][1]);
        let start = ids.partition_point(|&s| key(s) < skel);
        let end = start + ids[start..].partition_point(|&s| key(s) == skel);
        ids[start..end]
            .iter()
            .map(move |&s| (self.str(self.segs[s as usize][0]), s))
    }

    pub fn seg_level_hits(&self, seg: u32, level: u8) -> impl Iterator<Item = Hit<'a>> + '_ {
        self.seg_hits(seg, level)
    }

    fn lookup3(&self, table: &[[u32; 3]], a: &str, b: &str) -> Option<u32> {
        table
            .binary_search_by(|row| (self.str(row[0]), self.str(row[1])).cmp(&(a, b)))
            .ok()
            .map(|i| table[i][2])
    }

    pub fn models_dev_record(&self, provider: &str, model: &str) -> Option<u32> {
        self.lookup3(self.models_dev, provider, model)
    }

    pub fn has_models_dev_provider(&self, provider: &str) -> bool {
        self.models_dev_providers
            .binary_search_by(|&s| self.str(s).cmp(provider))
            .is_ok()
    }

    pub fn canonical_record(&self, id: &str) -> Option<u32> {
        self.canonical
            .binary_search_by(|row| self.str(row[0]).cmp(id))
            .ok()
            .map(|i| self.canonical[i][1])
    }

    /// `key` is `<provider>|<auth>`.
    pub fn modelparams_record(&self, key: &str, model: &str) -> Option<u32> {
        self.lookup3(self.modelparams, key, model)
    }

    pub fn has_modelparams_provider(&self, provider: &str) -> bool {
        self.modelparams_providers
            .binary_search_by(|&s| self.str(s).cmp(provider))
            .is_ok()
    }
}
