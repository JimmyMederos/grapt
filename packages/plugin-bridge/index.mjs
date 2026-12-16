import { AsyncLocalStorage } from "node:async_hooks"
import * as crypto from "node:crypto"
import * as fs from "node:fs"
import Module from "node:module"
import path from "node:path"
import * as urls from "node:url"
import { format as formatValue, types as utilTypes } from "node:util"

const PROTOCOL_VERSION = 2
// Callback tokens cross JSON as safe integers. Reserve a disjoint range
// per generation, including for one-use callbacks created after activation.
const CALLBACKS_PER_GENERATION = 2 ** 24

// Guest code shares this realm and may replace any prototype method or global
// after it loads. Every check that decides what a plugin may load uses these
// snapshots, taken before any guest module exists, never live lookups.
// Built-in imports are live bindings a guest can re-point through
// module.syncBuiltinESMExports(), so each is read once, here.
const uncurry = Function.prototype.bind.bind(Function.prototype.call)
const createHash = crypto.createHash
const randomFillSync = crypto.randomFillSync
const readFd = fs.read
const readFileSync = fs.readFileSync
const writeSync = fs.writeSync
const scheduleTimer = setTimeout
const builtinModules = Module.builtinModules
const registerHooks = Module.registerHooks
const realModuleLoad = Module._load.bind(Module)
const realModuleCompile = uncurry(Module.prototype._compile)
const realResolveFilename = Module._resolveFilename.bind(Module)
const dateGetTime = uncurry(Date.prototype.getTime)
const isNativePromise = utilTypes.isPromise
const SHA256_PATTERN = /^[0-9a-f]{64}$/
const defineProperties = Object.defineProperties
const mathMin = Math.min
const mathFloor = Math.floor
const bufferFrom = Buffer.from
const bufferConcat = Buffer.concat
const HeadersCtor = Headers
const headersForEach = uncurry(Headers.prototype.forEach)
const headersGet = uncurry(Headers.prototype.get)
const headersDelete = uncurry(Headers.prototype.delete)
const fileURLToPath = urls.fileURLToPath
const pathToFileURL = urls.pathToFileURL
const hasOwn = Object.hasOwn
const symbolFor = Symbol.for
const freeze = Object.freeze
const createObject = Object.create
const defineProperty = Object.defineProperty
const getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor
const getPrototypeOf = Object.getPrototypeOf
const ObjectPrototype = Object.prototype
const objectKeys = Object.keys
const objectEntries = Object.entries
const isArray = Array.isArray
const arrayIncludes = uncurry(Array.prototype.includes)
const arraySlice = uncurry(Array.prototype.slice)
const arraySome = uncurry(Array.prototype.some)
const arrayPush = uncurry(Array.prototype.push)
const arrayPop = uncurry(Array.prototype.pop)
const toText = String
const ErrorCtor = Error
const DateCtor = Date
const dateToISOString = uncurry(Date.prototype.toISOString)
const PromiseCtor = Promise
const promiseReject = Promise.reject.bind(Promise)
defineProperty(PromiseCtor.prototype, "constructor", {
  value: PromiseCtor,
  writable: false,
  configurable: false,
})
function defineReadonlyData(target, key, value) {
  const desc = createObject(null)
  desc.value = value
  desc.writable = false
  desc.configurable = false
  defineProperty(target, key, desc)
}
function boxValue(value) {
  const box = createObject(null)
  box.value = value
  return box
}

async function afterPromise(promise, cleanup) {
  try {
    return boxValue(await promise)
  } finally {
    cleanup()
  }
}
const stringify = JSON.stringify
const parseJson = JSON.parse
const isSafeInteger = Number.isSafeInteger
const isFiniteNumber = Number.isFinite
const byteLength = Buffer.byteLength
const allocSlow = Buffer.allocUnsafeSlow
const bufferWrite = uncurry(Buffer.prototype.write)
const bufferFill = uncurry(Buffer.prototype.fill)
const bufferCopy = uncurry(Buffer.prototype.copy)
const bufferToString = uncurry(Buffer.prototype.toString)
const waitOn = Atomics.wait
const exitProcess = process.exit.bind(process)
const startsWith = uncurry(String.prototype.startsWith)
const endsWith = uncurry(String.prototype.endsWith)
const includesText = uncurry(String.prototype.includes)
const indexOfText = uncurry(String.prototype.indexOf)
const lastIndexOfText = uncurry(String.prototype.lastIndexOf)
const sliceText = uncurry(String.prototype.slice)
const lowerText = uncurry(String.prototype.toLowerCase)
const splitText = uncurry(String.prototype.split)
const joinParts = uncurry(Array.prototype.join)
const regexTest = uncurry(RegExp.prototype.test)
const mapGet = uncurry(Map.prototype.get)
const mapHas = uncurry(Map.prototype.has)
const mapSet = uncurry(Map.prototype.set)
const mapDelete = uncurry(Map.prototype.delete)
const mapClear = uncurry(Map.prototype.clear)
const mapSize = uncurry(getOwnPropertyDescriptor(Map.prototype, "size").get)
const mapValues = uncurry(Map.prototype.values)
const mapIteratorNext = uncurry(Object.getPrototypeOf(new Map().values()).next)
const SetCtor = Set
const setHas = uncurry(Set.prototype.has)
const setAdd = uncurry(Set.prototype.add)
const setDelete = uncurry(Set.prototype.delete)
const hashPrototype = Object.getPrototypeOf(createHash("sha256"))
const hashUpdate = uncurry(hashPrototype.update)
const hashDigest = uncurry(hashPrototype.digest)
const sha256 = (bytes) => hashDigest(hashUpdate(createHash("sha256"), bytes), "hex")
const storeOf = uncurry(AsyncLocalStorage.prototype.getStore)
const runWith = uncurry(AsyncLocalStorage.prototype.run)
const pathRelative = path.relative
const pathIsAbsolute = path.isAbsolute
const pathJoin = path.join
const pathPosixExtname = path.posix.extname
const pathSeparator = path.sep
const UrlCtor = URL
const urlHref = uncurry(getOwnPropertyDescriptor(URL.prototype, "href").get)
const urlOrigin = uncurry(getOwnPropertyDescriptor(URL.prototype, "origin").get)
const AbortControllerCtor = AbortController
const abortControllerAbort = uncurry(AbortController.prototype.abort)
const abortControllerSignal = uncurry(getOwnPropertyDescriptor(AbortController.prototype, "signal").get)
const WINDOWS = process.platform === "win32"

function nameSet(names) {
  const set = createObject(null)
  for (const name of names) set[name] = true
  return freeze(set)
}

function isDateObject(value) {
  try {
    dateGetTime(value)
    return true
  } catch {
    return false
  }
}

function safeStringify(value, seen = new SetCtor()) {
  if (value === null) return "null"
  const kind = typeof value
  if (kind === "string" || kind === "boolean") return stringify(value)
  if (kind === "number") return isFiniteNumber(value) ? stringify(value) : "null"
  if (kind === "bigint") throw new ErrorCtor("Do not know how to serialize a BigInt")
  if (kind !== "object") return undefined
  if (isDateObject(value)) return stringify(dateToISOString(value))
  if (setHas(seen, value)) throw new ErrorCtor("Converting circular structure to JSON")
  setAdd(seen, value)
  try {
    if (isArray(value)) {
      const parts = []
      for (let i = 0; i < value.length; i++) {
        const item = safeStringify(value[i], seen)
        arrayPush(parts, item === undefined ? "null" : item)
      }
      return "[" + joinParts(parts, ",") + "]"
    }
    const keys = objectKeys(value)
    const parts = []
    for (let i = 0; i < keys.length; i++) {
      const key = keys[i]
      const encoded = safeStringify(value[key], seen)
      if (encoded !== undefined) arrayPush(parts, stringify(key) + ":" + encoded)
    }
    return "{" + joinParts(parts, ",") + "}"
  } finally {
    setDelete(seen, value)
  }
}

