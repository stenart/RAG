import assert from "node:assert/strict"
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test, type TestContext } from "node:test"
import type { Hooks, PluginInput } from "@opencode-ai/plugin"
import RustRag from "../rust-rag.ts"

type Transform = NonNullable<Hooks["experimental.chat.messages.transform"]>
type Message = Parameters<Transform>[1]["messages"][number]

function user(text: string, id = "turn1", sessionID = "s1"): Message {
  return {
    info: {
      role: "user", id, sessionID, agent: "build", time: { created: 0 },
      model: { modelID: "test", providerID: "test" },
    },
    parts: [{ type: "text", text, id: "p", messageID: id, sessionID }],
  }
}

function reference(message: Message) {
  return message.parts.flatMap(p => p.type === "text" && p.metadata?.rustRagContext ? [p.text] : [])
}

// A mock CLI lets us see which inputs leave the plugin and how often.
async function setup(t: TestContext, overrides: Record<string, string> = {}, project = false) {
  const cwd = await mkdtemp(join(tmpdir(), "rust rag injection "))
  t.after(() => rm(cwd, { force: true, recursive: true }))
  const binary = join(cwd, "mock CLI.cjs")
  const config = join(cwd, "rag.toml")
  const calls = join(cwd, "calls.jsonl")
  await writeFile(config, "")
  await writeFile(calls, "")
  await writeFile(binary, `#!/usr/bin/env node
const fs = require("node:fs")
const config = fs.readFileSync("rag.toml", "utf8")
const approved = config.startsWith("approved")
if (process.argv.at(-2) === "trust") {
  const revision = config === "approved" ? "a".repeat(64) : "b".repeat(64)
  console.log(JSON.stringify({trusted: approved, revision: approved ? revision : null}))
  return
}
if (approved && !process.argv.includes("--require-trust")) process.exit(1)
const question = fs.readFileSync(0, "utf8")
if (process.argv.at(-1) === "fit") {
  const { prompt, context_limit, reference } = JSON.parse(question)
  if (question.includes("revoke-during-fit")) fs.writeFileSync("rag.toml", "revoked")
  fs.appendFileSync("calls.jsonl", JSON.stringify({fit:JSON.parse(question)}) + "\\n")
  if (question.includes("over-budget")) { console.error("context limit exceeded private diagnostic"); process.exit(1) }
  if (question.includes("malformed")) { console.log("{}"); return }
  if (reference && question.includes("tool output")) {
    prompt.messages.findLast(m => m.role === "user").content[0].text = "short"
  }
  console.log(JSON.stringify({ messages: prompt.messages, tokens: 100, limit: context_limit ?? 32768, chunks: reference ? 1 : 0 }))
  return
}
fs.appendFileSync("calls.jsonl", JSON.stringify({ argv: process.argv.slice(2), question }) + "\\n")
switch (question) {
  case "bad": console.error("sensitive info"); process.exit(1)
  case "invalid": console.log("invalid"); break
  case "slow": setTimeout(() => console.log("{}"), 60000); break
  case "empty": console.log('{"context":"","chunks":0}'); break
  default: console.log(JSON.stringify({ context: "Reference for " + question, chunks: 1 }))
}
`, { mode: 0o700 })
  const logs: unknown[] = []
  const saved = process.env
  try {
    process.env = { ...saved, RUST_RAG_BIN: binary, RUST_RAG_CONFIG: config,
      RUST_RAG_INJECT: "1", RUST_RAG_INJECT_TIMEOUT_MS: "5000", ...overrides }
    if (project) delete process.env.RUST_RAG_CONFIG
    const hooks = await RustRag({
      directory: cwd, worktree: cwd,
      client: { app: { log: async (entry: unknown) => { logs.push(entry) } } },
    } as unknown as PluginInput)
    const transform = hooks["experimental.chat.messages.transform"]!
    const records = async () => (await readFile(calls, "utf8")).split("\n").filter(Boolean).map(line => JSON.parse(line))
    return {
      logs, config, hooks,
      run: async (messages: Message[]) => { await transform({}, { messages }); return messages },
      calls: async () => (await records()).filter(c => !c.fit),
      fits: async () => (await records()).flatMap(c => c.fit ? [c.fit] : []),
    }
  } finally {
    process.env = saved
  }
}

const unix = { skip: process.platform === "win32" }

