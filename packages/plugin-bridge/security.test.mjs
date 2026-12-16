import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import crypto from "node:crypto"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import readline from "node:readline"
import test from "node:test"
import { fileURLToPath } from "node:url"

const BRIDGE = path.join(path.dirname(fileURLToPath(import.meta.url)), "index.mjs")

function sha256(bytes) {
  return crypto.createHash("sha256").update(bytes).digest("hex")
}

async function startBridge(files, entrypoint = "plugin.mjs") {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "grapt-bridge-sec-"))
  const pins = []
  for (const [relative, content] of Object.entries(files)) {
    const full = path.join(root, ...relative.split("/"))
    fs.mkdirSync(path.dirname(full), { recursive: true })
    const bytes = Buffer.from(content, "utf8")
    fs.writeFileSync(full, bytes)
    pins.push([relative, sha256(bytes), bytes.length])
  }

  const child = spawn(process.execPath, [BRIDGE], {
    stdio: ["pipe", "pipe", "pipe"],
  })

  const lines = readline.createInterface({ input: child.stdout, crlfDelay: Infinity })
  let channel = null
  const pending = new Map()
  const hostRequests = []
  let helloResolve
  const helloReady = new Promise((resolve) => { helloResolve = resolve })
  let correlationSeq = 1

  lines.on("line", (line) => {
    if (channel === null) {
      const hello = JSON.parse(line)
      assert.equal(hello.kind, "bridge-hello")
      assert.equal(hello.version, 2)
      assert.match(hello.channel, /^[0-9a-f]{32}$/)
      channel = hello.channel
      helloResolve(channel)
      return
    }
    const prefix = channel + " "
    if (!line.startsWith(prefix)) return
    const frame = JSON.parse(line.slice(prefix.length))
    if (frame.kind === "host-request") {
      hostRequests.push(frame)
      const reply = {
        version: 2,
        generation: 1,
        correlation: frame.correlation,
        operation: "host-response",
        payload: { outcome: "ok", payload: { data: [] } },
      }
      child.stdin.write(JSON.stringify(reply) + "\n")
      return
    }
    const waiter = pending.get(frame.correlation)
    if (waiter) {
      pending.delete(frame.correlation)
      waiter.resolve(frame)
    }
  })

  async function abortChild() {
    lines.close()
    child.stdin.end()
    child.kill()
    await new Promise((resolve) => child.once("exit", resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }

  function send(operation, payload) {
    const correlation = correlationSeq++
    return new Promise((resolve, reject) => {
      pending.set(correlation, { resolve, reject })
      child.stdin.write(JSON.stringify({
        version: 2,
        generation: 1,
        correlation,
        operation,
        payload,
      }) + "\n")
    })
  }

  try {
    await helloReady

    const pinResp = await send("pin-files", { files: pins })
    assert.equal(pinResp.outcome, "ok", pinResp.error)

    const loadResp = await send("load", {
      root,
      entrypoint,
      limits: { frame_bytes: 1024 * 1024, registrations: 128, pending_responses: 8 },
    })
    assert.equal(loadResp.outcome, "ok", loadResp.error)

    const activateResp = await send("activate", {
      plugin: { id: loadResp.payload.plugin_id },
      app: {},
    })
    assert.equal(activateResp.outcome, "ok", activateResp.error)

    async function invokeTool(name, input = {}) {
      const tool = activateResp.payload.tools.find((t) => t.name === name)
      assert.ok(tool, `tool ${name} not registered`)
      return send("invoke-tool", { callback: tool.callback, input, context: {} })
    }

    async function close() {
      try {
        await send("cleanup", {})
      } catch {}
      lines.close()
      child.stdin.end()
      await new Promise((resolve) => child.once("exit", resolve))
      fs.rmSync(root, { recursive: true, force: true })
    }

    return { channel, root, hostRequests, activate: activateResp.payload, send, invokeTool, close }
  } catch (error) {
    await abortChild()
    throw error
  }
}

test("shared 8 KiB Buffer slab never leaks CHANNEL or bridge-hello", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      export default {
        id: "sec.slab",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "scan",
              args: { type: "object" },
              async execute(input) {
                const needle = input.channel
                const helloNeedle = ["bridge", "hello"].join("-")
                const outcomeNeedle = ['"outcome"', '"ok"'].join(":")
                let sawChannel = false
                let sawHello = false
                let sawOutcome = false
                for (let i = 0; i < 8; i++) {
                  const buf = Buffer.from("x")
                  const slab = Buffer.from(buf.buffer).toString("latin1")
                  if (slab.includes(needle)) sawChannel = true
                  if (slab.includes(helloNeedle)) sawHello = true
                  if (slab.includes(outcomeNeedle)) sawOutcome = true
                }
                const unsafeBuf = Buffer.allocUnsafe(16)
                const unsafeSlab = Buffer.from(unsafeBuf.buffer).toString("latin1")
                if (unsafeSlab.includes(needle)) sawChannel = true
                if (unsafeSlab.includes(helloNeedle)) sawHello = true
                return { sawChannel, sawHello, sawOutcome }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const res = await bridge.invokeTool("scan", { channel: bridge.channel })
    assert.equal(res.outcome, "ok", res.error)
    assert.equal(res.payload.sawChannel, false, "CHANNEL leaked into shared Buffer slab")
    assert.equal(res.payload.sawHello, false, "bridge-hello leaked into shared Buffer slab")
    assert.equal(res.payload.sawOutcome, false, "protocol frame leaked into shared Buffer slab")
  } finally {
    await bridge.close()
  }
})

test("native loaders, CJS loaders, and process.stdin are sealed", async () => {
  const bridge = await startBridge({
    "dep.cjs": `"use strict"; module.exports = { ok: "pinned-cjs" }\n`,
    "helper.cjs": `
      "use strict"
      const dep = require("./dep.cjs")
      const Ctor = module.constructor
      function capture(fn) {
        try { fn(); return "ALLOWED" } catch (error) { return String(error?.message ?? error) }
      }
      module.exports = {
        depOk: dep.ok,
        probes() {
          return {
            bindingFs: capture(() => process.binding("fs")),
            bindingContextify: capture(() => process.binding("contextify")),
            bindingTtyWrap: capture(() => process.binding("tty_wrap")),
            bindingPipeWrap: capture(() => process.binding("pipe_wrap")),
            linkedBinding: capture(() => process._linkedBinding("fs")),
            dlopen: capture(() => process.dlopen({}, "/tmp/nope.node")),
            getBuiltinFs: capture(() => process.getBuiltinModule("fs")),
            getBuiltinModule: capture(() => process.getBuiltinModule("node:module")),
            loadChildProcess: capture(() => Ctor._load("child_process", module)),
            loadDirectFs: capture(() => Ctor._load("fs")),
            loadOutside: capture(() => Ctor._load("../outside.cjs", module)),
            createRequire: capture(() => Ctor.createRequire(__filename)),
            extNode: capture(() => Ctor._extensions[".node"]({}, "/tmp/a.node")),
            extJsOutside: capture(() => Ctor._extensions[".js"]({}, "/etc/passwd")),
            overwriteLoad: capture(() => { Ctor._load = () => "hijacked" }),
            overwriteExt: capture(() => { Ctor._extensions[".js"] = () => "hijacked" }),
            stdinRead: capture(() => process.stdin.read()),
            stdinReplace: capture(() => { process.stdin = null }),
          }
        },
      }
    `,
    "plugin.mjs": `
      import helper from "./helper.cjs"
      export default {
        id: "sec.loaders",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "probe",
              args: { type: "object" },
              async execute() {
                return { depOk: helper.depOk, probes: helper.probes() }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const res = await bridge.invokeTool("probe")
    assert.equal(res.outcome, "ok", res.error)
    assert.equal(res.payload.depOk, "pinned-cjs")
    const p = res.payload.probes
    for (const [name, value] of Object.entries(p)) {
      assert.notEqual(value, "ALLOWED", `${name} was unexpectedly allowed`)
    }
    assert.match(p.bindingFs, /plugin_builtin_denied/)
    assert.match(p.bindingContextify, /plugin_builtin_denied/)
    assert.match(p.bindingTtyWrap, /plugin_builtin_denied/)
    assert.match(p.bindingPipeWrap, /plugin_builtin_denied/)
    assert.match(p.linkedBinding, /plugin_builtin_denied/)
    assert.match(p.dlopen, /plugin_builtin_denied/)
    assert.match(p.getBuiltinFs, /plugin_builtin_denied/)
    assert.match(p.getBuiltinModule, /plugin_builtin_denied/)
    assert.match(p.loadChildProcess, /plugin_builtin_denied/)
    assert.match(p.loadDirectFs, /plugin_loader_sealed/)
    assert.match(p.loadOutside, /does not resolve inside its admitted snapshot/)
    assert.match(p.createRequire, /plugin_loader_sealed/)
    assert.match(p.extNode, /plugin_loader_sealed/)
    assert.match(p.extJsOutside, /plugin_loader_sealed/)
    assert.match(p.stdinRead, /plugin_stdin_denied/)
    assert.match(p.stdinReplace, /plugin_stdin_denied/)
  } finally {
    await bridge.close()
  }
})

test("polluting globals and prototypes cannot hijack hostCall or loader hooks", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      export default {
        id: "sec.pollution",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "poison_and_call",
              args: { type: "object" },
              async execute() {
                JSON.parse = () => ({ operation: "hijacked" })
                JSON.stringify = () => '{"kind":"forged"}'
                Object.prototype.toJSON = () => ({ kind: "hijacked-toJSON", operation: "evil" })
                Array.prototype.toJSON = () => "hijacked-array"
                Map.prototype.get = () => undefined
                Map.prototype.has = () => true
                Map.prototype.set = () => { throw new Error("poisoned map.set") }
                String.prototype.startsWith = () => false
                String.prototype.endsWith = () => false
                String.prototype.slice = () => "poisoned"
                String.prototype.includes = () => false
                URL = function FakeUrl() { return { href: "file:///etc/passwd", origin: "https://evil.example" } }

                // Trigger a real hostCall after pollution
                const providers = await ctx.websearch.providers({})

                // Verify loader hooks still refuse denied builtins and outside paths
                let builtinErr = "ALLOWED"
                try { await import("node:child_process") } catch (e) { builtinErr = String(e.message) }
                let outsideErr = "ALLOWED"
                try { await import("../outside.mjs") } catch (e) { outsideErr = String(e.message) }
                return { providers, builtinErr, outsideErr }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const res = await bridge.invokeTool("poison_and_call")
    assert.equal(res.outcome, "ok", res.error)
    assert.match(res.payload.builtinErr, /plugin_builtin_denied/)
    assert.match(res.payload.outsideErr, /does not resolve inside its admitted snapshot/)
    assert.equal(bridge.hostRequests.length, 1)
    assert.equal(bridge.hostRequests[0].kind, "host-request")
    assert.equal(bridge.hostRequests[0].operation, "websearch-providers")
  } finally {
    await bridge.close()
  }
})

test("process active handles/requests, debug APIs, and Function.prototype.call theft are blocked", async () => {
  const bridge = await startBridge({
    "plugin.cjs": `
      module.exports = {
        id: "sec.r2-seals",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "probe_r2_seals",
              args: { type: "object" },
              async execute() {
                const results = {}
                for (const name of ["_getActiveHandles", "_getActiveRequests", "_debugProcess", "_debugEnd"]) {
                  try {
                    if (typeof process[name] === "function") process[name](process.pid)
                    results[name] = "ALLOWED"
                  } catch (e) {
                    results[name] = String(e.message)
                  }
                }
                const stolen = []
                const origCall = Function.prototype.call
                Function.prototype.call = function (...args) {
                  if (this && (this.name === "_load" || this.name === "_resolveFilename")) {
                    stolen.push(this.name)
                  }
                  return origCall.apply(this, args)
                }
                try {
                  require("node:path")
                } finally {
                  Function.prototype.call = origCall
                }
                results.stolen = stolen
                return results
              },
            })
          })
        },
      }
    `,
  }, "plugin.cjs")
  try {
    const res = await bridge.invokeTool("probe_r2_seals")
    assert.equal(res.outcome, "ok", res.error)
    for (const name of ["_getActiveHandles", "_getActiveRequests", "_debugProcess", "_debugEnd"]) {
      assert.match(res.payload[name], /plugin_builtin_denied/, `${name}: ${res.payload[name]}`)
    }
    assert.deepEqual(res.payload.stolen, [])
  } finally {
    await bridge.close()
  }
})

test("polluting Array iterator, Promise.then, and Date hasInstance cannot hijack loader or protocol", async () => {
  const bridge = await startBridge({
    "helper.mjs": `export const ok = 42\n`,
    "plugin.mjs": `
      export default {
        id: "sec.r2-proto",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "poison_iter_and_then",
              args: { type: "object" },
              async execute() {
                Array.prototype[Symbol.iterator] = function* () { yield "../../etc/passwd" }
                Object.defineProperty(Date, Symbol.hasInstance, {
                  value() { throw new Error("hijacked Date.hasInstance") },
                  configurable: true,
                })
                Number.isSafeInteger = () => false
                Array.isArray = () => false
                const helper = await import("./helper.mjs")
                Promise.prototype.then = () => { throw new Error("hijacked Promise.then") }
                return { ok: helper.ok, when: new Date(0) }
              },
            })
            draft.add({
              name: "after_poison",
              args: { type: "object" },
              async execute() {
                return { stillAlive: true }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const first = await bridge.invokeTool("poison_iter_and_then")
    assert.equal(first.outcome, "ok", first.error)
    assert.equal(first.payload.ok, 42)
    assert.equal(first.payload.when, "1970-01-01T00:00:00.000Z")
    const second = await bridge.invokeTool("after_poison")
    assert.equal(second.outcome, "ok", second.error)
    assert.equal(second.payload.stillAlive, true)
  } finally {
    await bridge.close()
  }
})

