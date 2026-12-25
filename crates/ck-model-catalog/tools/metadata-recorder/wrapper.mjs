// Re-exports the real module; compileCatalog records every call and its outcome.
import { writeFileSync } from "node:fs";
import * as real from "/home/xz/Code/ai/openai-api-pi-extension/src/model-metadata.ts";
export * from "/home/xz/Code/ai/openai-api-pi-extension/src/model-metadata.ts";
const vectors = [];
const SELF = { context_window: 1, name: "self-name", supported_reasoning_levels: [] };
const view = (m) => ({
  publicId: m.publicId,
  matchedRules: m.matchedRules,
  plan: m.plan.map((n) => (n.kind === "record" ? { record: n.keyword } : { entry: n.entry.entry, fields: n.entry.fields, canonical: n.entry.canonical ?? null })),
  unresolved: m.unresolved,
  canonical: m.canonical ?? null,
  skipped: (m.skippedEntries ?? []).map((s) => [s.entry, s.reason]),
  overridePatches: m.overridePatches,
  resolved: real.resolveChainFields(m, { "@self": () => SELF }),
});
export function compileCatalog(config, publicIds, tables, ruleMatches) {
  const input = { config: { chain: config.chain, models: config.models, recordSources: config.recordSources }, publicIds, tables, ruleMatches };
  try {
    const out = real.compileCatalog(config, publicIds, tables, ruleMatches);
    vectors.push({ ...input, models: out.models.map(view) });
    return out;
  } catch (e) {
    vectors.push({ ...input, error: String(e?.message ?? e) });
    throw e;
  }
}
process.on("exit", () => writeFileSync(process.env.L6M7_OUT, JSON.stringify(vectors)));