// The protocol owns stdout. Guest console output and stray stdout writes go to
// stderr, which the supervisor discards, before any guest module can load.
// A guest can still write fd 1 directly (fs.writeSync(1, ...)), so every frame
// carries a per-launch channel token the guest never sees and starts on a
// fresh line; the supervisor discards any line without the token.
// Frames go straight to the descriptor through the snapshotted writeSync in
// private non-pooled allocations that are zeroed immediately afterward so the
// shared 8 KiB Buffer slab never retains CHANNEL or frame contents.
const writeDiagnostic = process.stderr.write.bind(process.stderr)
const rawChannel = allocSlow(16)
let CHANNEL
try {
  randomFillSync(rawChannel)
  CHANNEL = bufferToString(rawChannel, "hex")
} finally {
  bufferFill(rawChannel, 0)
}
const descriptorPause = new Int32Array(new SharedArrayBuffer(4))
function writeDescriptor(text) {
  const total = byteLength(text, "utf8")
  if (total === 0) return
  const bytes = allocSlow(total)
  defineReadonlyData(bytes, "length", total)
  defineReadonlyData(bytes, "byteLength", total)
  try {
    bufferWrite(bytes, text, 0, total, "utf8")
    let offset = 0
    while (offset < total) {
      try {
        offset += writeSync(1, bytes, offset, total - offset)
      } catch (error) {
        // The descriptor is non-blocking: wait out a full pipe. Any other
        // failure means the supervisor is gone, and so is the protocol.
        if (error?.code !== "EAGAIN") exitProcess(74)
        waitOn(descriptorPause, 0, 0, 1)
      }
    }
  } finally {
    bufferFill(bytes, 0)
  }
}
writeDescriptor(safeStringify({ __proto__: null, kind: "bridge-hello", version: PROTOCOL_VERSION, channel: CHANNEL }) + "\n")
const writeProtocol = (frame) => writeDescriptor("\n" + CHANNEL + " " + frame)
process.stdout.write = (chunk, encoding, callback) => writeDiagnostic(chunk, encoding, callback)
for (const method of ["log", "info", "debug", "warn", "error", "trace", "dir", "dirxml", "table"]) {
  console[method] = (...values) => {
    try { writeDiagnostic(formatValue(...values) + "\n") } catch {}
  }
}

const authority = new AsyncLocalStorage()
const pins = new Map()
const foldedPins = new Map()
const callbacks = new Map()
const hostRequests = new Map()
const aborts = new Map()
let limits = { frame_bytes: 1024 * 1024, registrations: 128, pending_responses: 8 }
let networkRequests = 0
let pendingNetwork = 0
let generation
let root
let entrypoint
let loadedPlugin
let plugin
let callbackSequence = 1
let hostSequence = 1

function encodeFrame(value) {
  const encoded = safeStringify(value)
  if (encoded === undefined || byteLength(encoded) + CHANNEL.length + 2 > limits.frame_bytes) return undefined
  return encoded + "\n"
}

function response(request, outcome, payload = null, error = undefined) {
  const reqObj = ownObject(request)
  const value = {
    __proto__: null,
    version: PROTOCOL_VERSION,
    generation: ownProp(reqObj, "generation"),
    correlation: ownProp(reqObj, "correlation"),
    outcome,
    payload,
  }
  if (error !== undefined) value.error = sliceText(error, 0, 4096)
  let frame
  let refusal = "bridge response exceeds the frame bound"
  try {
    frame = encodeFrame(value)
  } catch {
    refusal = "bridge response could not be serialized"
  }
  if (frame === undefined) {
    value.outcome = "error"
    value.payload = null
    value.error = refusal
    frame = encodeFrame(value)
  }
  if (frame !== undefined) writeProtocol(frame)
}

function hostCallBoxed(operation, payload = createObject(null)) {
  if (mapSize(hostRequests) >= limits.pending_responses) {
    return promiseReject(new ErrorCtor("plugin host requests exceed the pending-response bound"))
  }
  const correlation = hostSequence++
  const envelope = createObject(null)
  envelope.kind = "host-request"
  envelope.version = PROTOCOL_VERSION
  envelope.generation = generation
  envelope.correlation = correlation
  envelope.operation = operation
  envelope.payload = payload
  envelope.authority = storeOf(authority)?.authority ?? null
  const frame = encodeFrame(envelope)
  if (frame === undefined) return promiseReject(new ErrorCtor("plugin host request exceeds the frame bound"))
  return new PromiseCtor((resolve, reject) => {
    mapSet(hostRequests, correlation, { resolve, reject })
    writeProtocol(frame)
  })
}

async function hostCall(operation, payload = createObject(null)) {
  return (await hostCallBoxed(operation, payload)).value
}

// HTTP(S) always crosses the host's declaration-bound broker. Native socket
// APIs are denied below and by the OS, including imports through dependencies.
const requestType = Request
const responseType = Response
const fetchBodyLimit = () => mathMin(128 * 1024, mathFloor(limits.frame_bytes / 8))

function collectHeaders(headers) {
  const entries = []
  headersForEach(headers, (value, key) => { arrayPush(entries, [key, value]) })
  return entries
}

async function boundedRequestBody(request) {
  if (request.body === null) return null
  const reader = request.body.getReader()
  const chunks = []
  let size = 0
  try {
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      size += value.byteLength
      if (size > fetchBodyLimit()) throw new ErrorCtor("plugin_network_body: request body exceeds the broker bound")
      arrayPush(chunks, bufferFrom(value))
    }
  } finally {
    try { await reader.cancel() } catch {}
    reader.releaseLock()
  }
  return bufferToString(bufferConcat(chunks, size), "base64")
}

function abortableNetwork(pending, signal) {
  return new PromiseCtor((resolve, reject) => {
    const abort = () => reject(signal.reason)
    signal.addEventListener("abort", abort, { __proto__: null, once: true })
    if (signal.aborted) abort()
    void (async () => {
      try {
        const boxed = await pending
        resolve(boxed)
      } catch (error) {
        reject(error)
      } finally {
        signal.removeEventListener("abort", abort)
      }
    })()
  })
}

