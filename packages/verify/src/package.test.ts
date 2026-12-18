import { execFileSync, spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

// Packs the package the way it is published and installs the tarball outside the workspace, so
// these checks read the published package.json (main, exports, bin) and not the sources.
const packageDir = fileURLToPath(new URL("..", import.meta.url));
const graphSdkDir = fileURLToPath(new URL("../../graph-sdk", import.meta.url));
let installDir = "";

beforeAll(() => {
  installDir = mkdtempSync(join(tmpdir(), "ailu-verify-pack-"));
  execFileSync("pnpm", ["run", "build"], { cwd: packageDir });
  // pnpm pack rewrites `workspace:*` to the workspace version, as a publish does.
  execFileSync("pnpm", ["pack", "--pack-destination", installDir], { cwd: packageDir });
  const tarball = readdirSync(installDir).find((name) => name.endsWith(".tgz"));
  if (tarball === undefined) throw new Error(`pnpm pack wrote no .tgz to ${installDir}`);
  writeFileSync(
    join(installDir, "package.json"),
    JSON.stringify({
      private: true,
      dependencies: { "@ailu-ai/verify": `file:./${tarball}` },
      // Offline install: graph-sdk links to the built workspace copy instead of the registry.
      overrides: { "@ailu-ai/graph-sdk": `file:${graphSdkDir}` }
    })
  );
  execFileSync("npm", ["install", "--offline", "--no-audit", "--no-fund", "--ignore-scripts"], {
    cwd: installDir
  });
}, 120_000);

afterAll(() => rmSync(installDir, { recursive: true, force: true }));

describe("installed @ailu-ai/verify package", () => {
  // The deep path is the only import that resolved in 3.0.0, before main and exports existed.
  it.each(["@ailu-ai/verify", "@ailu-ai/verify/dist/index.js"])(
    "imports verifyCapsule from %s",
    (specifier) => {
      const run = spawnSync(
        process.execPath,
        [
          "--input-type=module",
          "-e",
          `import { verifyCapsule } from "${specifier}"; console.log(typeof verifyCapsule);`
        ],
        { cwd: installDir, encoding: "utf8" }
      );
      expect(run.stderr).toBe("");
      expect(run.status).toBe(0);
      expect(run.stdout.trim()).toBe("function");
    }
  );

  // Tools read the version from package.json, which resolved in 3.0.0 too.
  it("exposes package.json", () => {
    const run = spawnSync(
      process.execPath,
      [
        "--input-type=module",
        "-e",
        'import pkg from "@ailu-ai/verify/package.json" with { type: "json" }; console.log(pkg.name);'
      ],
      { cwd: installDir, encoding: "utf8" }
    );
    expect(run.stderr).toBe("");
    expect(run.status).toBe(0);
    expect(run.stdout.trim()).toBe("@ailu-ai/verify");
  });

  it("links the ailu-verify bin", () => {
    const run = spawnSync(join(installDir, "node_modules", ".bin", "ailu-verify"), [], {
      encoding: "utf8"
    });
    expect(run.stderr).toContain("Usage: ailu-verify");
    expect(run.status).toBe(2);
  });
});