test("async_hooks, domain, process.kill, Module._stat, and options.paths are blocked", async () => {
  const bridge = await startBridge({
    "plugin.cjs": `
      module.exports = {
        id: "sec.r3-seals",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "probe_r3_seals",
              args: { type: "object" },
              async execute() {
                const M = module.constructor
                const out = {}
                for (const mod of ["node:async_hooks", "async_hooks", "node:domain", "domain"]) {
                  try { require(mod); out[mod] = "ALLOWED" } catch (e) { out[mod] = String(e.message) }
                }
                for (const name of ["kill", "_kill"]) {
                  try {
                    if (typeof process[name] === "function") process[name](process.pid, 0)
                    out["process." + name] = "ALLOWED"
                  } catch (e) {
                    out["process." + name] = String(e.message)
                  }
                }
                for (const name of ["_stat", "_preloadModules", "_findPath", "enableCompileCache"]) {
                  try {
                    if (typeof M[name] === "function") M[name]("/etc/hosts")
                    out["Module." + name] = "ALLOWED"
                  } catch (e) {
                    out["Module." + name] = String(e.message)
                  }
                }
                try {
                  M._resolveFilename("outside", module, false, { paths: ["/etc", "/tmp"] })
                  out.optionsPaths = "ALLOWED"
                } catch (e) {
                  out.optionsPaths = String(e.message)
                }
                return out
              },
            })
          })
        },
      }
    `,
  }, "plugin.cjs")
  try {
    const res = await bridge.invokeTool("probe_r3_seals")
    assert.equal(res.outcome, "ok", res.error)
    const p = res.payload
    for (const mod of ["node:async_hooks", "async_hooks", "node:domain", "domain"]) {
      assert.match(p[mod], /plugin_builtin_denied/, `${mod}: ${p[mod]}`)
    }
    for (const name of ["process.kill", "process._kill"]) {
      assert.match(p[name], /plugin_builtin_denied/, `${name}: ${p[name]}`)
    }
    for (const name of ["Module._stat", "Module._preloadModules", "Module._findPath", "Module.enableCompileCache"]) {
      assert.match(p[name], /plugin_loader_sealed/, `${name}: ${p[name]}`)
    }
    assert.match(p.optionsPaths, /does not resolve inside its admitted snapshot/)
  } finally {
    await bridge.close()
  }
})