async function brokerFetch(input, init) {
  const original = new requestType(input, init)
  original.signal.throwIfAborted()
  const body = await boundedRequestBody(original)
  let url = original.url
  let method = original.method
  let encodedBody = body
  const headers = new HeadersCtor(original.headers)
  for (let hop = 0; hop <= 10; hop++) {
    original.signal.throwIfAborted()
    if (pendingNetwork >= limits.pending_responses) {
      throw new ErrorCtor("plugin_network_busy: the bounded fetch queue is full; wait for an outstanding request to finish")
    }
    pendingNetwork++
    const pending = afterPromise(hostCallBoxed("network-fetch", {
      __proto__: null, url, method, headers: collectHeaders(headers), body: encodedBody,
    }), () => { pendingNetwork-- })
    const result = (await abortableNetwork(pending, original.signal)).value.value
    original.signal.throwIfAborted()
    const location = headersGet(new HeadersCtor(result.headers), "location")
    if (arrayIncludes([301, 302, 303, 307, 308], result.status) && location !== null) {
      if (original.redirect === "error") throw new ErrorCtor("plugin_network_redirect: redirects are disabled for this request")
      if (original.redirect !== "manual") {
        if (hop === 10) throw new ErrorCtor("plugin_network_redirect: exceeded 10 redirects")
        const next = new UrlCtor(location, url)
        if (urlOrigin(next) !== urlOrigin(new UrlCtor(url))) {
          headersDelete(headers, "authorization")
          headersDelete(headers, "cookie")
        }
        if ((result.status === 303 && method !== "HEAD") || (arrayIncludes([301, 302], result.status) && method === "POST")) {
          method = "GET"
          encodedBody = null
          headersDelete(headers, "content-type")
        }
        url = urlHref(next)
        continue
      }
    }
    const response = new responseType(
      method === "HEAD" || arrayIncludes([204, 205, 304], result.status) ? null : bufferFrom(result.body, "base64"),
      { __proto__: null, status: result.status, headers: result.headers },
    )
    defineProperties(response, {
      __proto__: null,
      url: { __proto__: null, value: url },
      redirected: { __proto__: null, value: hop > 0 },
    })
    return response
  }
  throw new ErrorCtor("plugin_network_redirect: exceeded redirect bound")
}
async function containedFetch(input, init) {
  if (networkRequests >= limits.pending_responses || pendingNetwork >= limits.pending_responses) {
    throw new ErrorCtor("plugin_network_busy: the bounded fetch queue is full; wait for an outstanding request to finish")
  }
  networkRequests++
  try { return await brokerFetch(input, init) }
  finally { networkRequests-- }
}
defineProperty(globalThis, "fetch", {
  __proto__: null,
  value: containedFetch,
  writable: false,
  configurable: false,
})
for (const name of ["WebSocket", "EventSource"]) {
  if (!(name in globalThis)) continue
  defineProperty(globalThis, name, {
    __proto__: null,
    value: function () {
      throw new ErrorCtor(`plugin_network_api_denied: ${name} is unavailable; use fetch and declare the HTTP(S) origin in this plugin's permissions.network`)
    },
    writable: false,
    configurable: false,
  })
}
// Node's bundled undici populates globalThis[Symbol.for("undici.globalDispatcher.1" | ".2")]
// when Headers/Request/Response are first touched above. Seal both symbols to
// undefined before any guest module loads so plugins cannot reach undici's
// raw Agent (.dispatch/.request/.connect) to bypass brokerFetch.
for (const key of ["undici.globalDispatcher.1", "undici.globalDispatcher.2"]) {
  defineProperty(globalThis, symbolFor(key), {
    __proto__: null,
    value: undefined,
    writable: false,
    enumerable: false,
    configurable: false,
  })
}

function diagnostic(error) {
  try {
    const message = toText(error !== null && typeof error === "object" && typeof error.message === "string" ? error.message : error)
    const code = error?.code
    if (code === "ERR_ACCESS_DENIED" || code === "EACCES" || code === "EPERM") {
      return `plugin_filesystem_denied: ${message}; declare the required workspace path in this plugin's permissions.read or permissions.write in user-global or launch-explicit configuration`
    }
    return message
  } catch {
    return "plugin error could not be described"
  }
}

// ---------------------------------------------------------------------------
// Pinned module loading. Every module and package.json read is verified
// against the admitted snapshot; nothing outside it can resolve or load.

// Underscored built-ins are Node's internal HTTP, TLS and stream-socket
// implementations; each reaches the same sockets as its public module, so all
// of them are denied by name shape rather than listed one by one. tty opens
// raw descriptors, including the protocol's own.
const DENIED_BUILTINS = nameSet([
  "async_hooks", "child_process", "cluster", "domain", "inspector", "inspector/promises", "module",
  "repl", "trace_events", "v8", "vm", "wasi", "worker_threads", "sqlite", "test", "test/reporters",
  "net", "http", "http2", "https", "tls", "dgram", "dns", "dns/promises", "tty",
])
const BUILTINS = nameSet(builtinModules)
const LOADABLE = [".js", ".mjs", ".cjs", ".json"]
const packageCache = new Map()

function builtinName(specifier) {
  const scheme = startsWith(specifier, "node:")
  const name = scheme ? sliceText(specifier, 5) : specifier
  return scheme || hasOwn(BUILTINS, name) ? name : undefined
}

function allowedBuiltin(specifier) {
  specifier = toText(specifier)
  const name = builtinName(specifier)
  if (name === undefined) return undefined
  if (hasOwn(DENIED_BUILTINS, name) || startsWith(name, "_") || !hasOwn(BUILTINS, name)) {
    throw new ErrorCtor(`plugin_builtin_denied: denied built-in ${specifier}; use fetch with an exact permissions.network HTTP(S) origin; process and runtime escape APIs are unavailable`)
  }
  return `node:${name}`
}

for (const name of ["binding", "_linkedBinding", "dlopen", "_getActiveHandles", "_getActiveRequests", "_debugProcess", "_debugEnd", "kill", "_kill"]) {
  if (!(name in process)) continue
  defineProperty(process, name, {
    value(target) {
      throw new ErrorCtor(`plugin_builtin_denied: process.${name}(${toText(target)}) is unavailable in the plugin bridge`)
    },
    writable: false,
    configurable: false,
  })
}
if ("getBuiltinModule" in process) {
  defineProperty(process, "getBuiltinModule", {
    value(id) {
      throw new ErrorCtor(`plugin_builtin_denied: denied built-in ${toText(id)}; process.getBuiltinModule is unavailable in the plugin bridge`)
    },
    writable: false,
    configurable: false,
  })
}

function pinKey(relative) {
  return WINDOWS ? lowerText(relative) : relative
}

function pinFor(relative) {
  return mapHas(pins, relative) ? relative : mapGet(foldedPins, pinKey(relative))
}

function relativeTo(absolute) {
  const relative = pathRelative(root, absolute)
  if (relative === "" || startsWith(relative, "..") || pathIsAbsolute(relative)) return undefined
  return joinParts(splitText(relative, pathSeparator), "/")
}

function readPinned(relative) {
  const key = pinFor(relative)
  if (key === undefined) throw new ErrorCtor(`plugin module ${relative} is not part of the admitted snapshot`)
  const pin = mapGet(pins, key)
  const bytes = readFileSync(pathJoin(root, joinParts(splitText(key, "/"), pathSeparator)), { __proto__: null, flag: "r" })
  const actual = sha256(bytes)
  if (bytes.length !== pin.bytes || actual !== pin.sha256) {
    throw new ErrorCtor(`plugin module ${key} changed after trust validation`)
  }
  return bytes
}

const SCHEME_PATTERN = /^[a-z][a-z0-9+.-]*:/i

function packageJson(directory) {
  const relative = directory === "" ? "package.json" : `${directory}/package.json`
  if (pinFor(relative) === undefined) return undefined
  if (!mapHas(packageCache, relative)) {
    try {
      mapSet(packageCache, relative, parseJson(bufferToString(readPinned(relative), "utf8")))
    } catch (error) {
      throw new ErrorCtor(`plugin package manifest ${relative} is invalid: ${error.message}`)
    }
  }
  return mapGet(packageCache, relative)
}

function joinRelative(base, addition) {
  const parts = []
  const raw = splitText(`${base}/${addition}`, "/")
  for (let i = 0; i < raw.length; i++) {
    const part = raw[i]
    if (part === "" || part === ".") continue
    if (part === "..") {
      if (parts.length === 0) return undefined
      arrayPop(parts)
    } else {
      arrayPush(parts, part)
    }
  }
  return joinParts(parts, "/")
}

function resolveFile(relative) {
  if (relative === undefined) return undefined
  if (pinFor(relative) !== undefined && arrayIncludes(LOADABLE, pathPosixExtname(relative))) return pinFor(relative)
  for (let i = 0; i < LOADABLE.length; i++) {
    const extension = LOADABLE[i]
    if (pinFor(relative + extension) !== undefined) return pinFor(relative + extension)
  }
  const manifest = packageJson(relative)
  if (typeof manifest?.main === "string") {
    const main = resolveFile(joinRelative(relative, manifest.main))
    if (main !== undefined) return main
  }
  for (let i = 0; i < LOADABLE.length; i++) {
    const extension = LOADABLE[i]
    const index = relative === "" ? `index${extension}` : `${relative}/index${extension}`
    if (pinFor(index) !== undefined) return pinFor(index)
  }
  return undefined
}

