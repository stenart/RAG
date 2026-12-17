import assert from "node:assert/strict"
import { mkdtemp, realpath, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join, parse } from "node:path"
import { test, type TestContext } from "node:test"
import { tool, type PluginInput, type ToolContext } from "@opencode-ai/plugin"
import RustRag from "../rust-rag.ts"

async function setup(t: TestContext, enableIndex = false) {
  const directory = await realpath(await mkdtemp(join(tmpdir(), "rust rag ")))
  t.after(() => rm(directory, { recursive: true, force: true }))
  const binary = join(directory, "mock CLI")
  await writeFile(join(directory, "rag.toml"), "")
  if (enableIndex) await writeFile(join(directory, "custom config.toml"), "")
  // The executable captures the exact argument vector on the other side of execFile.
  await writeFile(binary, `#!/usr/bin/env node
const argv = process.argv.slice(2)
if (argv.at(-2) === "trust") console.log(JSON.stringify({trusted:true, revision:"b".repeat(64)}))
else switch (argv.at(-1)) {
  case "fail": console.error("index missing"); process.exit(1)
  case "invalid": console.log("invalid JSON"); break
  case "oversized": console.log("a".repeat(1024 * 1024)); break
  default: console.log(JSON.stringify({ cwd: process.cwd(), argv }))
}
`, { mode: 0o700 })

  const controller = new AbortController()
  const context = { abort: controller.signal } as ToolContext
  const env = process.env
  try {
    process.env = { ...env, RUST_RAG_BIN: binary }
    const worktree = enableIndex ? parse(directory).root : directory
    if (enableIndex) {
      process.env.RUST_RAG_ENABLE_INDEX = "1"
      process.env.RUST_RAG_CONFIG = "custom config.toml"
    } else {
      delete process.env.RUST_RAG_ENABLE_INDEX
      delete process.env.RUST_RAG_CONFIG
    }
    const hooks = await RustRag({
      directory: enableIndex ? directory : join(directory, "subdirectory"),
      worktree,
    } as PluginInput)
    assert.ok(hooks.tool)
    return { tools: hooks.tool, context, controller, directory }
  } finally {
    process.env = env
  }
}

test("registers three read tools and validates queries through the plugin SDK", async (t) => {
  const { tools } = await setup(t)
  assert.deepEqual(Object.keys(tools).sort(), ["rag_ask", "rag_search", "rag_status"])
  const args = tool.schema.object(tools.rag_search.args)
  assert.ok(args.safeParse({ query: "needle" }).success)
  assert.ok(args.safeParse({ query: "needle".repeat(3000) }).success)
  assert.ok(!args.safeParse({ query: "   " }).success)
  for (const top_k of [-2, 0, 0.1, 51, "3"]) {
    assert.ok(!args.safeParse({ query: "needle", top_k }).success)
  }
})

// The fake executable uses a Unix shebang.
const unix = { skip: process.platform === "win32" }

test("preserves arbitrary queries, project cwd, -- separator, and top-k defaults", unix, async (t) => {
  const { tools, context, directory } = await setup(t)
  const query = "--config 'injected.toml' $(echo hello) *; \nλ"
  const flags = ["--config", join(directory, "rag.toml"), "--require-trust", "--json"]
  for (const [command, options, expected] of [
    ["status", {}, []],
    ["ask", { query }, ["--", query]],
    ["search", { query, top_k: 5 }, ["--top-k", "5", "--", query]],
  ] as const) {
    const output = await tools[`rag_${command}`].execute(options, context)
    assert.deepEqual(JSON.parse(String(output)), { cwd: directory, argv: [...flags, command, ...expected] })
  }
})

test("opt-in indexing resolves config in a non-Git project", unix, async (t) => {
  const { tools, context, directory } = await setup(t, true)
  const output = await tools.rag_index.execute({}, context)
  assert.deepEqual(JSON.parse(String(output)).argv, ["--config", join(directory, "custom config.toml"), "--json", "index"])
})

test("bounds output, handles malformed responses and surfaces stderr without argv", unix, async (t) => {
  const { tools, context } = await setup(t, true)
  const search = (query: string) => tools.rag_search.execute({ query }, context)
  await assert.rejects(search("fail"), { message: "rust-rag search failed. index missing" })
  await assert.rejects(search("invalid"), /Expected JSON/)
  await assert.rejects(search("oversized"), /exceeded 1 MiB/)
})

test("project command failures do not expose diagnostics after the trust check", unix, async t => {
  const { tools, context } = await setup(t)
  await assert.rejects(tools.rag_search.execute({ query: "fail" }, context), {
    message: "rust-rag search failed. Check project trust and configuration in a terminal.",
  })
})

test("aborted requests stop before invoking the subprocess", async (t) => {
  const { tools, context, controller } = await setup(t)
  controller.abort()
  await assert.rejects(tools.rag_status.execute({}, context), { name: "AbortError" })
})
