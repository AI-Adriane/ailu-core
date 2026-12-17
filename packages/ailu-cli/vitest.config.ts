import { fileURLToPath } from "node:url";

import { configDefaults, defineConfig } from "vitest/config";

export default defineConfig({
  test: {
    environment: "node",
    // Vitest 4 no longer excludes dist/ by default; the compiled test copies there must not run.
    exclude: [...configDefaults.exclude, "**/dist/**"]
  },
  resolve: {
    // compileGraphFile calls graph-core's validateGraph; resolve it to source so the tests do not
    // need graph-core's dist/ (the root coverage run does not build it).
    alias: {
      "@ailu-ai/graph-core": fileURLToPath(new URL("../graph-core/src/index.ts", import.meta.url))
    }
  }
});
