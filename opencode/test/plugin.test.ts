import assert from "node:assert/strict"
import { mkdtemp, realpath, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join, parse } from "node:path"
import { test, type TestContext } from "node:test"
import { tool, type PluginInput, type ToolContext } from "@opencode-ai/plugin"
import RustRag from "../rust-rag.ts"

async function setup(t: TestContext, enableIndex: boolean | "project" = false) {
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
  default:
    const call = { cwd: process.cwd(), argv }
    const command = argv[argv.indexOf("--json") + 1]
    const verification = argv.includes("--verify") ? "supported" : undefined
    console.log(JSON.stringify(command === "ask" ? { answer: JSON.stringify(call), sources: [], verification } : call))
}
`, { mode: 0o700 })

  const controller = new AbortController()
  const context = { abort: controller.signal } as ToolContext
  const env = process.env
  try {
    process.env = { ...env, RUST_RAG_BIN: binary }
    const worktree = enableIndex === true ? parse(directory).root : directory
    if (enableIndex) process.env.RUST_RAG_ENABLE_INDEX = "1"
    else delete process.env.RUST_RAG_ENABLE_INDEX
    if (enableIndex === true) process.env.RUST_RAG_CONFIG = "custom config.toml"
    else delete process.env.RUST_RAG_CONFIG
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

test("there is one callable export and a missing CLI does not prevent registration", async t => {
  const module = await import("../rust-rag.ts")
  assert.deepEqual(Object.keys(module), ["default"])
  const directory = await mkdtemp(join(tmpdir(), "rust rag missing "))
  t.after(() => rm(directory, { recursive: true, force: true }))
  const env = process.env
  const logs: unknown[] = []
  try {
    process.env = { ...env, RUST_RAG_BIN: join(directory, "private executable") }
    delete process.env.RUST_RAG_CONFIG
    delete process.env.RUST_RAG_ENABLE_INDEX
    const hooks = await module.default({
      directory, worktree: directory,
      client: { app: { log: (entry: unknown) => {
        logs.push(entry)
        throw new Error("logging unavailable")
      } } },
    } as unknown as PluginInput)
    assert.deepEqual(Object.keys(hooks.tool!).sort(), ["rag_ask", "rag_search", "rag_status"])
    assert.deepEqual(logs, [{ body: {
      service: "rust-rag", level: "info", message: "Rust RAG loaded. Tools: rag_status, rag_search, rag_ask.",
    } }])
    const context = { abort: new AbortController().signal } as ToolContext
    await assert.rejects(hooks.tool!.rag_status.execute({}, context), /RUST_RAG_BIN.*config-path/)
  } finally {
    process.env = env
  }
})

test("registers three read tools and validates queries through the plugin SDK", async (t) => {
  const { tools } = await setup(t)
  assert.deepEqual(Object.keys(tools).sort(), ["rag_ask", "rag_search", "rag_status"])
  const args = tool.schema.object(tools.rag_search.args)
  assert.ok(!("verify" in tools.rag_search.args))
  const ask = tool.schema.object(tools.rag_ask.args)
  assert.deepEqual(ask.parse({ query: "needle" }), { query: "needle" })
  for (const verify of [true, false]) {
    assert.deepEqual(ask.parse({ query: "needle", verify }), { query: "needle", verify })
  }
  assert.ok(!ask.safeParse({ query: "needle", verify: "false" }).success)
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
    ["ask", { query, verify: true, top_k: 2 }, ["--top-k", "2", "--verify", "--", query]],
    ["ask", { query, verify: false }, ["--no-verify", "--", query]],
    ["search", { query, top_k: 5 }, ["--top-k", "5", "--", query]],
  ] as const) {
    const output = await tools[`rag_${command}`].execute(options, context)
    const result = JSON.parse(String(output))
    const call = command === "ask" ? JSON.parse(result.answer) : result
    assert.deepEqual(call, { cwd: directory, argv: [...flags, command, ...expected] })
  }
})

async function mockAnswer(t: TestContext) {
  const { tools, context, directory } = await setup(t, true)
  // Echo the fixture from the final query argument as the CLI response.
  await writeFile(join(directory, "mock CLI"), "#!/usr/bin/env node\nconsole.log(process.argv.at(-1))\n")
  const invoke = async (reply: object, command = "rag_ask", verify?: boolean) =>
    JSON.parse(String(await tools[command].execute({ query: JSON.stringify(reply), verify }, context)))
  const sources = [{ id: 1, text: "Other evidence" }, { id: 2, text: "The region is Helsinki." }]
  const cited = { answer: "Helsinki [2]", sources, citations: [2] }
  return { invoke, sources, cited }
}

test("rag_ask keeps cited IDs, omits uncited evidence and supports legacy replies", unix, async t => {
  const { invoke, sources, cited } = await mockAnswer(t)
  assert.deepEqual(await invoke(cited), { ...cited, sources: [sources[1]] })
  const concise = { answer: "Helsinki", sources, citations: [] }
  assert.deepEqual(await invoke(concise), { ...concise, sources: [] })
  const legacy = { answer: "Helsinki", sources }
  assert.deepEqual(await invoke(legacy), legacy)
  await assert.rejects(invoke(legacy, "rag_ask", true), /Invalid verification status/)
  await assert.rejects(invoke(cited, "rag_ask", true), /Invalid verification status/)
  assert.deepEqual(await invoke(cited, "rag_search"), cited)
  await assert.rejects(invoke({ ...cited, citations: ["2"] }), /Invalid citation data/)
})

test("rag_ask exposes only the final answer, cited sources and known verification statuses", unix, async t => {
  const { invoke, sources, cited } = await mockAnswer(t)
  const privateFields = { draft: "private draft", verifier: "private response" }
  for (const verification of ["supported", "corrected"]) {
    const result = await invoke({ ...cited, verification, ...privateFields })
    assert.deepEqual(result, { ...cited, sources: [sources[1]], verification })
  }
  for (const verification of ["insufficient", "no_matches"]) {
    const result = { answer: "No evidence", sources: [], citations: [], verification }
    assert.deepEqual(await invoke({ ...result, ...privateFields }), result)
  }
  for (const verification of ["private reply", privateFields]) {
    await assert.rejects(invoke({ ...cited, verification }), { message: "Invalid verification status from rust-rag ask." })
  }
  await assert.rejects(invoke(privateFields), { message: "Invalid answer from rust-rag ask." })
  const legacy = { answer: "Helsinki", sources }
  assert.deepEqual(await invoke({ ...legacy, ...privateFields }), legacy)
})

test("opt-in indexing resolves config in a non-Git project", unix, async (t) => {
  const { tools, context, directory } = await setup(t, true)
  const output = await tools.rag_index.execute({}, context)
  assert.deepEqual(JSON.parse(String(output)).argv, ["--config", join(directory, "custom config.toml"), "--json", "index"])
})

test("rag_index accepts only a boolean resume and preserves project trust checks", unix, async t => {
  const { tools, context, directory } = await setup(t, "project")
  const schema = tool.schema.object(tools.rag_index.args)
  assert.ok(!schema.safeParse({ resume: "true" }).success)
  assert.ok(!schema.safeParse({ resume: 1 }).success)
  for (const input of [{}, { resume: false }, { resume: true }]) {
    const result = await tools.rag_index.execute(schema.parse(input), context)
    assert.deepEqual(JSON.parse(String(result)).argv, [
      "--config", join(directory, "rag.toml"), "--require-trust", "--json", "index",
      ...(input.resume ? ["--resume"] : []),
    ])
  }
})

test("an interrupted project resume never starts a fresh pass or exposes private diagnostics", unix, async t => {
  const { tools, context, directory } = await setup(t, "project")
  await writeFile(join(directory, "mock CLI"), `#!/usr/bin/env node