function exportTarget(target, conditions, substitution) {
  if (typeof target === "string") {
    if (!startsWith(target, "./")) return undefined
    return substitution === undefined ? target : joinParts(splitText(target, "*"), substitution)
  }
  if (isArray(target)) {
    for (let i = 0; i < target.length; i++) {
      const resolved = exportTarget(target[i], conditions, substitution)
      if (resolved !== undefined) return resolved
    }
    return undefined
  }
  if (target && typeof target === "object") {
    const entries = objectEntries(target)
    for (let i = 0; i < entries.length; i++) {
      const condition = entries[i][0]
      const value = entries[i][1]
      if (condition === "default" || arrayIncludes(conditions, condition)) {
        const resolved = exportTarget(value, conditions, substitution)
        if (resolved !== undefined) return resolved
      }
    }
  }
  return undefined
}

function resolveExports(directory, exports, subpath, conditions) {
  const map = typeof exports === "string" || isArray(exports) ||
    (exports && typeof exports === "object" && !arraySome(objectKeys(exports), (key) => startsWith(key, ".")))
    ? { ".": exports }
    : exports
  if (hasOwn(map, subpath)) return exportTarget(map[subpath], conditions)
  let best
  const keys = objectKeys(map)
  for (let i = 0; i < keys.length; i++) {
    const key = keys[i]
    const star = indexOfText(key, "*")
    if (star < 0) continue
    const prefix = sliceText(key, 0, star)
    const suffix = sliceText(key, star + 1)
    if (startsWith(subpath, prefix) && endsWith(subpath, suffix) && subpath.length >= key.length - 1 &&
        (best === undefined || prefix.length > best.prefix.length)) {
      best = { key, prefix, substitution: sliceText(subpath, prefix.length, subpath.length - suffix.length) }
    }
  }
  if (best === undefined) return undefined
  return exportTarget(map[best.key], conditions, best.substitution)
}

function resolveBare(specifier, parentDirectory, conditions) {
  const parts = splitText(specifier, "/")
  const nameLength = startsWith(specifier, "@") ? 2 : 1
  if (parts.length < nameLength || arraySome(arraySlice(parts, 0, nameLength), (part) => part === "" || part === "." || part === "..")) {
    return undefined
  }
  const name = joinParts(arraySlice(parts, 0, nameLength), "/")
  const rest = joinParts(arraySlice(parts, nameLength), "/")
  let directory = parentDirectory
  for (;;) {
    const candidate = directory === "" ? `node_modules/${name}` : `${directory}/node_modules/${name}`
    const manifest = packageJson(candidate)
    if (manifest !== undefined || resolveFile(candidate) !== undefined) {
      if (manifest?.exports !== undefined) {
        const target = resolveExports(candidate, manifest.exports, rest === "" ? "." : `./${rest}`, conditions)
        return target === undefined ? undefined : resolveFile(joinRelative(candidate, target))
      }
      return resolveFile(rest === "" ? candidate : joinRelative(candidate, rest))
    }
    if (directory === "") return undefined
    directory = includesText(directory, "/") ? sliceText(directory, 0, lastIndexOfText(directory, "/")) : ""
  }
}

function resolvePinned(specifier, parentRelative, conditions) {
  specifier = toText(specifier)
  const builtin = allowedBuiltin(specifier)
  if (builtin !== undefined) return builtin
  const parentDirectory = includesText(parentRelative, "/") ? sliceText(parentRelative, 0, lastIndexOfText(parentRelative, "/")) : ""
  let relative
  if (startsWith(specifier, "file:")) {
    relative = resolveFile(relativeTo(fileURLToPath(specifier)))
  } else if (startsWith(specifier, "./") || startsWith(specifier, "../") || specifier === "." || specifier === "..") {
    relative = resolveFile(joinRelative(parentDirectory, specifier))
  } else if (pathIsAbsolute(specifier)) {
    relative = resolveFile(relativeTo(specifier))
  } else if (regexTest(SCHEME_PATTERN, specifier)) {
    throw new ErrorCtor(`plugin import scheme is not admitted: ${sliceText(specifier, 0, 64)}`)
  } else {
    relative = resolveBare(specifier, parentDirectory, conditions)
  }
  if (relative === undefined) {
    throw new ErrorCtor(
      `plugin ${loadedPlugin ?? "module"} import ${sliceText(stringify(specifier), 0, 256)} does not resolve inside its admitted snapshot; vendor dependencies under the plugin directory as regular files`,
    )
  }
  return urlHref(pathToFileURL(pathJoin(root, joinParts(splitText(relative, "/"), pathSeparator))))
}

function moduleFormat(relative) {
  const extension = pathPosixExtname(relative)
  if (extension === ".mjs") return "module"
  if (extension === ".cjs") return "commonjs"
  if (extension === ".json") return "json"
  let directory = includesText(relative, "/") ? sliceText(relative, 0, lastIndexOfText(relative, "/")) : ""
  for (;;) {
    const manifest = packageJson(directory)
    if (manifest !== undefined) return manifest.type === "module" ? "module" : "commonjs"
    if (directory === "") return "commonjs"
    directory = includesText(directory, "/") ? sliceText(directory, 0, lastIndexOfText(directory, "/")) : ""
  }
}

function installLoader() {
  registerHooks({
    resolve(specifier, context, nextResolve) {
      if (root === undefined) return nextResolve(specifier, context)
      specifier = toText(specifier)
      const parentUrl = context?.parentURL
      const parent = typeof parentUrl === "string" && startsWith(parentUrl, "file:")
        ? relativeTo(fileURLToPath(parentUrl))
        : undefined
      if (
        parent === undefined &&
        allowedBuiltin(specifier) === undefined &&
        !startsWith(specifier, "file:") &&
        !(pathIsAbsolute(specifier) && relativeTo(specifier) !== undefined)
      ) {
        throw new ErrorCtor(`plugin import ${sliceText(specifier, 0, 128)} has no admitted parent module`)
      }
      const conditions = context?.conditions ?? ["node", "import"]
      return { url: resolvePinned(specifier, parent ?? entrypoint, conditions), shortCircuit: true }
    },
    load(url, context, nextLoad) {
      url = toText(url)
      if (startsWith(url, "node:")) {
        allowedBuiltin(url)
        return nextLoad(url, context)
      }
      if (!startsWith(url, "file:")) throw new ErrorCtor(`plugin module URL is not admitted: ${sliceText(url, 0, 64)}`)
      const relative = relativeTo(fileURLToPath(url))
      if (relative === undefined) throw new ErrorCtor("plugin module is outside its admitted snapshot")
      return { format: moduleFormat(relative), source: readPinned(relative), shortCircuit: true }
    },
  })
  // Hooks run newest first, so a guest's own registration would answer before
  // these and could short-circuit every check above. CommonJS still reaches the
  // module constructor (module.constructor), so every CJS loader surface is
  // sealed here against direct invocation or mutation.
  for (const name of ["registerHooks", "register", "createRequire", "syncBuiltinESMExports", "runMain", "_stat", "_preloadModules", "_findPath", "enableCompileCache"]) {
    if (!(name in Module)) continue
    defineProperty(Module, name, {
      value() {
        throw new ErrorCtor(`plugin_loader_sealed: the plugin bridge owns module loading; Module.${name} is unavailable`)
      },
      writable: false,
      configurable: false,
    })
  }
  const sealedExtensions = createObject(null)
  const compilePinnedJs = (mod, filename) => {
    const relative = typeof filename === "string" ? relativeTo(filename) : undefined
    if (relative === undefined) {
      throw new ErrorCtor("plugin_loader_sealed: CJS module is outside its admitted snapshot")
    }
    realModuleCompile(mod, bufferToString(readPinned(relative), "utf8"), filename)
  }
  for (const ext of [".js", ".cjs"]) {
    defineProperty(sealedExtensions, ext, {
      value: compilePinnedJs,
      writable: false,
      configurable: false,
      enumerable: true,
    })
  }
  defineProperty(sealedExtensions, ".json", {
    value(mod, filename) {
      const relative = typeof filename === "string" ? relativeTo(filename) : undefined
      if (relative === undefined) {
        throw new ErrorCtor("plugin_loader_sealed: JSON module is outside its admitted snapshot")
      }
      mod.exports = parseJson(bufferToString(readPinned(relative), "utf8"))
    },
    writable: false,
    configurable: false,
    enumerable: true,
  })
  defineProperty(sealedExtensions, ".node", {
    value() {
      throw new ErrorCtor("plugin_loader_sealed: native addons are unavailable in the plugin bridge")
    },
    writable: false,
    configurable: false,
    enumerable: true,
  })
  freeze(sealedExtensions)
  defineProperty(Module, "_extensions", {
    value: sealedExtensions,
    writable: false,
    configurable: false,
  })
  defineProperty(Module, "_resolveFilename", {
    value(request, parent, isMain, options) {
      const spec = toText(request)
      const builtin = allowedBuiltin(spec)
      if (builtin === undefined) {
        const parentPath = parent && typeof parent.filename === "string"
          ? parent.filename
          : (parent && typeof parent.id === "string" ? parent.id : undefined)
        const parentRelative = parentPath !== undefined ? relativeTo(parentPath) : undefined
        if (parentRelative === undefined && !pathIsAbsolute(spec) && !startsWith(spec, "file:")) {
          throw new ErrorCtor(`plugin_loader_sealed: Module._resolveFilename(${sliceText(stringify(spec), 0, 128)}) is refused`)
        }
        resolvePinned(spec, parentRelative ?? entrypoint, ["node", "require"])
      }
      return realResolveFilename(spec, parent, isMain)
    },
    writable: false,
    configurable: false,
  })
  defineProperty(Module, "_load", {
    value(request, parent, isMain) {
      const spec = toText(request)
      const parentPath = parent && typeof parent.filename === "string"
        ? parent.filename
        : (parent && typeof parent.id === "string" ? parent.id : undefined)
      const parentRelative = parentPath !== undefined ? relativeTo(parentPath) : undefined
      const builtin = allowedBuiltin(spec)
      if (builtin !== undefined) {
        if (parentRelative === undefined) {
          throw new ErrorCtor(`plugin_loader_sealed: direct Module._load(${sliceText(stringify(spec), 0, 128)}) is refused`)
        }
        return realModuleLoad(spec, parent, isMain)
      }
      if (parentRelative === undefined && !pathIsAbsolute(spec) && !startsWith(spec, "file:")) {
        throw new ErrorCtor(`plugin_loader_sealed: direct Module._load(${sliceText(stringify(spec), 0, 128)}) is refused`)
      }
      resolvePinned(spec, parentRelative ?? entrypoint, ["node", "require"])
      return realModuleLoad(spec, parent, isMain)
    },
    writable: false,
    configurable: false,
  })
}

