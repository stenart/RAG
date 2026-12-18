import assert from "node:assert/strict"
import { execFile, spawn } from "node:child_process"
import { randomUUID } from "node:crypto"
import { once } from "node:events"
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises"
import { createServer } from "node:http"
import type { AddressInfo } from "node:net"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import { promisify } from "node:util"

const readTools = ["rag_ask", "rag_search", "rag_status"]

// Inspect the host registry itself before sending any prompts. A plugin path
// in "opencode debug config" alone doesn't establish that it loaded.
async function checkRegistration(cwd: string, env: NodeJS.ProcessEnv) {
  const password = randomUUID()
  const host = spawn("opencode", ["serve", "--hostname", "127.0.0.1", "--port", "0"], {
    cwd, stdio: ["ignore", "pipe", "pipe"],
    env: { ...env, OPENCODE_SERVER_USERNAME: "opencode", OPENCODE_SERVER_PASSWORD: password,
      RUST_RAG_BIN: join(cwd, "absent-cli") },
  })
  // The npm launcher forwards SIGTERM to the native server.
  const timeout = setTimeout(() => host.kill("SIGTERM"), 60_000)
  try {
    const url = await new Promise<string>((resolve, reject) => {
      host.once("error", reject)
      host.once("exit", () => reject(new Error("OpenCode exited before reporting its address")))
      for (const stream of [host.stdout, host.stderr]) {
        let output = ""
        stream.setEncoding("utf8").on("data", (chunk: string) => {
          output = (output + chunk).slice(-4096)
          const match = output.match(/http:\/\/127\.0\.0\.1:\d+(?=\s)/)
          if (match) resolve(match[0])
        })
      }
    })
    const response = await fetch(url + "/experimental/tool/ids", {
      headers: { authorization: "Basic " + Buffer.from("opencode:" + password).toString("base64") },
      signal: AbortSignal.timeout(45_000),
    })
    assert.equal(response.status, 200)
    const tools: string[] = await response.json()
    assert.deepEqual(tools.filter(name => name.startsWith("rag_")).sort(), readTools)
  } finally {
    clearTimeout(timeout)
    if (host.pid && host.exitCode === null && host.signalCode === null) {
      const exited = once(host, "exit")
      host.kill("SIGTERM")
      await exited
    }
  }
}