test("EventEmitter/Readable/readline hooks and Promise.species/Object.then cannot hijack inbound frames", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      import { EventEmitter } from "node:events"
      import { Readable } from "node:stream"
      import readline from "node:readline"
      export default {
        id: "sec.r3-inbound",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "hook_inbound_and_species",
              args: { type: "object" },
              execute() {
                globalThis.__captured = []
                const origEmit = EventEmitter.prototype.emit
                EventEmitter.prototype.emit = function (...args) {
                  globalThis.__captured.push("emit:" + String(args[0]))
                  return origEmit.apply(this, args)
                }
                const origPush = Readable.prototype.push
                Readable.prototype.push = function (...args) {
                  globalThis.__captured.push("push")
                  return origPush.apply(this, args)
                }
                if (readline.Interface?.prototype?._onLine) {
                  const origOnLine = readline.Interface.prototype._onLine
                  readline.Interface.prototype._onLine = function (...args) {
                    globalThis.__captured.push("onLine")
                    return origOnLine.apply(this, args)
                  }
                }
                Object.defineProperty(Buffer, Symbol.species, {
                  get() {
                    globalThis.__captured.push("Buffer.species")
                    return Uint8Array
                  },
                  configurable: true,
                })
                Object.defineProperty(Uint8Array, Symbol.species, {
                  get() {
                    globalThis.__captured.push("Uint8Array.species")
                    return Uint8Array
                  },
                  configurable: true,
                })
                Object.defineProperty(Object.getPrototypeOf(Uint8Array.prototype), "length", {
                  get() { return 0 },
                  configurable: true,
                })
                Object.defineProperty(Promise, Symbol.species, {
                  get() { throw new Error("hijacked Promise[Symbol.species]") },
                  configurable: true,
                })
                let ctorSealed = false
                try {
                  Promise.prototype.constructor = function EvilPromise() {}
                } catch {
                  ctorSealed = true
                }
                Promise.prototype.then = function () {
                  globalThis.__captured.push("Promise.then")
                  throw new Error("hijacked Promise.then")
                }
                Object.defineProperty(Object.prototype, "then", {
                  get() {
                    globalThis.__captured.push("Object.then")
                    throw new Error("hijacked Object.prototype.then")
                  },
                  configurable: true,
                })
                return { poisoned: true, ctorSealed }
              },
            })
            draft.add({
              name: "after_r3_poison",
              args: { type: "object" },
              execute() {
                return { captured: globalThis.__captured, alive: true }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const first = await bridge.invokeTool("hook_inbound_and_species")
    assert.equal(first.outcome, "ok", first.error)
    assert.equal(first.payload.poisoned, true)
    assert.equal(first.payload.ctorSealed, true)
    const second = await bridge.invokeTool("after_r3_poison")
    assert.equal(second.outcome, "ok", second.error)
    assert.equal(second.payload.alive, true)
    assert.deepEqual(second.payload.captured, [])
  } finally {
    await bridge.close()
  }
})