// ---------------------------------------------------------------------------
// Plugin context.

function callback(fn, effect, domain = undefined, name = undefined) {
  if (mapSize(callbacks) >= limits.registrations) throw new ErrorCtor("plugin callback registrations exceed the bound")
  if (callbackSequence >= CALLBACKS_PER_GENERATION) throw new ErrorCtor("plugin callback identities exhausted")
  const id = generation * CALLBACKS_PER_GENERATION + callbackSequence++
  mapSet(callbacks, id, { fn, effect, domain, name })
  return id
}

function registration(dispose = () => {}) {
  return { dispose: async () => dispose() }
}

function retainedCallback(registrations, domain, name, fn, effect) {
  const id = callback(fn, effect, domain, name)
  const row = { domain, name, callback: id }
  registrations.callbacks.push(row)
  return registration(() => {
    mapDelete(callbacks, id)
    const index = registrations.callbacks.indexOf(row)
    if (index >= 0) registrations.callbacks.splice(index, 1)
  })
}

function requiredEnvelope(value, domain) {
  if (!value || typeof value !== "object" || isArray(value)) {
    throw new ErrorCtor(`${domain}.transform received a malformed host draft`)
  }
  return value
}

function requiredArray(value, key, domain) {
  const items = requiredEnvelope(value, domain)[key]
  if (!isArray(items)) throw new ErrorCtor(`${domain}.transform host draft omitted ${key}`)
  return items
}

function keyedDraft(items, key) {
  const get = (id) => items.find((item) => item?.[key] === id)
  return {
    list: () => items,
    get,
    update: (id, update) => {
      const item = get(id)
      if (item !== undefined) update(item)
    },
    remove: (id) => {
      const index = items.findIndex((item) => item?.[key] === id)
      if (index >= 0) items.splice(index, 1)
    },
  }
}

function transformDraft(domain, value, effect, register = false) {
  const envelope = requiredEnvelope(value, domain)
  const owner = loadedPlugin
  if (domain === "agent") {
    const draft = keyedDraft(requiredArray(envelope, "items", domain), "id")
    return { ...draft, default: (id) => { envelope.default = id ?? null } }
  }
  if (domain === "catalog") {
    const providers = requiredArray(envelope, "providers", domain)
    const record = (id) => providers.find((item) => item?.provider?.id === id)
    const model = (providerID, modelID) => record(providerID)?.models?.find((item) => item?.id === modelID)
    return {
      provider: {
        list: () => providers,
        get: record,
        update: (id, update) => { const item = record(id); if (item) update(item.provider) },
        remove: (id) => { const index = providers.findIndex((item) => item?.provider?.id === id); if (index >= 0) providers.splice(index, 1) },
      },
      model: {
        get: model,
        update: (providerID, modelID, update) => { const item = model(providerID, modelID); if (item) update(item) },
        remove: (providerID, modelID) => {
          const models = record(providerID)?.models
          if (!isArray(models)) return
          const index = models.findIndex((item) => item?.id === modelID)
          if (index >= 0) models.splice(index, 1)
        },
        default: {
          get: () => envelope.default ?? undefined,
          set: (providerID, modelID) => { envelope.default = { providerID, modelID } },
        },
      },
    }
  }
  if (domain === "command") {
    const items = requiredArray(envelope, "items", domain)
    const draft = keyedDraft(items, "name")
    return {
      ...draft,
      update: (name, update) => {
        let item = draft.get(name)
        if (item === undefined) {
          item = { name, template: "" }
          items.push(item)
        }
        update(item)
        item.name = name
      },
    }
  }
  if (domain === "integration") {
    const draft = keyedDraft(requiredArray(envelope, "items", domain), "id")
    const methods = requiredArray(envelope, "methods", domain)
    return {
      ...draft,
      method: {
        list: (integrationID) => methods.filter((item) => item?.integrationID === integrationID).map((item) => item.method),
        update: (input) => {
          if (!input || typeof input !== "object" || typeof input.integrationID !== "string" || !input.method) {
            throw new ErrorCtor("integration.transform method registration is malformed")
          }
          const row = { integrationID: input.integrationID, method: input.method }
          if (register && typeof input.authorize === "function") row.authorize = { plugin_id: owner, callback: callback(input.authorize, effect, "integration", "authorize") }
          if (register && typeof input.refresh === "function") row.refresh = { plugin_id: owner, callback: callback(input.refresh, effect, "integration", "refresh") }
          if (register && typeof input.label === "function") row.label = { plugin_id: owner, callback: callback(input.label, effect, "integration", "label") }
          const index = methods.findIndex((item) => item?.integrationID === input.integrationID && item?.method?.id === input.method.id)
          if (index >= 0) methods[index] = row
          else methods.push(row)
        },
        remove: (integrationID, method) => {
          const index = methods.findIndex((item) => item?.integrationID === integrationID && item?.method?.id === method?.id)
          if (index >= 0) methods.splice(index, 1)
        },
      },
    }
  }
  if (domain === "reference") {
    const items = requiredArray(envelope, "items", domain)
    return {
      add: (name, source) => {
        const index = items.findIndex((item) => isArray(item) && item[0] === name)
        if (index >= 0) items[index] = [name, source]
        else items.push([name, source])
      },
      remove: (name) => { const index = items.findIndex((item) => isArray(item) && item[0] === name); if (index >= 0) items.splice(index, 1) },
      list: () => items,
    }
  }
  if (domain === "skill") {
    const sources = requiredArray(envelope, "sources", domain)
    return { source: (source) => { sources.push(source) }, list: () => sources }
  }
  if (domain === "websearch") {
    const providers = requiredArray(envelope, "providers", domain)
    return {
      add: (definition) => {
        if (!definition || typeof definition.id !== "string" || typeof definition.name !== "string" || typeof definition.execute !== "function") {
          throw new ErrorCtor("websearch.transform provider registration is malformed")
        }
        const item = { id: definition.id, name: definition.name, plugin_id: owner, callback: callback(definition.execute, effect, "websearch", "execute") }
        const index = providers.findIndex((provider) => provider?.id === definition.id)
        if (index >= 0) providers[index] = item
        else providers.push(item)
      },
      default: {
        get: () => envelope.default ?? undefined,
        set: (providerID) => { envelope.default = providerID },
      },
    }
  }
  throw new ErrorCtor(`plugin transform domain ${domain} is unsupported`)
}

