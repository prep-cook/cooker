// Differential golden: the extension's own compileCatalog/resolveChainFields over the FULL
// AI-gateway tables, for every static registry id plus synthetic query shapes.
// Usage: node metadata-golden.mjs <ext-src-dir> <source-tables.json> <models.json> <out.json>
// (source-tables.json is AI-gateway's build-tables.mjs output; gzip -9n the result into
// tests/data/metadata-golden.json.gz).
import { readFileSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
const [extSrc, tablesPath, modelsPath, out] = process.argv.slice(2);
const mm = await import(pathToFileURL(`${extSrc}/model-metadata.ts`).href);
const tables = JSON.parse(readFileSync(tablesPath, "utf8"));
const registry = JSON.parse(readFileSync(modelsPath, "utf8"));
const ids = new Set();
for (const list of Object.values(registry)) for (const m of list) ids.add(m.id);
for (const extra of [
  "team/claude-sonnet-4.5", "GPT-5", "gpt_5_mini", "claude-opus-4-1-20250805", "kimi-k2-0905",
  "glm-4.6", "deepseek-r1", "qwen3-coder", "gpt-oss-120b", "unknown-model-xyz", "gemini-2.5-pro-2025-06-17",
  "grok-4", "o3", "o4-mini", "llama-3.3-70b", "mistral-large", "a--b", "---",
]) ids.add(extra);
const publicIds = [...ids].sort();
const chains = {
  default: undefined,
  explicit: ["models.dev/anthropic/api_key", "modelparams.dev/openai/api_key", "@self", "models.dev/openrouter/api_key"],
  literal: ["models.dev/@creator/api_key/gpt-5", "models.dev/openai/api_key/gpt-4o", "modelparams.dev/@creator/subscription"],
};
const result = {};
for (const [name, chain] of Object.entries(chains)) {
  const config = { chain, warnings: [] };
  const models = [];
  for (const publicId of publicIds) {
    let compiled;
    try {
      compiled = mm.compileCatalog(config, [publicId], tables);
    } catch (e) {
      models.push({ publicId, error: String(e.message ?? e) });
      continue;
    }
    const m = compiled.models[0];
    const row = { context_window: 1, name: "self-name" };
    models.push({
      publicId,
      plan: m.plan.map((n) => (n.kind === "record" ? { record: n.keyword } : { entry: n.entry.entry, fields: n.entry.fields, canonical: n.entry.canonical ?? null })),
      unresolved: m.unresolved,
      canonical: m.canonical ?? null,
      skipped: (m.skippedEntries ?? []).map((s) => [s.entry, s.reason]),
      resolved: mm.resolveChainFields(m, { "@self": () => row }),
    });
  }
  result[name] = { chain: chain ?? mm.DEFAULT_CHAIN, models };
}
writeFileSync(out, JSON.stringify(result));
console.log(JSON.stringify({ ids: publicIds.length, errors: Object.values(result).flatMap((r) => r.models.filter((m) => m.error)).length }));