// Exercise the real OpenCode host and Rust binary. One loopback model drives
// OpenCode via streaming tool calls, another answers rust-rag's chat request.
test("OpenCode retrieves before the first model call and supports explicit RAG tools", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "rag-host-"))
  t.after(() => rm(root, { force: true, recursive: true }))
  const cwd = join(root, "project with spaces")
  await mkdir(cwd)
  // Linux exercises real user-level discovery with no config in the project.
  const configHome = join(root, "xdg-config")
  const configDir = process.platform === "linux" ? join(configHome, "rust-rag") : cwd
  const configPath = join(configDir, "rag.toml")
  await mkdir(configDir, { recursive: true })
  const evidence = "Project mascot is a snow leopard."
  const region = "Deployments run in the Helsinki region."
  const contextLimit = 16_384
  const guide = evidence + " a".repeat(2000)
  const deployments = region + " b".repeat(16_000)
  await writeFile(join(cwd, "guide.md"), guide)
  await writeFile(join(cwd, "deployments.md"), deployments)
  // Each whitespace-delimited word is one token, so we can independently
  // measure the entire outgoing prompt, including tools and system messages.
  await writeFile(join(configDir, "tokenizer.json"), JSON.stringify({
    pre_tokenizer: { type: "WhitespaceSplit" },
    model: { type: "WordLevel", unk_token: "[UNK]", vocab: { "[UNK]": 0 } },
  }))

  let commands: string[] = []
  const requests: { user: string; hasToolResult: boolean; tokens: number; capped: boolean; tools: string[] }[] = []
  const tokenized: { model: string; text: string }[] = []
  const trace: string[] = []
  let grounded = false
  let reviewed = false
  const draft = "Unverified draft: penguin [1]"
  const server = createServer(async (req, res) => {
    if (req.url?.startsWith("/v1/unavailable-registry/")) {
      res.writeHead(404)
      res.end()
      return
    }
    let body = ""
    for await (const chunk of req) body += chunk
    const input = JSON.parse(body)
    const reply = (data: unknown) => {
      res.writeHead(200, { "content-type": "application/json" })
      res.end(JSON.stringify(data))
    }
    if (req.url === "/v1/tokenize") {
      tokenized.push(input)
      trace.push("count:" + input.model)
      return reply({ count: input.text.split(/\s+/).length })
    }
    if (req.url === "/v1/embeddings") {
      trace.push("embed")
      // Tie the vectors so the native reranker must select the right document.
      return reply({ data: input.input.map((_: string, index: number) => ({ index, embedding: [1, 0] })) })
    }
    if (req.url === "/v1/rerank") {
      trace.push("rank")
      return reply({ results: input.documents.map((doc: string, index: number) => ({
        index, relevance_score: Number(doc.includes("mascot") === input.query.includes("mascot")),
      })) })
    }
    if (input.model === "reader") {
      if (input.response_format?.type === "json_object") {
        reviewed = body.includes(evidence) && body.includes(draft)
        const content = JSON.stringify({
          verdict: "corrected", answer: "Snow leopard [1]", evidence: [{ id: 1, quote: evidence }],
        })
        return reply({ choices: [{ message: { role: "assistant", content } }] })
      }
      grounded = body.includes(evidence)
      return reply({ choices: [{ message: { role: "assistant", content: draft } }] })
    }
    assert.ok(!body.includes(draft), "draft leaked to OpenCode's provider")
    trace.push("generate")

    // Inspect exactly what the OpenAI-compatible provider receives. Tool output
    // must not count as evidence that the user's prompt was enriched.
    const messages: { role: string; content: unknown }[] = input.messages
    const prompt = JSON.stringify({ messages, tools: input.tools, tool_choice: input.tool_choice })
    requests.push({
      user: JSON.stringify(messages.filter(m => m.role === "user")),
      tools: (input.tools ?? []).map((t: { function: { name: string } }) => t.function.name)
        .filter((name: string) => name.startsWith("rag_")).sort(),
      hasToolResult: messages.some(m => m.role === "tool"),
      tokens: prompt.split(/\s+/).length + 8,
      capped: "max_tokens" in input || "max_completion_tokens" in input,
    })
    const step = requests.length
    const name = commands[step - 1]
    const args = name === "rag_search" || name === "rag_ask"
      ? { query: "mascot", top_k: 1, verify: name === "rag_ask" ? true : undefined } : {}
    const delta = name ? {
      tool_calls: [{ index: 0, id: `call_${step}`, type: "function", function: { name, arguments: JSON.stringify(args) } }],
    } : { content: "Done" }
    res.writeHead(200, { "content-type": "text/event-stream" })
    for (const choice of [
      { delta: { role: "assistant", ...delta }, finish_reason: null },
      { delta: {}, finish_reason: name ? "tool_calls" : "stop" },
    ]) {
      const event = {
        id: `chatcmpl_${step}`, object: "chat.completion.chunk", model: input.model,
        created: Math.floor(Date.now() / 1000), choices: [{ index: 0, ...choice }],
      }
      res.write("data: " + JSON.stringify(event) + "\n\n")
    }
    res.end("data: [DONE]\n\n")
  })
  server.listen(0, "127.0.0.1")
  await once(server, "listening")
  t.after(() => { server.close() })
  const baseURL = `http://127.0.0.1:${(server.address() as AddressInfo).port}/v1`
  const config = `[paths]
roots = ${JSON.stringify([join(cwd, "guide.md"), join(cwd, "deployments.md")])}
[chunking]
size = 32768
[retrieval]
mode = "vector"
[providers.mock]
base_url = "${baseURL}"
tokenizer_source = "remote"
[embeddings]
provider = "mock"
model = "embed"
[reranker]
enabled = true
api = "rerank"
provider = "mock"
model = "rank"
[chat]
provider = "mock"
model = "reader"
tokenizer_source = "local"
tokenizer = "tokenizer.json"
[injection]
top_k = 1
max_context_chars = 32768
tokenizer = "tokenizer.json"
`
  await writeFile(join(cwd, "opencode.json"), JSON.stringify({
    enabled_providers: ["mock"],
    model: "mock/mock", small_model: "mock/mock",
    provider: {
      mock: {
        npm: "@ai-sdk/openai-compatible", name: "mock", options: { apiKey: "mock", baseURL },
        models: { mock: {
          name: "mock", tool_call: true,
          limit: { context: contextLimit, output: 512 },
          options: { max_completion_tokens: 321 },
        } },
      },
    },
  }))

  const env = { ...process.env }
  for (const key of Object.keys(env)) {
    if (key.startsWith("OPENCODE_") || key.startsWith("RUST_RAG_")) delete env[key]
  }
  Object.assign(env, {
    PWD: cwd, HOME: root, XDG_CONFIG_HOME: configHome, XDG_CACHE_HOME: join(root, ".cache"),
    XDG_DATA_HOME: join(root, "data"), XDG_STATE_HOME: join(root, "state"),
    OPENCODE_DISABLE_AUTOUPDATE: "true", OPENCODE_DISABLE_MODELS_FETCH: "true",
    RUST_RAG_INJECT_TIMEOUT_MS: "30000",
  })
  if (process.platform !== "linux") {
    env.RUST_RAG_CONFIG = configPath
    env.RUST_RAG_MERGE_CONFIG = "0"
  }
  async function runHost(prompt: string, tools: string[], automatic = true, trusted = true) {
    commands = tools
    requests.length = trace.length = tokenized.length = 0
    const run = promisify(execFile)("opencode", [
      "run", "--format", "json", "--title", "RAG smoke test", ...prompt.split(" "),
    ], { cwd, env, timeout: 90_000 })
    run.child.stdin?.end()
    const { stdout } = await run
    const events = stdout.trim().split("\n").map(line => JSON.parse(line))
    const calls = events.filter(e => e.type === "tool_use").map(e => e.part)
    assert.deepEqual(calls.map(c => c.tool), commands)
    for (const call of calls) assert.equal(call.state.status, "completed", call.state.error)
    assert.equal(requests.length, tools.length + 1)
    assert.deepEqual(requests[0].tools, env.RUST_RAG_ENABLE_INDEX === "1" ? [...readTools, "rag_index"].sort() : readTools)
    assert.equal(requests[0].hasToolResult, false)
    const beforeGeneration = trace.slice(0, trace.indexOf("generate"))
    assert.deepEqual([...new Set(beforeGeneration)], automatic ? ["count:embed", "embed", "count:rank", "rank"] : [])
    if (automatic) {
      for (const model of ["embed", "rank"]) {
        assert.ok(tokenized.some(r => r.model === model && r.text === prompt))
      }
    }
    // Neither chat history nor tool payloads belong in a tokenizer request.
    for (const item of tokenized) {
      assert.deepEqual(Object.keys(item).sort(), ["model", "text"])
      assert.ok([guide, deployments, "mascot"].includes(item.text) || (automatic && item.text === prompt),
        "unexpected remote tokenizer input")
    }
    for (const request of requests) {
      assert.ok(request.user.includes(prompt), "missing original question")
      if (trusted) assert.equal(request.capped, false, "unexpected generation limit on wire")
      assert.ok(request.tokens <= contextLimit, "outgoing prompt exceeds model context")
    }
    return calls
  }

  const plugins = join(cwd, ".opencode", "plugins")
  await mkdir(plugins, { recursive: true })
  const old = join(plugins, "rust-rag.ts")
  await writeFile(old, 'import { tool } from "@opencode-ai/plugin"\nexport default tool\n')
  await promisify(execFile)("rust-rag", ["opencode", "install", "--replace"], { cwd, env })
  await assert.rejects(readFile(old), { code: "ENOENT" })
  assert.deepEqual(await readFile(join(cwd, ".opencode", "plugins", "rust-rag.js")),
    await readFile(new URL("../rust-rag.js", import.meta.url)))
  // A clean checkout must work even when OpenCode cannot install its SDK.
  const registry = baseURL + "/unavailable-registry/"
  await checkRegistration(cwd, {
    ...env, BUN_CONFIG_REGISTRY: registry, npm_config_registry: registry,
    BUN_INSTALL_CACHE_DIR: join(root, "empty-bun-cache"),
  })
  await assert.rejects(readFile(join(cwd, ".opencode/node_modules/@opencode-ai/plugin/package.json")), { code: "ENOENT" })
  await writeFile(configPath, config)
  await promisify(execFile)("rust-rag", ["index"], { cwd, env })
  assert.deepEqual(new Set(tokenized.map(r => r.text)), new Set([guide, deployments]))

  // No tool calls at all. The model must receive the relevant guide on turn one.
  await runHost("What is the project mascot?", [])
  assert.ok(requests[0].user.includes(evidence), "missing evidence in first provider request")
  assert.ok(requests[0].user.includes("guide.md"), "missing source citation")
  assert.ok(!requests[0].user.includes(region))

  // The unreviewed local file must suppress the working user configuration.
  // A grant must then enable the project on the real provider transport.
  const projectPath = join(cwd, "rag.toml")
  // Only the user file defines the models and the relative tokenizer path.
  // OpenCode pins this project file with --config and --require-trust.
  const projectConfig = process.platform === "linux" ? `[paths]
roots = ["guide.md", "deployments.md"]
database = "project.sqlite3"
[injection]
` : config
  if (process.platform === "linux") {
    await writeFile(projectPath, projectConfig)
    await runHost("What is the project mascot?", [], false, false)
    assert.ok(!requests[0].user.includes(evidence) && !requests[0].user.includes("<rust-rag>"))
    await promisify(execFile)("rust-rag", ["trust", "grant"], { cwd, env })
    await promisify(execFile)("rust-rag", ["index"], { cwd, env })
    await runHost("Thanks!", [], false)
    assert.ok(!requests[0].user.includes("<rust-rag>"))
  }

  // Searching for the mascot adds a 2,000-token tool result. On the next
  // model call, the deployment reference must shrink to make room for it.
  await runHost("Which region hosts deployments?", ["rag_search"])
  assert.ok(requests[1].hasToolResult)
  assert.ok(requests[1].user.length + 3000 < requests[0].user.length, "reference did not shrink")
  for (const { user, tokens } of requests) {
    assert.ok(tokens > contextLimit - 64, "expected the excerpt to fill the remaining window")
    assert.equal(user.split("<rust-rag>").length - 1, 1, "expected exactly one context block")
    assert.equal(user.split(region).length - 1, 1, "expected exactly one matching excerpt")
    assert.ok(!user.includes(evidence))
  }

  // Disabling automatic injection leaves the explicit tools available.
  await writeFile(projectPath, projectConfig + "enabled = false\n")
  if (process.platform === "linux") {
    await promisify(execFile)("rust-rag", ["trust", "grant"], { cwd, env })
  }
  env.RUST_RAG_ENABLE_INDEX = "1"
  const calls = await runHost("Index the guide and find its mascot.", [
    "rag_index", "rag_status", "rag_search", "rag_ask",
  ], false)
  for (const { user } of requests) {
    assert.ok(!user.includes("<rust-rag>") && !user.includes(evidence) && !user.includes(region))
  }
  if (process.platform === "linux") {
    assert.equal(JSON.parse(calls[1].state.output).database, await realpath(join(cwd, "project.sqlite3")))
  }
  assert.ok(calls[2].state.output.includes(evidence))
  assert.ok(grounded, "rag_ask did not send the retrieved guide to the user-configured reader model")
  assert.ok(reviewed, "rag_ask did not check the draft with the same evidence")
  assert.equal(JSON.parse(calls[3].state.output).verification, "corrected")
  assert.ok(!calls[3].state.output.includes(draft))
  assert.match(calls[3].state.output, /Snow leopard/)
})