function transformDomain(registrations, name, effect) {
  return {
    transform: async (fn) => {
      registrations.capabilities.push(`${name}.transform`)
      return retainedCallback(registrations, name, "transform", fn, effect)
    },
  }
}

function hookDomain(registrations, domain, effect) {
  return async (name, fn) => {
    registrations.capabilities.push(`${domain}.hook.${name}`)
    return retainedCallback(registrations, domain, `hook.${name}`, fn, effect)
  }
}

function unsupportedAisdkHook(owner) {
  return async (name) => {
    const surface = `aisdk.hook.${name}`
    const decision = "grapt.plugin-aisdk-replacement-exclusion-2026-09-16"
    throw new ErrorCtor(
      `plugin ${owner} requested unsupported compatibility surface ${surface}: arbitrary executable ` +
      `AI SDK or LanguageModel replacement is excluded by ${decision}; compiled provider composition ` +
      "and ModelRegistry issuance remain authoritative",
    )
  }
}

function eventDomain() {
  return {
    subscribe() {
      let subscription
      let opening
      let closed = false
      const open = async () => {
        if (subscription !== undefined) return subscription
        opening ??= hostCall("event-subscribe", { action: "open" })
        const result = await opening
        if (!isSafeInteger(result?.subscription) || result.subscription < 1) {
          throw new ErrorCtor("event.subscribe host returned an invalid subscription")
        }
        subscription = result.subscription
        return subscription
      }
      return {
        [Symbol.asyncIterator]() { return this },
        async next() {
          if (closed) return { done: true, value: undefined }
          const id = await open()
          const result = await hostCall("event-subscribe", { action: "next", subscription: id })
          if (!result || typeof result.done !== "boolean") {
            throw new ErrorCtor("event.subscribe host returned a malformed item")
          }
          if (result.done) closed = true
          return { done: result.done, value: result.value }
        },
        async return() {
          if (closed) return { done: true, value: undefined }
          closed = true
          const id = await open()
          await hostCall("event-subscribe", { action: "cancel", subscription: id })
          return { done: true, value: undefined }
        },
      }
    },
  }
}

function promiseContext(declaration, registrations, app, effect) {
  const call = (operation) => (payload = {}) => hostCall(operation, payload)
  const tool = {
    transform: async (fn) => {
      const draft = {
        add(definition) {
          if (!definition || typeof definition !== "object" || typeof definition.name !== "string" || typeof definition.execute !== "function") {
            throw new ErrorCtor("plugin tool registration is malformed")
          }
          const id = callback(definition.execute, effect, "tool", "execute")
          registrations.tools.push({
            name: definition.name,
            description: typeof definition.description === "string" ? definition.description : null,
            input_schema: definition.args ?? definition.input ?? { type: "object", additionalProperties: true },
            callback: id,
          })
        },
      }
      await fn(draft)
      registrations.capabilities.push("tool.transform")
      return registration()
    },
    hook: async (name, fn) => hookDomain(registrations, "tool", effect)(name, fn),
  }
  const generic = (name, methods = []) => Object.assign(transformDomain(registrations, name, effect),
    Object.fromEntries(methods.map((method) => [method, call(`${name}-${method}`)])))
  return {
    app,
    options: declaration.options ?? {},
    agent: generic("agent", ["get", "list", "reload"]),
    aisdk: { hook: unsupportedAisdkHook(loadedPlugin) },
    catalog: {
      ...generic("catalog", ["reload"]),
      provider: { list: call("catalog-provider-list"), get: call("catalog-provider-get") },
      model: { list: call("catalog-model-list"), default: call("catalog-model-default") },
    },
    command: generic("command", ["list", "reload"]),
    event: eventDomain(),
    integration: Object.assign(generic("integration", ["list", "get", "reload"]), {
      connect: { key: call("integration-connect-key") },
      oauth: {
        connect: call("integration-oauth-connect"), status: call("integration-oauth-status"),
        complete: call("integration-oauth-complete"), cancel: call("integration-oauth-cancel"),
      },
      command: {
        connect: call("integration-command-connect"), status: call("integration-command-status"),
        cancel: call("integration-command-cancel"),
      },
      connection: {
        active: (id) => hostCall("integration-connection-active", { id }),
        resolve: (connection) => hostCall("integration-connection-resolve", { connection }),
      },
    }),
    plugin: { list: call("plugin-list") },
    reference: generic("reference", ["list", "reload"]),
    session: {
      hook: hookDomain(registrations, "session", effect), create: call("session-create"),
      get: call("session-get"), prompt: call("session-prompt"),
      generate: call("session-generate"), command: call("session-command"),
      synthetic: call("session-synthetic"), interrupt: call("session-interrupt"),
    },
    skill: generic("skill", ["list", "reload"]),
    tool,
    websearch: Object.assign(generic("websearch", ["providers", "reload"]), {
      query: call("websearch-query"),
      selection: { get: call("websearch-selection-get"), put: call("websearch-selection-put"), update: call("websearch-selection-put") },
    }),
  }
}

function effectContext(value, api) {
  const { Effect } = api
  const lift = (fn) => (...args) => Effect.tryPromise({
    try: () => Promise.resolve(fn(...args)),
    catch: (error) => error,
  })
  const walk = (input, key = "") => {
    if (typeof input === "function") {
      const lifted = lift(input)
      if (key !== "transform" && key !== "hook") return lifted
      return (...args) => Effect.map(lifted(...args), (registered) => ({
        dispose: lift(registered.dispose)(),
      }))
    }
    if (!input || typeof input !== "object" || isArray(input)) return input
    return Object.fromEntries(Object.entries(input).map(([name, item]) => [name, walk(item, name)]))
  }
  return {
    app: value.app,
    options: value.options,
    ...Object.fromEntries(
      Object.entries(value)
        .filter(([name]) => name !== "app" && name !== "options")
        .map(([name, item]) => [name, walk(item, name)]),
    ),
  }
}

async function effectApi() {
  const conditions = ["node", "import"]
  const [Effect, Scope, Exit] = await Promise.all(
    ["effect/Effect", "effect/Scope", "effect/Exit"].map((name) => import(resolvePinned(name, entrypoint, conditions))),
  )
  return { Effect, Scope, Exit }
}

async function settle(value, api) {
  if (api?.Effect?.isEffect(value)) return boxValue(await api.Effect.runPromise(value))
  if (isNativePromise(value)) return boxValue(await value)
  return boxValue(value)
}

// ---------------------------------------------------------------------------
// Operations.

