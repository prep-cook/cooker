#!/usr/bin/env python3
"""Reduce a SourceTables JSON to the members the fallback index reads, then gzip it.

Input: the SourceTables JSON written by AI-gateway's
`services/routing/model-catalog/scripts/build-tables.mjs`. That script runs the pi extension's
`buildSourceTables` over the exactly pinned packages `@opencode-ai/models` and `modelparams`.

Output: `data/source-tables.json.gz`. The `bundled_index_is_generated_from_the_bundled_tables`
test turns it into the static index `data/source-index.rs` (`CK_REGENERATE_SOURCE_INDEX=1`).

The reduction keeps the prices (`cost`) and every member that `indexModelsDev`,
`indexCanonicalModels` and `indexModelparams` read (pi extension
`src/model-metadata.ts:598-824@efd65ed`), in the original key order, which fixes index order.
It drops everything else, so the index built from the reduced tables equals the one built from
the full tables.

Usage: reduce-tables.py <source-tables.json> <output.json.gz>
"""

import gzip
import json
import sys

MODEL_KEYS = ("id", "name", "canonical_model_id", "limit", "modalities", "reasoning_options", "cost")
LIMIT_KEYS = ("context", "input", "output")
MODALITY_KEYS = ("input", "output")
# US dollars per million tokens.
COST_KEYS = ("input", "output", "cache_read", "cache_write")
PARAM_PATHS = {
    "max_completion_tokens",
    "max_tokens",
    "max_output_tokens",
    "context_window",
    "context_length",
    "reasoning_effort",
    "reasoning.effort",
    "output_config.effort",
}


def pick(obj, keys):
    return {k: obj[k] for k in keys if k in obj}


def reduce_cost(cost):
    out = pick(cost, COST_KEYS)
    # The prices above a context size: a list with a size each, or the older single one.
    if isinstance(cost.get("tiers"), list):
        out["tiers"] = [
            {**pick(t, COST_KEYS), "tier": pick(t["tier"], ("size",))}
            for t in cost["tiers"]
            if isinstance(t, dict) and isinstance(t.get("tier"), dict) and t["tier"].get("type", "context") == "context"
        ]
    elif isinstance(cost.get("context_over_200k"), dict):
        out["context_over_200k"] = pick(cost["context_over_200k"], COST_KEYS)
    return out


def reduce_model(raw):
    if not isinstance(raw, dict):
        return raw
    out = pick(raw, MODEL_KEYS)
    if isinstance(out.get("limit"), dict):
        out["limit"] = pick(out["limit"], LIMIT_KEYS)
    if isinstance(out.get("cost"), dict):
        out["cost"] = reduce_cost(out["cost"])
    if isinstance(out.get("modalities"), dict):
        out["modalities"] = pick(out["modalities"], MODALITY_KEYS)
    if isinstance(out.get("reasoning_options"), list):
        out["reasoning_options"] = [
            pick(o, ("type", "values"))
            for o in out["reasoning_options"]
            if isinstance(o, dict) and isinstance(o.get("type"), str) and o["type"].strip() == "effort"
        ]
    return out


def reduce_param(param):
    if not isinstance(param, dict):
        return None
    path = param.get("path")
    if not isinstance(path, str) or path.strip() not in PARAM_PATHS:
        return None
    out = pick(param, ("path", "values", "default"))
    if isinstance(param.get("range"), dict) and "max" in param["range"]:
        out["range"] = {"max": param["range"]["max"]}
    return out


def main(src, dst):
    with open(src, encoding="utf-8") as f:
        tables = json.load(f)
    if tables.get("degraded"):
        sys.exit(f"source tables are degraded: {tables['degraded']}")
    md = tables["modelsDev"]
    providers = {}
    for key, entry in md["providers"].items():
        if not isinstance(entry, dict):
            continue
        reduced = pick(entry, ("name", "models"))
        if isinstance(reduced.get("models"), dict):
            reduced["models"] = {k: reduce_model(v) for k, v in reduced["models"].items()}
        providers[key] = reduced
    models = {k: reduce_model(v) for k, v in md["models"].items()}
    catalog = []
    for raw in tables["modelparams"]["catalog"]:
        if not isinstance(raw, dict):
            continue
        out = pick(raw, ("provider", "authType", "model"))
        if isinstance(raw.get("params"), list):
            out["params"] = [p for p in map(reduce_param, raw["params"]) if p is not None]
        catalog.append(out)
    reduced = {
        "modelsDev": {"providers": providers, "models": models},
        "modelparams": {"catalog": catalog},
        "modelsDevVersion": tables.get("modelsDevVersion"),
        "modelsDevGeneratedAt": tables.get("modelsDevGeneratedAt"),
        "modelparamsVersion": tables.get("modelparamsVersion"),
    }
    data = json.dumps(reduced, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    # mtime=0 keeps the output byte-stable across runs.
    with open(dst, "wb") as f:
        with gzip.GzipFile(fileobj=f, mode="wb", compresslevel=9, mtime=0, filename="") as gz:
            gz.write(data)
    print(json.dumps({"output": dst, "json_bytes": len(data), **{k: reduced[k] for k in ("modelsDevVersion", "modelsDevGeneratedAt", "modelparamsVersion")}}))


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
