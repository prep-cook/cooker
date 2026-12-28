//! Builds the flat index from SourceTables JSON (`indexData`, model-metadata.ts:598-824).
//! Tests and the statics generator use it; the server reads the generated `bundled.rs`.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::{Map, Value};

use super::index::{FIELD_KEYS, FIELD_SPAN_BITS, HitAccess, Index, Kind, NONE, skeleton};
use super::tables::SourceTables;
use super::{Access, Fields, Site};

/// The stored access code `Index` reads back.
fn access_code(access: HitAccess) -> u32 {
    match access {
        HitAccess::Typed(Access::Subscription) => 0,
        HitAccess::Typed(Access::ApiKey) => 1,
        HitAccess::Catalog => 2,
    }
}

/// An owned flat index.
#[derive(Debug, Default)]
pub(crate) struct IndexData {
    text: String,
    spans: Vec<[u32; 2]>,
    span_of: HashMap<String, u32>,
    records: Vec<[u32; 3]>,
    fields: Vec<u32>,
    hits: Vec<[u32; 6]>,
    hit_refs: Vec<u32>,
    segs: Vec<[u32; 4]>,
    /// Whether `name` fields are stored (fixtures); the bundled statics leave them out.
    keep_names: bool,
    seg_by_name: Vec<u32>,
    seg_by_skeleton: Vec<u32>,
    indexes: Vec<[u32; 2]>,
    models_dev: Vec<[u32; 3]>,
    models_dev_providers: Vec<u32>,
    canonical: Vec<[u32; 2]>,
    modelparams: Vec<[u32; 3]>,
    modelparams_providers: Vec<u32>,
    prices: Vec<[u32; 6]>,
}

/// `SegmentIndex` while building: segments in insertion order, holding hit ids.
#[derive(Default)]
struct SegBuild {
    order: Vec<String>,
    hits: HashMap<String, Vec<u32>>,
}

impl SegBuild {
    fn add(&mut self, segment: &str, hit: u32) {
        match self.hits.get_mut(segment) {
            Some(list) => list.push(hit),
            None => {
                self.order.push(segment.to_owned());
                self.hits.insert(segment.to_owned(), vec![hit]);
            }
        }
    }
}

/// A JavaScript object under construction: assigning `undefined` creates the key in its
/// insertion position, and `Object.entries`/`JSON.stringify` later skip it.
#[derive(Default)]
struct JsObject(Vec<(String, Option<Value>)>);

impl JsObject {
    fn set(&mut self, key: &str, value: Option<Value>) {
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key.to_owned(), value)),
        }
    }

    fn into_fields(self) -> Fields {
        self.0.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect()
    }
}

/// `firstString`.
fn first_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `effortValuesToLevels`.
fn effort_values_to_levels(values: Option<&Value>) -> Option<Value> {
    let values = values?.as_array()?;
    Some(Value::Array(
        values
            .iter()
            .map(|v| {
                if v.is_object() {
                    v.clone()
                } else {
                    let mut m = Map::new();
                    m.insert("effort".to_owned(), v.clone());
                    Value::Object(m)
                }
            })
            .collect(),
    ))
}

/// `fieldsFromModelsDevRecord`.
fn fields_from_models_dev(raw: &Map<String, Value>) -> Fields {
    let empty = Map::new();
    let limit = raw.get("limit").and_then(Value::as_object).unwrap_or(&empty);
    let modalities = raw.get("modalities").and_then(Value::as_object).unwrap_or(&empty);
    let mut fields = JsObject::default();
    fields.set("name", first_string(raw.get("name")).map(Value::String));
    fields.set("context_window", limit.get("context").cloned());
    fields.set("max_input_tokens", limit.get("input").cloned());
    fields.set("max_output_tokens", limit.get("output").cloned());
    fields.set("input_modalities", modalities.get("input").cloned());
    fields.set("output_modalities", modalities.get("output").cloned());
    if let Some(options) = raw.get("reasoning_options").and_then(Value::as_array) {
        for option in options {
            if let Some(option) = option.as_object()
                && first_string(option.get("type")).as_deref() == Some("effort")
            {
                fields.set(
                    "supported_reasoning_levels",
                    effort_values_to_levels(option.get("values")),
                );
            }
        }
    }
    fields.into_fields()
}