if (process.argv.at(-2) === "trust") console.log(JSON.stringify({ trusted: true, revision: "c".repeat(64) }))
else if (process.argv.at(-1) === "--resume") {
  console.error("private URL, document and token")
  console.log("private output")
  process.exitCode = 1
} else console.log('{"unexpected":"fresh index"}')
`)
  await assert.rejects(tools.rag_index.execute({ resume: true }, context), error => {
    assert.ok(error instanceof Error)
    assert.match(error.message, /project trust.*rust-rag plugins list.*rust-rag status.*approvals.*rust-rag index --resume/)
    assert.doesNotMatch(error.message, /private|URL|document|token|fresh index/)
    return true
  })
})

async function mockIndex(t: TestContext, script: string) {
  const { directory, context, controller, tools } = await setup(t, true)
  const env = process.env
  process.env = { ...env }
  delete process.env.RUST_RAG_PROGRESS
  t.after(() => { process.env = env })
  await writeFile(join(directory, "mock CLI"), `#!/usr/bin/env node
const update = { event: "index_progress", stage: "embedding", completed: 2, total: 5, percent: 40, chunks: 10,
  elapsed_seconds: 50, eta_seconds: 75, errors: 1, oversized: 2, path: "secret filename" }
${script}
`)
  const updates: Parameters<ToolContext["metadata"]>[0][] = []
  context.metadata = update => { updates.push(update) }
  return { index: () => tools.rag_index.execute({}, context), updates, controller, context }
}

test("index streams bounded progress with ETA and keeps traces out of tool metadata", unix, async t => {
  const { index, updates } = await mockIndex(t, `
    console.error("secret trace")
    console.error(JSON.stringify({ ...update, stage: "secret event" }))
    console.error(JSON.stringify({ ...update, errors: "secret error" }))
    console.error(JSON.stringify({ ...update, eta_seconds: -1 }))
    console.error("x".repeat(2 * 1024 * 1024) + JSON.stringify(update))
    const line = JSON.stringify(update)
    process.stderr.write(line.slice(0, 40))
    setTimeout(() => {
      console.error(line.slice(40))
      process.stderr.write(JSON.stringify({ ...update, stage: "done", completed: 5, percent: 100, eta_seconds: null }))
      console.log(JSON.stringify({ updated: 2, progress: process.env.RUST_RAG_PROGRESS }))
    }, 20)
  `)
  assert.deepEqual(JSON.parse(String(await index())), { updated: 2, progress: "json" })
  assert.equal(updates.length, 2)
  assert.match(updates[0].title!, /embedding.*2\/5 files.*40%.*10 chunks.*ETA 1m 15s.*1 error.*2 oversized/)
  assert.equal(updates[0].metadata?.elapsed_seconds, 50)
  assert.equal(updates[1].metadata?.stage, "done")
  assert.doesNotMatch(updates[1].title!, /ETA/)
  assert.doesNotMatch(JSON.stringify(updates), /secret/)
})

test("index can turn off progress and abort during an in-flight metadata update", unix, async t => {
  const { index, updates, controller, context } = await mockIndex(t, `
    console.error(JSON.stringify(update))
    if (process.env.RUST_RAG_PROGRESS === "never") console.log('{"quiet":true}')
    else setTimeout(() => console.log("{}"), 3000)
  `)
  process.env.RUST_RAG_PROGRESS = "never"
  assert.equal(String(await index()), '{"quiet":true}')
  assert.deepEqual(updates, [])
  delete process.env.RUST_RAG_PROGRESS
  context.metadata = () => controller.abort()
  await assert.rejects(index(), { name: "AbortError" })
})

test("index bounds stdout and reports failure without private diagnostics", unix, async t => {
  const { index, updates } = await mockIndex(t, `
    console.error(JSON.stringify({ ...update, stage: "failed" }))
    console.error("secret CLI error")
    if (process.env.RUST_RAG_PROGRESS === "never") console.log("x".repeat(1024 * 1024))
    else process.exitCode = 1
  `)
  await assert.rejects(index(), {
    message: "rust-rag index failed. Check project trust, rust-rag plugins list and rust-rag status in a terminal. Review any missing plugin approvals. For a resumable checkpoint, run rust-rag index --resume.",
  })
  assert.equal(updates[0].metadata?.stage, "failed")
  process.env.RUST_RAG_PROGRESS = "never"
  await assert.rejects(index(), /exceeded 1 MiB/)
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