test("uses only the latest real question, sends it on stdin and preserves original parts", unix, async t => {
  const { run, calls, config } = await setup(t)
  const latest = user("--a complex 'question' $(touch x)", "turn2")
  const ids = { sessionID: "s1", messageID: latest.info.id }
  latest.parts.push(
    { ...ids, id: "2", type: "text", text: "private", ignored: true },
    { ...ids, id: "3", type: "text", text: "host instructions", synthetic: true },
    { ...ids, id: "4", type: "file", mime: "text/plain", url: "file:///private.txt" },
    { ...ids, id: "5", type: "text", text: "more" },
  )
  const saved = structuredClone(latest)
  const question = "--a complex 'question' $(touch x)\nmore"
  const messages = await run([user("previous question"), latest])
  assert.deepEqual(await calls(), [{ argv: ["--config", config, "--json", "context"], question }])
  assert.deepEqual(reference(messages[0]), [])
  assert.deepEqual(reference(messages[1]), ["Reference for " + question])
  assert.deepEqual(messages[1].parts.slice(1), saved.parts)
  assert.deepEqual(latest, saved)
})

test("reuses one lookup per turn and drops prior references on edits, new turns and sessions", unix, async t => {
  const { run, calls } = await setup(t)
  const [a, b] = await Promise.all([run([user("one")]), run([user("one")])])
  assert.deepEqual(a.map(reference), b.map(reference))
  await run(a)
  assert.deepEqual(reference(a[0]), ["Reference for one"])
  assert.equal((await calls()).length, 1)
  await run([user("one", "turn1", "another-session")])
  await run([user("edited")])
  const next = await run([...a, user("two", "turn2")])
  assert.deepEqual(next.map(reference), [[], ["Reference for two"]])
  assert.deepEqual((await calls()).map(c => c.question), ["one", "one", "edited", "two"])
})

test("a missing config, synthetic turns, and the global off switch skip retrieval", unix, async t => {
  const normal = await setup(t)
  const synthetic = user("continue")
  const part = synthetic.parts[0]
  if (part.type === "text") part.synthetic = true
  await normal.run([user("earlier"), synthetic])
  await normal.run([])
  await normal.run([user("  ")])
  await rm(normal.config)
  await normal.run([user("still here")])
  assert.deepEqual(await normal.calls(), [])
  const disabled = await setup(t, { RUST_RAG_INJECT: "0" })
  await disabled.run([user("disabled")])
  assert.deepEqual(await disabled.calls(), [])
})

test("empty, failed, malformed, and timed-out retrieval leave generation intact", unix, async t => {
  const { run, logs } = await setup(t, { RUST_RAG_INJECT_TIMEOUT_MS: "1000" })
  for (const prompt of ["empty", "bad", "invalid", "slow"]) {
    assert.deepEqual(await run([user(prompt)]), [user(prompt)])
  }
  assert.equal(logs.length, 4) // One startup event plus three warnings.
  assert.ok(!JSON.stringify(logs).includes("sensitive info"))
})

test("long Unicode questions reach retrieval intact within the stdin transport limit", unix, async t => {
  const { run, calls } = await setup(t)
  const prompt = "🚀".repeat(9000)
  const messages = await run([user(prompt)])
  assert.equal((await calls())[0].question, prompt)
  assert.deepEqual(messages[0].parts.at(-1), user(prompt).parts[0])
  const oversized = user("x".repeat(16 * 1024 * 1024 + 1))
  assert.deepEqual(await run([oversized]), [oversized])
  assert.equal((await calls()).length, 1)
})

async function transport(hooks: Hooks) {
  const outbound: RequestInit[] = []
  const options = {
    fetch: async (_url: string, init: RequestInit) => {
      outbound.push(init)
      return new Response("ok")
    },
  }
  await hooks.config!({ provider: { test: {
    npm: "@ai-sdk/openai-compatible", options,
    models: { local: { id: "wire", limit: { context: 16384, output: 512 } } },
  } } })
  const post = (messages: unknown[], sid = "s1") => options.fetch("http://mock/v1/chat/completions", {
    headers: { "x-opencode-session-id": sid, Authorization: "Bearer SECRET" },
    body: JSON.stringify({
      model: "wire", messages, tools: [{ type: "function" }], tool_choice: "auto",
      max_tokens: 512, max_completion_tokens: 512, stream: true, api_key: "SECRET",
    }),
  })
  return { outbound, post }
}

