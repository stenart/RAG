import assert from "node:assert/strict"
import { mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test, type TestContext } from "node:test"
import type { Hooks, PluginInput, ToolContext } from "@opencode-ai/plugin"
import RustRag from "../rust-rag.ts"

async function fixture(t: TestContext) {
  const cwd = await realpath(await mkdtemp(join(tmpdir(), "rust rag discovery ")))
  t.after(() => rm(cwd, { force: true, recursive: true }))
  const binary = join(cwd, "mock CLI.cjs")
  const local = join(cwd, "rag.toml")
  const global = join(cwd, "user config.toml")
  const log = join(cwd, "log")
  await writeFile(global, "")
  await writeFile(log, "")
  await writeFile(binary, `#!/usr/bin/env node
const fs = require("node:fs")
const argv = process.argv.slice(2)
fs.appendFileSync("log", JSON.stringify(argv) + "\\n")
if (argv.at(-2) === "trust" && argv.at(-1) === "status") {
  const content = fs.readFileSync(argv[1], "utf8")
  const trusted = content.startsWith("approved")
  const revision = content === "approved" ? "a".repeat(64) : null
  console.log(JSON.stringify({trusted, revision, diagnostic: "private diagnostic"}))
  return
}
switch (argv.at(-1)) {
  case "config-path": {
    const reply = fs.readFileSync("reply", "utf8")
    // Simulate a project file appearing during CLI discovery.
    if (reply.includes("late-config")) fs.writeFileSync("rag.toml", "")
    console.log(reply)
    break
  }
  case "context": console.log('{"context":"evidence"}'); break
  case "fit": {
    const {prompt} = JSON.parse(fs.readFileSync(0, "utf8"))
    console.log(JSON.stringify({messages:prompt.messages, tokens:4,limit:10,chunks:1}))
    break
  }
  default: console.log("{}")
}
`, { mode: 0o700 })

  async function start(reply = JSON.stringify({ config: global, requires_trust: false }), override?: string) {
    await writeFile(join(cwd, "reply"), reply)
    const saved = process.env
    try {
      process.env = { ...saved, RUST_RAG_BIN: binary, RUST_RAG_INJECT: "1", RUST_RAG_ENABLE_INDEX: "1" }
      if (override === undefined) delete process.env.RUST_RAG_CONFIG
      else process.env.RUST_RAG_CONFIG = override
      const hooks = await RustRag({ directory: join(cwd, "nested"), worktree: cwd } as PluginInput)
      const context = { abort: new AbortController().signal } as ToolContext
      return {
        async inject() {
          const output: Parameters<NonNullable<Hooks["experimental.chat.messages.transform"]>>[1] = {
            messages: [{
              info: { role: "user", id: "m", sessionID: "s", time: { created: 0 }, agent: "build",
                model: { modelID: "test", providerID: "test" } },
              parts: [{ type: "text", text: "private query", id: "p", messageID: "m", sessionID: "s" }],
            }],
          }
          await hooks["experimental.chat.messages.transform"]!({}, output)
          return output.messages[0].parts.length
        },
        status: () => hooks.tool!.rag_status.execute({}, context),
        tools: hooks.tool!, context,
      }
    } finally {
      process.env = saved
    }
  }
  const calls = async () => (await readFile(log, "utf8")).split("\n").filter(Boolean).map(s => JSON.parse(s))
  return { local, global, calls, start }
}

const unix = { skip: process.platform === "win32" }

test("pins a discovered config across retrieval, fitting and tools until OpenCode restarts", unix, async t => {
  const { local, global, start, calls } = await fixture(t)
  const session = await start()
  await writeFile(local, "approved")
  await session.inject()
  await session.status()
  await (await start()).status()
  await (await start(undefined, "user config.toml")).status()
  assert.deepEqual(await calls(), [
    ["--json", "config-path"],
    ...["context", "fit", "status"].map(command => ["--config", global, "--json", command]),
    ["--config", local, "--require-trust", "--json", "trust", "status"],
    ["--config", local, "--require-trust", "--json", "status"],
    ["--config", global, "--json", "status"],
  ])
})

test("missing and invalid paths skip prompts, including a missing explicit override", unix, async t => {
  const { local, global, start, calls } = await fixture(t)
  const replies = ["private invalid JSON", "{}", '{"config":null}', '{"config":""}', '{"config":"user config.toml"}',
    JSON.stringify({ config: global }), JSON.stringify({ config: global, requires_trust: "false" })]
  for (const reply of replies) {
    const session = await start(reply)
    await session.inject()
    await assert.rejects(session.status(), /^Error: No usable Rust RAG config\./)
  }
  await writeFile(local, "")
  const missing = await start(undefined, "missing.toml")
  await missing.inject()
  await assert.rejects(missing.status(), /No usable Rust RAG config/)
  assert.deepEqual(await calls(), replies.map(() => ["--json", "config-path"]))
})

test("project trust is enforced across grants, config changes and restarts", unix, async t => {
  const { local, start, calls } = await fixture(t)
  await writeFile(local, "pending review")
  const session = await start()
  const names = Object.keys(session.tools).sort()
  assert.deepEqual(names, ["rag_ask", "rag_index", "rag_search", "rag_status"])
  assert.equal(await session.inject(), 1)
  for (const name of names) {
    await assert.rejects(session.tools[name].execute({ query: "private" }, session.context),
      /^Error: Project trust could not be verified\..*trust status in their terminal\.$/)
  }
  const flags = ["--config", local, "--require-trust", "--json"]
  const probe = [...flags, "trust", "status"]
  assert.deepEqual(await calls(), Array(5).fill(probe))

  await writeFile(local, "approved")
  assert.equal(await session.inject(), 2)
  await session.status()
  assert.deepEqual((await calls()).slice(5), [
    probe, [...flags, "context"], [...flags, "fit"], probe, probe, [...flags, "status"],
  ])

  await writeFile(local, "edited")
  const before = (await calls()).length
  assert.equal(await session.inject(), 1, "same-turn cache must not survive lost trust")
  await assert.rejects(session.status(), /Project trust/)
  await assert.rejects((await start()).status(), /Project trust/)
  assert.deepEqual((await calls()).slice(before), [probe, probe, probe])

  await writeFile(local, "approved-without-revision")
  await assert.rejects(session.status(), /Project trust/)

  // An explicit override is a separate user choice, even for the same path.
  await (await start(undefined, "rag.toml")).status()
  assert.deepEqual((await calls()).at(-1), ["--config", local, "--json", "status"])
})

test("fallback discovery preserves project provenance and handles a late local config", unix, async t => {
  const { local, global, start, calls } = await fixture(t)
  const alias = await start(JSON.stringify({ config: global, requires_trust: true }))
  await assert.rejects(alias.status(), /Project trust/)
  const late = await start(JSON.stringify({ config: local, requires_trust: false, note: "late-config" }))
  await assert.rejects(late.status(), /Project trust/)
  assert.deepEqual(await calls(), [global, local].flatMap(path => [
    ["--json", "config-path"], ["--config", path, "--require-trust", "--json", "trust", "status"],
  ]))
})
