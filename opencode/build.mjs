// Bundle the SDK's tool helper and its validator. OpenCode loads this file
// directly, even in projects without a package.json or an npm installation.
import { build } from "esbuild"
import { readFile, writeFile } from "node:fs/promises"
import { fileURLToPath } from "node:url"

const root = new URL("./", import.meta.url)
const target = new URL("rust-rag.js", root)
const license = (await readFile(new URL("node_modules/zod/LICENSE", root), "utf8")).replaceAll("\r\n", "\n")
const result = await build({
  absWorkingDir: fileURLToPath(root),
  entryPoints: ["rust-rag.ts"],
  bundle: true,
  format: "esm",
  platform: "node",
  target: "es2022",
  minify: true,
  charset: "utf8",
  metafile: true,
  write: false,
  banner: { js: `// Rust RAG for OpenCode. Generated from rust-rag.ts by npm run build.
/*! @opencode-ai/plugin and Zod
Copyright (c) 2025 opencode
${license.trim()}
*/` },
})
for (const output of Object.values(result.metafile.outputs)) {
  for (const { path } of output.imports) {
    if (!path.startsWith("node:")) throw new Error(`Unexpected runtime dependency: ${path}`)
  }
}
const bundle = result.outputFiles[0].contents
if (process.argv.includes("--check")) {
  if (!(await readFile(target)).equals(bundle)) {
    throw new Error("OpenCode bundle is stale. Run npm run build in opencode/.")
  }
} else {
  await writeFile(target, bundle)
}