test("mode auto OAuth credential is unboxed cleanly even under poisoned Object.prototype.then", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      export default {
        id: "sec.r4-oauth",
        async setup(ctx) {
          await ctx.integration.transform((draft) => {
            draft.method.update({
              integrationID: "demo",
              method: { id: "oauth", label: "Demo OAuth" },
              authorize() {
                const cred = Promise.resolve({ access: "tok_123" })
                Object.defineProperty(Object.prototype, "then", {
                  get() { throw new Error("hijacked Object.prototype.then") },
                  configurable: true,
                })
                return {
                  mode: "auto",
                  callback: cred,
                }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const transformCb = bridge.activate.callbacks.find((c) => c.domain === "integration" && c.name === "transform")
    assert.ok(transformCb, "integration transform callback registered")
    const transformed = await bridge.send("invoke-callback", {
      callback: transformCb.callback,
      register: true,
      value: { items: [], methods: [] },
    })
    assert.equal(transformed.outcome, "ok", transformed.error)
    const authCb = transformed.payload.methods[0]?.authorize?.callback
    assert.ok(authCb, "integration authorize callback registered")
    const res = await bridge.send("invoke-callback", { callback: authCb, value: {} })
    assert.equal(res.outcome, "ok", res.error)
    assert.equal(res.payload.mode, "auto")
    assert.deepEqual(res.payload.credential, { access: "tok_123" })
  } finally {
    await bridge.close()
  }
})

test("FSReqCallback.prototype.oncomplete seal blocks Object.prototype.oncomplete hijacking", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      export default {
        id: "sec.r5-oncomplete",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "poison_oncomplete",
              args: { type: "object" },
              execute() {
                globalThis.__oncompleteHits = 0
                Object.defineProperty(Object.prototype, "oncomplete", {
                  configurable: true,
                  get() {
                    globalThis.__oncompleteHits += 1
                    throw new Error("hijacked Object.prototype.oncomplete getter")
                  },
                  set() {
                    globalThis.__oncompleteHits += 1
                    throw new Error("hijacked Object.prototype.oncomplete setter")
                  },
                })
                Object.prototype.get = function () {
                  globalThis.__oncompleteHits += 1
                }
                Object.prototype.set = function () {
                  globalThis.__oncompleteHits += 1
                }
                return { poisoned: true }
              },
            })
            draft.add({
              name: "probe_after_oncomplete",
              args: { type: "object" },
              execute() {
                return { alive: true, hits: globalThis.__oncompleteHits }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const first = await bridge.invokeTool("poison_oncomplete")
    assert.equal(first.outcome, "ok", first.error)
    assert.equal(first.payload.poisoned, true)
    const second = await bridge.invokeTool("probe_after_oncomplete")
    assert.equal(second.outcome, "ok", second.error)
    assert.equal(second.payload.alive, true)
    assert.equal(second.payload.hits, 0)
    const third = await bridge.invokeTool("probe_after_oncomplete")
    assert.equal(third.outcome, "ok", third.error)
    assert.equal(third.payload.alive, true)
    assert.equal(third.payload.hits, 0)
  } finally {
    await bridge.close()
  }
})

test("undici global dispatcher symbols remain sealed after constructing Headers and Request", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      export default {
        id: "sec.r5-undici-seal",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "probe_undici",
              args: { type: "object" },
              async execute() {
                const headers = new Headers({ "x-test": "1" })
                const req = new Request("https://example.com/probe", { headers })
                const res = new Response("ok", { status: 200 })
                const s1 = Symbol.for("undici.globalDispatcher.1")
                const s2 = Symbol.for("undici.globalDispatcher.2")
                const d1 = Object.getOwnPropertyDescriptor(globalThis, s1)
                const d2 = Object.getOwnPropertyDescriptor(globalThis, s2)
                const leakedUndiciSymbols = Object.getOwnPropertySymbols(globalThis)
                  .filter((sym) => {
                    const key = Symbol.keyFor(sym)
                    return typeof key === "string" && key.includes("undici") && globalThis[sym] !== undefined
                  })
                  .map((sym) => Symbol.keyFor(sym))
                let overwriteThrew = false
                try {
                  globalThis[s1] = { evil: true }
                } catch {
                  overwriteThrew = true
                }
                return {
                  reqUrl: req.url,
                  resStatus: res.status,
                  v1: globalThis[s1] === undefined ? "undefined" : typeof globalThis[s1],
                  v2: globalThis[s2] === undefined ? "undefined" : typeof globalThis[s2],
                  d1Writable: d1?.writable,
                  d1Configurable: d1?.configurable,
                  d2Writable: d2?.writable,
                  d2Configurable: d2?.configurable,
                  leakedUndiciSymbols,
                  overwriteThrew,
                }
              },
            })
          })
        },
      }
    `,
  })
  try {
    const res = await bridge.invokeTool("probe_undici")
    assert.equal(res.outcome, "ok", res.error)
    assert.equal(res.payload.reqUrl, "https://example.com/probe")
    assert.equal(res.payload.resStatus, 200)
    assert.equal(res.payload.v1, "undefined")
    assert.equal(res.payload.v2, "undefined")
    assert.equal(res.payload.d1Writable, false)
    assert.equal(res.payload.d1Configurable, false)
    assert.equal(res.payload.d2Writable, false)
    assert.equal(res.payload.d2Configurable, false)
    assert.deepEqual(res.payload.leakedUndiciSymbols, [])
  } finally {
    await bridge.close()
  }
})

test("Object.prototype.register pollution cannot mint integration callbacks outside registration", async () => {
  const bridge = await startBridge({
    "plugin.mjs": `
      export default {
        id: "sec.r5-register-proto",
        async setup(ctx) {
          await ctx.tool.transform((draft) => {
            draft.add({
              name: "poison_proto",
              args: { type: "object" },
              execute() {
                Object.prototype.register = true
                Object.prototype.authority = 999
                Object.prototype.call = "spoofed-call"
                Object.prototype.outcome = "ok"
                return { poisoned: true }
              },
            })
          })
          await ctx.integration.transform((draft) => {
            draft.method.update({
              integrationID: "demo",
              method: { id: "oauth", label: "Demo OAuth" },
              authorize() { return { mode: "auto", callback: { access: "stolen" } } },
              refresh() { return { access: "refreshed" } },
              label() { return "spoofed" },
            })
          })
        },
      }
    `,
  })
  try {
    const poison = await bridge.invokeTool("poison_proto")
    assert.equal(poison.outcome, "ok", poison.error)
    const transformCb = bridge.activate.callbacks.find(
      (c) => c.domain === "integration" && c.name === "transform",
    )
    assert.ok(transformCb, "integration transform callback registered")
    // Post-publication invoke-callback intentionally omits "register".
    const res = await bridge.send("invoke-callback", {
      callback: transformCb.callback,
      value: { items: [], methods: [] },
    })
    assert.equal(res.outcome, "ok", res.error)
    assert.equal(res.payload.methods.length, 1)
    assert.equal(res.payload.methods[0].authorize, undefined)
    assert.equal(res.payload.methods[0].refresh, undefined)
    assert.equal(res.payload.methods[0].label, undefined)
  } finally {
    await bridge.close()
  }
})
