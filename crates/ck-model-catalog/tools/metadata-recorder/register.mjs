// Records every compileCatalog call of the pi extension's own test suite as replay vectors
// (tests/data/metadata-extension-vectors.json.gz). wrapper.mjs imports the extension from
// ~/Code/ai/openai-api-pi-extension (efd65ed); edit its two import paths for another checkout.
// Usage, from the extension checkout:
//   L6M7_OUT=/var/tmp/vectors.json node --import <this dir>/register.mjs tests/model-metadata.test.ts
//   gzip -9n -c /var/tmp/vectors.json > tests/data/metadata-extension-vectors.json.gz
// Redirects imports of the extension's src/model-metadata.ts to a recording wrapper.
import { register } from "node:module";
register("./hooks.mjs", import.meta.url);