/// The `cost` of a models.dev record, in US dollars per million tokens, as rows of
/// `prices::Prices`: nothing without a price of both input and output.
fn price_rows(record: u32, raw: &Map<String, Value>) -> Vec<[u32; 6]> {
    let row = |above: u32, cost: &Value| {
        let nanos = |key: &str| Some((cost.get(key)?.as_f64()? * 1000.0).round() as u32);
        let input = nanos("input")?;
        let cached = |key| nanos(key).unwrap_or(u32::MAX);
        Some([
            record,
            above,
            input,
            cached("cache_read"),
            cached("cache_write"),
            nanos("output")?,
        ])
    };
    let Some(cost) = raw.get("cost") else { return Vec::new() };
    let Some(base) = row(0, cost) else { return Vec::new() };
    let mut rows = vec![base];
    match cost.get("tiers").and_then(Value::as_array) {
        Some(tiers) => rows.extend(tiers.iter().filter_map(|tier| {
            let size = tier.pointer("/tier/size")?.as_u64()?;
            row(u32::try_from(size).ok()?, tier)
        })),
        None => rows.extend(cost.get("context_over_200k").and_then(|cost| row(200_000, cost))),
    }
    rows.sort_by_key(|row| row[1]);
    rows
}

/// `fieldsFromModelparams` (the `params` walk of `indexModelparams`).
fn fields_from_modelparams(raw: &Map<String, Value>) -> Fields {
    let mut fields = JsObject::default();
    if let Some(params) = raw.get("params").and_then(Value::as_array) {
        for param in params.iter().filter_map(Value::as_object) {
            let range_max = param
                .get("range")
                .and_then(Value::as_object)
                .and_then(|r| r.get("max"))
                .cloned();
            match first_string(param.get("path")).as_deref() {
                Some("max_completion_tokens" | "max_tokens" | "max_output_tokens") => {
                    fields.set("max_output_tokens", range_max)
                }
                Some("context_window" | "context_length") => fields.set("context_window", range_max),
                Some("reasoning_effort" | "reasoning.effort" | "output_config.effort") => {
                    fields.set(
                        "supported_reasoning_levels",
                        effort_values_to_levels(param.get("values")),
                    );
                    if let Some(default) = param.get("default").filter(|d| d.is_string()) {
                        fields.set("default_reasoning_level", Some(default.clone()));
                    }
                }
                _ => {}
            }
        }
    }
    fields.into_fields()
}

/// The index while building, before it is flattened.
#[derive(Default)]
struct Build {
    data: IndexData,
    /// models.dev provider -> model id -> record, insertion ordered by provider.
    models_dev: Vec<(String, Vec<(String, u32)>)>,
    canonical: Vec<(String, u32)>,
    modelparams: Vec<(String, Vec<(String, u32)>)>,
    seg_models_dev: SegBuild,
    seg_canonical: SegBuild,
    seg_modelparams: SegBuild,
}

fn table<'t, T: Default>(tables: &'t mut Vec<(String, T)>, key: &str) -> &'t mut T {
    let i = match tables.iter().position(|(k, _)| k == key) {
        Some(i) => i,
        None => {
            tables.push((key.to_owned(), T::default()));
            tables.len() - 1
        }
    };
    &mut tables[i].1
}

fn set_entry(table: &mut Vec<(String, u32)>, key: &str, record: u32, overwrite: bool) {
    match table.iter_mut().find(|(k, _)| k == key) {
        Some(slot) if overwrite => slot.1 = record,
        Some(_) => {}
        None => table.push((key.to_owned(), record)),
    }
}

impl IndexData {
    fn span(&mut self, s: &str) -> u32 {
        if let Some(&span) = self.span_of.get(s) {
            return span;
        }
        let span = self.spans.len() as u32;
        self.spans.push([self.text.len() as u32, s.len() as u32]);
        self.text.push_str(s);
        self.span_of.insert(s.to_owned(), span);
        span
    }