async function load(payload) {
  if (root !== undefined) throw new ErrorCtor("plugin bridge already loaded a plugin")
  if (typeof payload?.root !== "string" || typeof payload?.entrypoint !== "string") {
    throw new ErrorCtor("plugin load request is malformed")
  }
  const { frame_bytes, registrations, pending_responses } = payload.limits ?? {}
  if (!isSafeInteger(frame_bytes) || frame_bytes < 512 || frame_bytes > limits.frame_bytes ||
      !isSafeInteger(registrations) || registrations < 1 || registrations > limits.registrations ||
      !isSafeInteger(pending_responses) || pending_responses < 1 || pending_responses > limits.pending_responses) {
    throw new ErrorCtor("plugin load request has invalid bridge limits")
  }
  limits = { frame_bytes, registrations, pending_responses }
  if (pinFor(payload.entrypoint) === undefined) throw new ErrorCtor("plugin entrypoint is not pinned")
  root = payload.root
  entrypoint = payload.entrypoint
  installLoader()
  const module = await import(urlHref(pathToFileURL(pathJoin(root, joinParts(splitText(entrypoint, "/"), pathSeparator)))))
  const definition = module.default ?? module.plugin
  if (!definition || typeof definition.id !== "string" || definition.id === "" ||
      (typeof definition.setup !== "function" && typeof definition.effect !== "function")) {
    throw new ErrorCtor("plugin module does not export a supported plugin definition")
  }
  loadedPlugin = definition.id
  plugin = { definition }
  return boxValue({ plugin_id: definition.id })
}

async function activate(payload) {
  if (plugin === undefined || plugin.registrations !== undefined) throw new ErrorCtor("plugin activation is out of order")
  const { definition } = plugin
  const registrations = { plugin_id: definition.id, tools: [], callbacks: [], capabilities: [] }
  let cleanup
  let effect
  try {
    if (typeof definition.effect === "function") {
      effect = await effectApi()
      const scope = await effect.Effect.runPromise(effect.Scope.make())
      try {
        const host = effectContext(promiseContext(payload.plugin, registrations, payload.app, effect), effect)
        await effect.Effect.runPromise(effect.Effect.provideService(definition.effect(host), effect.Scope.Scope, scope))
        cleanup = () => effect.Effect.runPromise(effect.Scope.close(scope, effect.Exit.void))
      } catch (error) {
        await effect.Effect.runPromise(effect.Scope.close(scope, effect.Exit.void))
        throw error
      }
    } else {
      cleanup = await definition.setup(promiseContext(payload.plugin, registrations, payload.app, undefined))
    }
    if (cleanup !== undefined && typeof cleanup !== "function") throw new ErrorCtor("plugin setup returned an invalid cleanup value")
  } catch (error) {
    mapClear(callbacks)
    throw error
  }
  plugin.cleanup = cleanup
  plugin.registrations = registrations
  return boxValue(registrations)
}

function ownObject(value) {
  return value !== null && typeof value === "object" ? value : undefined
}

function ownProp(object, key) {
  return object !== undefined && hasOwn(object, key) ? object[key] : undefined
}

async function withCall(request, run) {
  const payload = ownObject(ownProp(request, "payload"))
  const rawCall = ownProp(payload, "call")
  const call = typeof rawCall === "string" ? rawCall : undefined
  const controller = new AbortControllerCtor()
  if (call !== undefined) mapSet(aborts, call, controller)
  const rawAuthority = ownProp(payload, "authority")
  const store = { __proto__: null, authority: isSafeInteger(rawAuthority) ? rawAuthority : null }
  try {
    return await runWith(authority, store, () => run(abortControllerSignal(controller)))
  } finally {
    if (call !== undefined && mapGet(aborts, call) === controller) mapDelete(aborts, call)
  }
}

async function invokeCallback(payload, signal) {
  const obj = ownObject(payload)
  const callbackId = ownProp(obj, "callback")
  const item = mapGet(callbacks, callbackId)
  if (!item) throw new ErrorCtor("plugin callback is absent")
  const value = ownProp(obj, "value")
  if (item.name === "transform") {
    const canRegister = ownProp(obj, "register") === true
    await settle(item.fn(transformDraft(item.domain, value, item.effect, canRegister)), item.effect)
    return boxValue(value ?? null)
  }
  if (item.name === "authorize") {
    const authorization = (await settle(item.fn(value ?? {}), item.effect)).value
    if (!authorization || typeof authorization !== "object" || !arrayIncludes(["code", "auto"], authorization.mode)) {
      throw new ErrorCtor("integration OAuth authorize callback returned a malformed authorization")
    }
    const forwarded = {
      mode: authorization.mode,
      url: typeof authorization.url === "string" ? authorization.url : null,
      instructions: typeof authorization.instructions === "string" ? authorization.instructions : null,
    }
    if (isSafeInteger(authorization.expiresAt)) forwarded.expiresAt = authorization.expiresAt
    if (authorization.mode === "code") {
      if (typeof authorization.callback !== "function") throw new ErrorCtor("code OAuth authorization omitted its credential callback")
      forwarded.credentialCallback = callback(authorization.callback, item.effect, "integration", "credential")
    } else {
      forwarded.credential = (await settle(authorization.callback, item.effect)).value
    }
    return boxValue(forwarded)
  }
  if (item.name === "credential") {
    try {
      return boxValue((await settle(item.fn(value), item.effect)).value ?? null)
    } finally {
      mapDelete(callbacks, callbackId)
    }
  }
  if (arrayIncludes(["execute", "refresh", "label"], item.name)) {
    return boxValue((await settle(item.fn(value, { signal }), item.effect)).value ?? null)
  }
  await settle(item.fn(value), item.effect)
  return boxValue(value ?? null)
}

async function cleanupAll() {
  let failure
  try {
    if (plugin?.cleanup) await plugin.cleanup()
  } catch (error) {
    failure = error
  }
  mapClear(callbacks)
  for (const iter = mapValues(aborts);;) {
    const step = mapIteratorNext(iter)
    if (step.done) break
    abortControllerAbort(step.value)
  }
  mapClear(aborts)
  for (const iter = mapValues(hostRequests);;) {
    const step = mapIteratorNext(iter)
    if (step.done) break
    step.value.reject(new ErrorCtor("plugin bridge is closing"))
  }
  mapClear(hostRequests)
  if (failure !== undefined) throw new ErrorCtor(`plugin ${loadedPlugin} cleanup failed: ${sliceText(diagnostic(failure), 0, 512)}`)
}

async function handle(request) {
  const req = ownObject(request)
  if (ownProp(req, "version") !== PROTOCOL_VERSION) throw new ErrorCtor("plugin bridge protocol version mismatch")
  const reqGeneration = ownProp(req, "generation")
  if (!isSafeInteger(reqGeneration) || reqGeneration < 1 ||
      reqGeneration >= 2 ** 53 / CALLBACKS_PER_GENERATION) {
    throw new ErrorCtor("plugin generation is invalid")
  }
  if (generation !== undefined && reqGeneration !== generation) throw new ErrorCtor("stale plugin generation request")
  generation = reqGeneration
  const reqPayload = ownProp(req, "payload")
  switch (ownProp(req, "operation")) {
    case "pin-files": {
      if (root !== undefined) throw new ErrorCtor("plugin source pins are sealed after load")
      const files = ownProp(ownObject(reqPayload), "files")
      if (!isArray(files)) throw new ErrorCtor("plugin source pin batch is malformed")
      for (let i = 0; i < files.length; i++) {
        const row = files[i]
        if (!isArray(row) || typeof row[0] !== "string" || !regexTest(SHA256_PATTERN, row[1]) || !isSafeInteger(row[2])) {
          throw new ErrorCtor("plugin source pin row is malformed")
        }
        mapSet(pins, row[0], { sha256: row[1], bytes: row[2] })
        mapSet(foldedPins, pinKey(row[0]), row[0])
      }
      return boxValue({ pinned: mapSize(pins) })
    }
    case "load":
      return await load(reqPayload)
    case "activate":
      return await activate(reqPayload)
    case "invoke-tool":
      return await withCall(req, async (signal) => {
        const payloadObj = ownObject(reqPayload)
        const item = mapGet(callbacks, ownProp(payloadObj, "callback"))
        if (!item || item.domain !== "tool") throw new ErrorCtor("plugin tool callback is absent")
        const context = ownObject(ownProp(payloadObj, "context"))
        const result = (await settle(item.fn(ownProp(payloadObj, "input"), {
          ...(context ?? {}),
          abort: signal,
          progress: async () => {},
        }), item.effect)).value
        return boxValue(result ?? null)
      })
    case "invoke-callback":
      return await withCall(req, (signal) => invokeCallback(reqPayload, signal))
    case "cancel-call": {
      const controller = mapGet(aborts, ownProp(ownObject(reqPayload), "call"))
      if (controller !== undefined) abortControllerAbort(controller, new ErrorCtor("plugin call was cancelled by the host"))
      return boxValue({ cancelled: controller !== undefined })
    }
    case "cleanup":
      await cleanupAll()
      return boxValue({ cleaned: true })
    default:
      throw new ErrorCtor("unknown plugin bridge operation")
  }
}

