const wrapper = new URL("./wrapper.mjs", import.meta.url).href;
export async function resolve(specifier, context, next) {
  const r = await next(specifier, context);
  if (r.url.endsWith("/src/model-metadata.ts") && !context.parentURL?.endsWith("/wrapper.mjs")) {
    process.env.L6M7_REAL = r.url;
    return { url: wrapper, shortCircuit: true };
  }
  return r;
}