    fn opt_span(&mut self, s: Option<&str>) -> u32 {
        s.map_or(NONE, |s| self.span(s))
    }

    fn record(&mut self, model_id: &str, canonical: Option<&str>, fields: &Fields) -> u32 {
        let row = [self.span(model_id), self.opt_span(canonical), self.fields.len() as u32];
        for (key, value) in fields {
            if key == "name" && !self.keep_names {
                continue;
            }
            let code = FIELD_KEYS.iter().position(|k| k == key).expect("a known field key") as u32;
            let span = self.span(&value.to_string());
            assert!(span < 1 << FIELD_SPAN_BITS);
            self.fields.push(code << FIELD_SPAN_BITS | span);
        }
        self.records.push(row);
        (self.records.len() - 1) as u32
    }

    /// Stores one hit and returns its id.
    #[allow(clippy::too_many_arguments)]
    fn hit(
        &mut self,
        site: Site,
        provider: &str,
        access: HitAccess,
        kind: Kind,
        source_id: &str,
        source_key: &str,
        canonical: Option<&str>,
        record: u32,
        unified: bool,
    ) -> u32 {
        let packed = u32::from(site == Site::Modelparams)
            | access_code(access) << 1
            | (kind as u32) << 3
            | u32::from(unified) << 5;
        let row = [
            packed,
            self.span(provider),
            self.span(source_id),
            self.span(source_key),
            self.opt_span(canonical),
            record,
        ];
        self.hits.push(row);
        (self.hits.len() - 1) as u32
    }

    /// `indexData` over SourceTables JSON; `keep_names` keeps the `name` fields, which the
    /// fallback never fills.
    pub fn build(tables: &SourceTables, keep_names: bool) -> Self {
        let mut b = Build::default();
        b.data.keep_names = keep_names;
        b.index_models_dev(&tables.models_dev_providers);
        b.index_canonical(&tables.models_dev_models);
        b.index_modelparams(&tables.modelparams_catalog);
        b.flatten()
    }

    pub fn view(&self) -> Index<'_> {
        Index {
            text: &self.text,
            spans: &self.spans,
            records: &self.records,
            fields: &self.fields,
            hits: &self.hits,
            hit_refs: &self.hit_refs,
            segs: &self.segs,
            seg_by_name: &self.seg_by_name,
            seg_by_skeleton: &self.seg_by_skeleton,
            indexes: &self.indexes,
            models_dev: &self.models_dev,
            models_dev_providers: &self.models_dev_providers,
            canonical: &self.canonical,
            modelparams: &self.modelparams,
            modelparams_providers: &self.modelparams_providers,
            prices: &self.prices,
        }
    }

    /// The flat index as Rust statics (`data/source-index.rs`).
    pub fn to_rust(&self, tables: &SourceTables) -> String {
        let mut out = String::from(
            "// @generated by ck-model-catalog's `bundled_index_is_generated_from_the_bundled_tables` test\n\
             // from data/source-tables.json.gz; do not edit.\n",
        );
        let version = |v: &Option<String>| v.clone().unwrap_or_default();
        let _ = writeln!(
            out,
            "pub const MODELS_DEV_VERSION: &str = {:?};",
            version(&tables.models_dev_version)
        );
        let _ = writeln!(
            out,
            "pub const MODELS_DEV_GENERATED_AT: &str = {:?};",
            version(&tables.models_dev_generated_at)
        );
        let _ = writeln!(
            out,
            "pub const MODELPARAMS_VERSION: &str = {:?};",
            version(&tables.modelparams_version)
        );
        let _ = writeln!(out, "pub static TEXT: &str = {:?};", self.text);
        fn rows<const N: usize>(out: &mut String, name: &str, rows: &[[u32; N]]) {
            let _ = write!(out, "pub static {name}: [[u32; {N}]; {}] = [", rows.len());
            for row in rows {
                out.push('[');
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "{v}");
                }
                out.push_str("],");
            }
            out.push_str("];\n");
        }
        fn list(out: &mut String, name: &str, values: &[u32]) {
            let _ = write!(out, "pub static {name}: [u32; {}] = [", values.len());
            for v in values {
                let _ = write!(out, "{v},");
            }
            out.push_str("];\n");
        }
        rows(&mut out, "SPANS", &self.spans);
        rows(&mut out, "RECORDS", &self.records);
        list(&mut out, "FIELDS", &self.fields);
        rows(&mut out, "HITS", &self.hits);
        list(&mut out, "HIT_REFS", &self.hit_refs);
        rows(&mut out, "SEGS", &self.segs);
        list(&mut out, "SEG_BY_NAME", &self.seg_by_name);
        list(&mut out, "SEG_BY_SKELETON", &self.seg_by_skeleton);
        rows(&mut out, "INDEXES", &self.indexes);
        rows(&mut out, "MODELS_DEV", &self.models_dev);
        list(&mut out, "MODELS_DEV_PROVIDERS", &self.models_dev_providers);
        rows(&mut out, "CANONICAL", &self.canonical);
        rows(&mut out, "MODELPARAMS", &self.modelparams);
        list(&mut out, "MODELPARAMS_PROVIDERS", &self.modelparams_providers);
        rows(&mut out, "PRICES", &self.prices);
        out
    }
}