// Seal process.stdin without ever instantiating Node's stdin Socket/Readable
// or readline.Interface, keeping inbound protocol frames off mutable
// EventEmitter/Readable/readline prototypes.
defineProperty(process, "stdin", {
  get() {
    throw new ErrorCtor("plugin_stdin_denied: process.stdin is owned by the plugin bridge protocol")
  },
  set() {
    throw new ErrorCtor("plugin_stdin_denied: process.stdin cannot be replaced")
  },
  configurable: false,
  enumerable: true,
})

let inputClosed = false
const READ_BUFFER_BYTES = 16384
const readBuffer = allocSlow(READ_BUFFER_BYTES)
defineProperty(readBuffer, "length", { value: READ_BUFFER_BYTES, writable: false, configurable: false })
defineProperty(readBuffer, "byteLength", { value: READ_BUFFER_BYTES, writable: false, configurable: false })
let pendingChunks = []
let pendingBytes = 0

function allocPinned(size) {
  const buf = allocSlow(size)
  defineReadonlyData(buf, "length", size)
  defineReadonlyData(buf, "byteLength", size)
  return buf
}

function dispatchLine(line) {
  if (byteLength(line) + 1 > limits.frame_bytes) {
    inputClosed = true
    process.exitCode = 64
    exitProcess(64)
    return
  }
  let request
  try {
    request = parseJson(line)
    const reqObj = ownObject(request)
    const operation = ownProp(reqObj, "operation")
    if (operation === "host-response") {
      const correlation = ownProp(reqObj, "correlation")
      const pending = mapGet(hostRequests, correlation)
      if (!pending) throw new ErrorCtor("plugin host response correlation is unknown")
      mapDelete(hostRequests, correlation)
      const resPayload = ownObject(ownProp(reqObj, "payload"))
      if (ownProp(resPayload, "outcome") === "ok") {
        pending.resolve(boxValue(ownProp(resPayload, "payload")))
      } else {
        const errText = ownProp(resPayload, "error")
        pending.reject(new ErrorCtor(typeof errText === "string" ? errText : "plugin host operation failed"))
      }
      return
    }
    void (async () => {
      try {
        const boxed = await handle(request)
        response(request, "ok", boxed.value)
        if (operation === "cleanup") {
          inputClosed = true
          exitProcess(process.exitCode ?? 0)
        }
      } catch (error) {
        response(request, "error", null, diagnostic(error))
        if (operation === "cleanup") {
          inputClosed = true
          exitProcess(process.exitCode ?? 0)
        }
      }
    })()
  } catch (error) {
    if (request) response(request, "error", null, diagnostic(error))
    else process.exitCode = 65
  }
}

function decodeLineBytes(source, start, end) {
  let text
  if (pendingBytes === 0) {
    const trimmedEnd = end > start && source[end - 1] === 13 ? end - 1 : end
    text = bufferToString(source, "utf8", start, trimmedEnd)
  } else {
    const segLen = end - start
    const total = pendingBytes + segLen
    const combined = allocPinned(total)
    let offset = 0
    for (let i = 0; i < pendingChunks.length; i++) {
      const part = pendingChunks[i]
      bufferCopy(part.buf, combined, offset, 0, part.len)
      offset += part.len
      bufferFill(part.buf, 0)
    }
    if (segLen > 0) bufferCopy(source, combined, offset, start, end)
    pendingChunks = []
    pendingBytes = 0
    const trimmedEnd = total > 0 && combined[total - 1] === 13 ? total - 1 : total
    text = bufferToString(combined, "utf8", 0, trimmedEnd)
    bufferFill(combined, 0)
  }
  return text
}

// Seal FSReqCallback.prototype.oncomplete on the initial startup read (before
// any plugin code can load) so an accessor on Object.prototype.oncomplete can
// never intercept Node's internal `req.oncomplete = wrapper` inside fs.read(0).
let fsReqSealed = false
function sealFSReqCallbackPrototype(proto) {
  if (!proto || proto === ObjectPrototype) return
  const protoDesc = createObject(null)
  protoDesc.enumerable = false
  protoDesc.configurable = false
  protoDesc.get = function getOncomplete() {
    return undefined
  }
  protoDesc.set = function setOncomplete(value) {
    if (this === proto) return
    const ownDesc = createObject(null)
    ownDesc.value = value
    ownDesc.writable = true
    ownDesc.enumerable = true
    ownDesc.configurable = true
    defineProperty(this, "oncomplete", ownDesc)
  }
  defineProperty(proto, "oncomplete", protoDesc)
}

function handleInputRead(err, bytesRead) {
    if (inputClosed) return
    if (err) {
      if (err.code === "EAGAIN") {
        scheduleTimer(pumpInput, 5)
        return
      }
      inputClosed = true
      return
    }
    if (bytesRead === 0) {
      inputClosed = true
      if (pendingBytes > 0) {
        const line = decodeLineBytes(readBuffer, 0, 0)
        dispatchLine(line)
      }
      return
    }
    let start = 0
    for (let i = 0; i < bytesRead; i++) {
      if (readBuffer[i] !== 10) continue
      const lineBytes = pendingBytes + (i - start)
      if (lineBytes + 1 > limits.frame_bytes) {
        inputClosed = true
        process.exitCode = 64
        exitProcess(64)
        return
      }
      const line = decodeLineBytes(readBuffer, start, i)
      start = i + 1
      dispatchLine(line)
      if (inputClosed) return
    }
    if (start < bytesRead) {
      const rem = bytesRead - start
      if (pendingBytes + rem + 1 > limits.frame_bytes) {
        inputClosed = true
        process.exitCode = 64
        exitProcess(64)
        return
      }
      const copy = allocPinned(rem)
      bufferCopy(readBuffer, copy, 0, start, bytesRead)
      arrayPush(pendingChunks, { buf: copy, len: rem })
      pendingBytes += rem
    }
    pumpInput()
}

function pumpInput() {
  if (inputClosed) return
  if (!fsReqSealed) {
    fsReqSealed = true
    let fsReqProto = null
    const prev = getOwnPropertyDescriptor(ObjectPrototype, "oncomplete")
    const hookDesc = createObject(null)
    hookDesc.configurable = true
    hookDesc.enumerable = false
    hookDesc.set = function captureFsReqProto(value) {
      if (fsReqProto === null) fsReqProto = getPrototypeOf(this)
      const ownDesc = createObject(null)
      ownDesc.value = value
      ownDesc.writable = true
      ownDesc.enumerable = true
      ownDesc.configurable = true
      defineProperty(this, "oncomplete", ownDesc)
    }
    defineProperty(ObjectPrototype, "oncomplete", hookDesc)
    try {
      readFd(0, readBuffer, 0, READ_BUFFER_BYTES, null, handleInputRead)
    } finally {
      if (prev) defineProperty(ObjectPrototype, "oncomplete", prev)
      else delete ObjectPrototype.oncomplete
      sealFSReqCallbackPrototype(fsReqProto)
    }
    return
  }
  readFd(0, readBuffer, 0, READ_BUFFER_BYTES, null, handleInputRead)
}

pumpInput()
