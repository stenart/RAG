import assert from "node:assert/strict"
import { mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test, type TestContext } from "node:test"
import type { PluginInput, ToolContext } from "@opencode-ai/plugin"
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
switch (argv.at(-1)) {
  case "config-path": console.log(fs.readFileSync("reply", "utf8")); break
  case "context": console.log('{"context":"evidence"}'); break
  case "fit": {
    const {prompt} = JSON.parse(fs.readFileSync(0, "utf8"))
    console.log(JSON.stringify({messages:prompt.messages, tokens:4,limit:10,chunks:1}))
    break
  }
  default: console.log("{}")
}
`, { mode: 0o700 })

  async function start(reply = JSON.stringify({ config: global }), override?: string) {
    await writeFile(join(cwd, "reply"), reply)
    const saved = process.env
    try {
      process.env = { ...saved, RUST_RAG_BIN: binary, RUST_RAG_INJECT: "1" }
      if (override === undefined) delete process.env.RUST_RAG_CONFIG
      else process.env.RUST_RAG_CONFIG = override
      const hooks = await RustRag({ directory: join(cwd, "nested"), worktree: cwd } as PluginInput)
      return {
        inject: () => hooks["experimental.chat.messages.transform"]!({}, { messages: [{
          info: { role: "user", id: "m", sessionID: "s", time: { created: 0 }, agent: "build",
            model: { modelID: "test", providerID: "test" } },
          parts: [{ type: "text", text: "private query", id: "p", messageID: "m", sessionID: "s" }],
        }] }),
        status: () => hooks.tool!.rag_status.execute({}, { abort: new AbortController().signal } as ToolContext),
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
  await writeFile(local, "")
  await session.inject()
  await session.status()
  await (await start()).status()
  await (await start(undefined, "user config.toml")).status()
  assert.deepEqual(await calls(), [
    ["--json", "config-path"],
    ...["context", "fit", "status"].map(command => ["--config", global, "--json", command]),
    ["--config", local, "--json", "status"],
    ["--config", global, "--json", "status"],
  ])
})

test("missing and invalid paths skip prompts, including a missing explicit override", unix, async t => {
  const { local, start, calls } = await fixture(t)
  const replies = ["private invalid JSON", "{}", '{"config":null}', '{"config":""}', '{"config":"user config.toml"}']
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