// JavaScript's `toLowerCase` uses the full Unicode mappings, as `str::to_lowercase` does.
#[allow(clippy::disallowed_methods)]
impl Build {
    fn index_models_dev(&mut self, providers: &Value) {
        let Some(providers) = providers.as_object() else { return };
        for (provider_raw, entry) in providers {
            let Some(models) = entry
                .as_object()
                .and_then(|e| e.get("models"))
                .and_then(Value::as_object)
            else {
                continue;
            };
            let provider = provider_raw.to_lowercase();
            table(&mut self.models_dev, &provider);
            for (key, raw) in models {
                let Some(raw) = raw.as_object() else { continue };
                let canonical = first_string(raw.get("canonical_model_id"));
                let fields = fields_from_models_dev(raw);
                let record = self.data.record(key, canonical.as_deref(), &fields);
                self.data.prices.extend(price_rows(record, raw));
                set_entry(table(&mut self.models_dev, &provider), key, record, true);
                self.models_dev_hit(&provider, record, canonical.as_deref(), key, key);
                if let Some(alias) = first_string(raw.get("id")).filter(|a| a != key) {
                    // Alias hits always exist so a colliding physical key cannot hide the
                    // underlying record; only the literal lookup slot is guarded.
                    let alias_record = self.data.record(&alias, canonical.as_deref(), &fields);
                    self.data.prices.extend(price_rows(alias_record, raw));
                    set_entry(table(&mut self.models_dev, &provider), &alias, alias_record, false);
                    self.models_dev_hit(&provider, alias_record, canonical.as_deref(), key, &alias);
                }
            }
        }
    }

    fn models_dev_hit(
        &mut self,
        provider: &str,
        record: u32,
        canonical: Option<&str>,
        source_key: &str,
        source_id: &str,
    ) {
        let row = self.data.hit(
            Site::ModelsDev,
            provider,
            HitAccess::Catalog,
            Kind::Provider,
            source_id,
            source_key,
            canonical,
            record,
            false,
        );
        self.seg_models_dev.add(super::query_segment(source_id), row);
    }

    fn index_canonical(&mut self, models: &Value) {
        let Some(models) = models.as_object() else { return };
        for (key, raw) in models {
            let Some(raw) = raw.as_object() else { continue };
            let Some(slash) = key.find('/').filter(|s| *s > 0) else {
                continue;
            };
            let record = self.data.record(key, Some(key), &fields_from_models_dev(raw));
            set_entry(&mut self.canonical, key, record, true);
            let row = self.data.hit(
                Site::ModelsDev,
                &key[..slash],
                HitAccess::Catalog,
                Kind::Canonical,
                key,
                key,
                Some(key),
                record,
                true,
            );
            self.seg_canonical.add(super::query_segment(key), row);
        }
    }