test("scoped provider checks the whole prompt on every request without exporting credentials", unix, async t => {
  const { hooks, calls, fits, run } = await setup(t)
  const original = globalThis.fetch
  const { outbound, post } = await transport(hooks)
  assert.equal(globalThis.fetch, original)
  const [message] = await run([user("current question")])
  const text = reference(message)[0]
  const messages = [
    { role: "system", content: "system instructions" },
    { role: "user", content: [{ type: "text", text }, { type: "text", text: "current question" }] },
  ]
  assert.equal((await post(messages)).status, 200)
  type Params = Parameters<NonNullable<Hooks["chat.params"]>>
  await hooks["chat.params"]!({
    sessionID: "s1", model: { id: "local", api: { id: "wire" }, providerID: "test", limit: { context: 2048 } },
  } as Params[0], {} as Params[1])
  messages.push({ role: "tool", content: "tool output" })
  assert.equal((await post(messages)).status, 200)
  assert.equal((await post(messages, "other")).status, 200)

  const checks = await fits()
  assert.deepEqual(checks.map(f => f.context_limit), [16384, 2048, 2048])
  assert.deepEqual(checks.map(f => f.reference), [text, text, undefined])
  assert.deepEqual(checks[1].prompt, { messages, tools: [{ type: "function" }], tool_choice: "auto" })
  assert.ok(!JSON.stringify(checks).includes("SECRET"))
  assert.deepEqual((await calls()).map(c => c.question), ["current question"])
  const sent = outbound.map(request => JSON.parse(String(request.body)))
  assert.deepEqual(sent.map(p => p.messages[1].content[0].text), [text, "short", text])
  assert.equal(sent[1].messages[2].content, "tool output")
  for (const body of sent) {
    assert.ok(!("max_tokens" in body || "max_completion_tokens" in body))
    assert.ok(body.stream)
  }
  assert.equal(new Headers(outbound[0].headers).get("authorization"), "Bearer SECRET")
})

test("disabled retrieval still blocks excessive or unverified requests before transport", unix, async t => {
  const { hooks, config, calls, fits } = await setup(t, { RUST_RAG_INJECT: "0" })
  const { post, outbound } = await transport(hooks)
  for (const text of ["over-budget", "malformed", "a".repeat(16 * 1024 * 1024)]) {
    const response = await post([{ role: "user", content: text + " private question" }])
    assert.equal(response.status, 400)
    assert.doesNotMatch(await response.text(), /private/)
  }
  assert.equal(outbound.length, 0)
  assert.equal((await fits()).length, 2)
  assert.deepEqual(await calls(), [])
  await rm(config)
  assert.equal((await post([{ role: "user", content: "malformed" }])).status, 200)
  assert.equal(outbound.length, 1)
})

test("the provider only sends references for the same approved turn and revision", unix, async t => {
  const { hooks, config, run, calls, fits } = await setup(t, {}, true)
  const { post, outbound } = await transport(hooks)
  const prompt = { type: "text", text: "question" }
  assert.deepEqual(await run([user(prompt.text)]), [user(prompt.text)])
  await post([{ role: "user", content: [prompt] }])
  assert.deepEqual(await calls(), [])
  assert.deepEqual(await fits(), [])

  await writeFile(config, "approved")
  const [message] = await run([user(prompt.text)])
  const text = reference(message)[0]
  assert.ok(text && !text.includes("Reference for question"))
  const messages = [{ role: "user", content: [{ type: "text", text }, prompt] }]
  const latest = () => JSON.parse(String(outbound.at(-1)?.body)).messages
  const original = [{ role: "user", content: [prompt] }]
  assert.equal((await post(messages)).status, 200)
  assert.equal(latest()[0].content[0].text, "Reference for question")
  assert.equal((await fits()).length, 1)

  // An edit and a fresh approval can both happen between provider calls.
  await writeFile(config, "approved-again")
  assert.equal((await post(messages)).status, 200)
  assert.deepEqual(latest(), original)
  const [fresh] = await run([user(prompt.text)])
  assert.equal((await calls()).length, 2)
  messages[0].content[0].text = reference(fresh)[0]
  assert.notEqual(messages[0].content[0].text, text)
  await post(messages, "other")
  assert.deepEqual(latest(), original)
  await post([...messages, { role: "tool", content: "revoke-during-fit" }])
  assert.deepEqual(latest()[0], original[0])

  const count = (await fits()).length
  await run([user(prompt.text)]) // invalidate the cached turn before a retry
  await post(messages)
  assert.deepEqual(latest(), original)
  await rm(config)
  await post(messages)
  assert.deepEqual(latest(), original)
  assert.equal((await fits()).length, count)
  assert.doesNotMatch(JSON.stringify([outbound, await fits()]), /rust-rag-internal-/)
})

test("other providers project history, resize locally and omit unverified references", unix, async t => {
  const { run, fits, calls } = await setup(t)
  const history = {
    info: { role: "assistant" },
    parts: [{ type: "tool", tool: "read", state: { status: "completed", input: {}, output: "tool output" } }],
  } as Message
  const result = await run([history, user("needle")])
  assert.deepEqual(reference(result[1]), ["short"])
  assert.match(JSON.stringify((await fits())[0].prompt), /tool output/)
  assert.deepEqual((await calls()).map(c => c.question), ["needle"])
  assert.deepEqual(await run([user("over-budget")]), [user("over-budget")])
})