    fn index_modelparams(&mut self, catalog: &Value) {
        let Some(catalog) = catalog.as_array() else { return };
        for raw in catalog {
            let Some(raw) = raw.as_object() else { continue };
            let (Some(model_id), Some(provider)) = (first_string(raw.get("model")), first_string(raw.get("provider")))
            else {
                continue;
            };
            let fields = fields_from_modelparams(raw);
            let auth = raw.get("authType").and_then(Value::as_str).unwrap_or("");
            let provider = provider.to_lowercase();
            let key = format!("{provider}|{auth}");
            if table(&mut self.modelparams, &key).iter().any(|(m, _)| *m == model_id) {
                continue;
            }
            let access = Access::parse(auth).map_or(HitAccess::Catalog, HitAccess::Typed);
            let record = self.data.record(&model_id, None, &fields);
            table(&mut self.modelparams, &key).push((model_id.clone(), record));
            let row = self.data.hit(
                Site::Modelparams,
                &provider,
                access,
                Kind::Params,
                &model_id,
                &model_id,
                None,
                record,
                false,
            );
            self.seg_modelparams.add(super::query_segment(&model_id), row);
        }
    }

    fn flatten(mut self) -> IndexData {
        let site = [
            std::mem::take(&mut self.seg_models_dev),
            std::mem::take(&mut self.seg_canonical),
            std::mem::take(&mut self.seg_modelparams),
        ];
        let mut d = self.data;
        for seg in site {
            let first = d.segs.len() as u32;
            for segment in &seg.order {
                let rows = &seg.hits[segment];
                let row = [
                    d.span(segment),
                    d.span(&skeleton(segment)),
                    d.hit_refs.len() as u32,
                    rows.len() as u32,
                ];
                d.hit_refs.extend_from_slice(rows);
                d.segs.push(row);
            }
            let ids: Vec<u32> = (first..d.segs.len() as u32).collect();
            let text = |d: &IndexData, s: u32, col: usize| {
                let [o, l] = d.spans[d.segs[s as usize][col] as usize];
                d.text[o as usize..(o + l) as usize].to_owned()
            };
            let mut by_name = ids.clone();
            by_name.sort_by_cached_key(|&s| text(&d, s, 0));
            let mut by_skeleton = ids;
            by_skeleton.sort_by_cached_key(|&s| (text(&d, s, 1), s));
            d.seg_by_name.extend(by_name);
            d.seg_by_skeleton.extend(by_skeleton);
            d.indexes.push([first, d.segs.len() as u32 - first]);
        }
        let mut models_dev: Vec<(String, String, u32)> = Vec::new();
        let mut md_providers: Vec<String> = Vec::new();
        for (provider, models) in &self.models_dev {
            md_providers.push(provider.clone());
            models_dev.extend(models.iter().map(|(m, r)| (provider.clone(), m.clone(), *r)));
        }
        models_dev.sort();
        d.models_dev = models_dev.iter().map(|(p, m, r)| [d.span(p), d.span(m), *r]).collect();
        md_providers.sort();
        d.models_dev_providers = md_providers.iter().map(|p| d.span(p)).collect();
        let mut canonical = self.canonical.clone();
        canonical.sort();
        d.canonical = canonical.iter().map(|(k, r)| [d.span(k), *r]).collect();
        let mut modelparams: Vec<(String, String, u32)> = Vec::new();
        let mut mp_providers: Vec<String> = Vec::new();
        for (key, models) in &self.modelparams {
            let provider = key.split('|').next().unwrap_or("").to_owned();
            if !mp_providers.contains(&provider) {
                mp_providers.push(provider);
            }
            modelparams.extend(models.iter().map(|(m, r)| (key.clone(), m.clone(), *r)));
        }
        modelparams.sort();
        d.modelparams = modelparams.iter().map(|(k, m, r)| [d.span(k), d.span(m), *r]).collect();
        mp_providers.sort();
        d.modelparams_providers = mp_providers.iter().map(|p| d.span(p)).collect();
        d.span_of = HashMap::new();
        d
    }
}
