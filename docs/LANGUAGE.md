# Tish language reference

> **Validate — do not trust these numbers.** Any benchmarks, standings, ratios, or
> PASS/acceptance claims below are a point-in-time snapshot and drift the moment the code
> changes — they are illustrative, not ground truth. Re-validate before relying on them:
> `scripts/run_perf_gauntlet.sh` (typed-vs-node PASS/FAIL gate), `scripts/perf_record.sh` +
> `scripts/perf_compare.sh` (over-time, noise-floored), `scripts/run_parity_compare.sh`
> (cross-backend). A verdict means the gate passes **now**, never "we hit X once". Absolute ms
> across different machines/days are not comparable — use a same-machine A/B or the noise-floored
> compare.

**Canonical spec** for tools and LLMs. Single source of truth for syntax and semantics; implementation lives in `crates/tish_lexer`, `crates/tish_parser`, `crates/tish_ast`.

Tish is a minimal JS/TS-like language: same source runs in a **tree-walking interpreter**, a **bytecode VM**, or **compiled targets** — Rust transpilation linked to **`tishlang_runtime`**, standalone binaries that **embed bytecode and run the same VM**, **WASM/WASI**, or **JavaScript**. Tish is **not** JavaScript; the JS path is a **compile target** with deliberate limits (wrong scope, invalid emit, and a few keyword collisions with DOM/JSX are fixed; arbitrary ECMAScript surface is not a goal). See **[js-emit-philosophy.md](js-emit-philosophy.md)**. See **Native compile (implementation status)** for what each path does today versus the long-term goal (primitive lowering, true AOT). **Secure-by-default:** network, filesystem, and process APIs are feature-gated.

**No `undefined`** — use `null`. **`typeof null`** is `"null"` (not `"object"`). **`typeof`** for a symbol value is `"symbol"`. **Strict equality only:** `===` / `!==`. **`let` / `const` only** (no `var`; comma-separated declarators `let a = 1, b = 2`). **No `this`**, prototypes, or `class` / `super`. Plain objects and arrays. **`?.` yields `null`**, not undefined. Parser also accepts **`new`** expressions (no class syntax; uncommon in idiomatic Tish).

---

## Syntax (compact)

**Keywords:** `fn` / `function`, `let`, `const`, `if` `else`, `while`, `do` `while`, `for`, `of`, `in`, `switch` `case` `default`, `return` `break` `continue`, `try` `catch` `finally` `throw`, `async` `await`, `import` `export`, `new`, `typeof`, `void`, `delete`, `type` `interface` `declare` `as`, `true` `false` `null`. Keywords are not valid after `.` except `of` `in` `as` `type` `delete` — so write `Symbol["for"](k)` / `p["catch"](f)`, not `Symbol.for(k)` / `p.catch(f)`.

**Literals:** numbers (decimal, scientific `1.5e-3`/`2E+3`, and radix `0xff`/`0o17`/`0b1010` with optional `_` separators); strings `"`/`'` (escapes `\n` `\r` `\t` `\b` `\f` `\v` `\0` `\\` `\"` `\'`, `\xNN`, `\uNNNN`, `\u{…}`); arrays `[]`; objects `{ k: v }` (fixed keys at parse time); template literals `` `x ${e} y` ``; JSX supported in lexer.

**Operators:** `+` (add/concat), `-` `*` `/` `%` `**`; bitwise `&` `|` `^` `~` `<<` `>>` `>>>` (JS 32-bit int semantics — `ToInt32`/`ToUint32` modulo 2³², not saturating); compare `<` `<=` `>` `>=`; logical `&&` `||` `!`; ternary `? :`; `??`; `?.`; `in`; compound assign `+=` `-=` `*=` `/=` `%=` `&&=` `||=` `??=` only (no `**=` or bitwise compound forms); prefix and postfix `++` `--` on identifiers, members (`o.k++`), and indexes (`a[0]++`).

**Functions:** `fn name(a, b) { … }`, single-expr body `fn f(x) = x * 2`, arrows `let g = (a, b) => a + b`, `async fn …` with `await`.

**Entry point (`main`):** a program is its top-level statements (module semantics) — they run top to bottom. As a convenience for compiled-language habits, if the top level declares a `main` function (`fn main` / `async fn main`) and never calls it itself, tish **auto-invokes `main()`** after the top-level statements (so `fn main() { serve(8080, handler) }` on its own actually runs). Auto-invocation is suppressed if you already call `main()` yourself. Consistent across every backend (interpreter, VM, native, JS). This is a tish convention — plain JavaScript does not auto-call `main`.

**Control flow:** `if`/`else`, `while`, `do`/`while`, C-style `for` (comma-separated init declarators: `for (let i = 0, n = len; …)`), `for (let|const x of …)` over arrays, strings, `Map`/`Set` directly, and **iterators** (e.g. `Map`/`Set` `.values()` / `.keys()` / `.entries()`), `for (let k in obj)`, `switch`, `try`/`catch`/`finally`. Conditions need parentheses: `if (c)`, `while (c)`.

**Blocks:** use `{ … }`. Indentation blocks (lexer `Indent`/`Dedent`, 2 columns per level, a tab counts as 1 column, rounded up) **do not work in 4.2.7** past the first line of a file: the indentation of later lines is never emitted. A braceless `if (c)` / `while (c)` body is just the next statement, and a braceless `fn f()` body runs to the end of the file, swallowing every statement after it. **Debug:** set **`TISH_IGNORE_INDENT=1`** (or `tish dump-ast --ignore-indent`) to ignore indentation and delimit blocks by braces only — handy for isolating whether a nested-block transpilation issue comes from indentation grouping.

**Modules:** `import { a } from 'http'`; native `tish:fs`, `tish:http`, `tish:process`, `tish:ws`, etc. (bare `fs` / `http` / … are the same modules). They work on `tish run` (VM and interpreter) and the Rust native backend, not on `--target js` (build error). **`cargo:…`** — import Rust crates by Cargo package name, e.g. `import { to_string } from 'cargo:tish_serde_json'`. Requires project `package.json` → `tish.rustDependencies` to declare the same key (version string or **`path`** to a local crate). The crate you list in `rustDependencies` must expose each imported name as **`pub fn {snake_case}(args: &[Value]) -> Value`** (using `tishlang_runtime::Value`). **Phase 1 (today):** use **`tishlang-cargo-bindgen`** (`tishlang_cargo_bindgen`): from **`package.json`** it reads **`tish.rustDependencies`** (path to the glue crate), reads the **upstream** crate + semver from that glue crate’s **`Cargo.toml`** if present, otherwise from the **project root** **`Cargo.toml`** (registry deps in **`[dependencies]`** / **`[dev-dependencies]`**; **`tishlang_core`** path deps are skipped), then runs **`cargo metadata`** on the upstream, scans **`src/**/*.rs`** with **`syn`**, classifies matching **`pub fn`** signatures, and writes the glue **`Cargo.toml`**. Use **`--tishlang-runtime-path`** (or env) so glue **`tishlang_runtime`** matches **`tish build`**; a crates.io **`tishlang_runtime`** line in glue can pull a second **`tishlang_core`** and break with conflicting **`Value`** types. You can still pass **`--dependency`** / **`--out-dir`** for non-`package.json` flows (see **`tish-cargo-example`** / `npm run gen:bindings`). **Phase 2 (planned):** `tish build` may invoke the same generator automatically so you can skip the separate CLI step. Not supported in the tree-walking interpreter, bytecode VM, or JS output — use **`tish:`** npm native modules there instead. **`tish:polars`** is available when the embedder registers [`tish-polars`](https://github.com/tishlang/tish-polars) via `Evaluator::with_modules` (for example the `tish-polars-run` binary); it exports `Polars` like `import { Polars } from 'tish:polars'`. **`@tishlang/waterui`** (and **`tish:waterui`**) register the same native module when the embedder includes [`@tishlang/waterui`](https://github.com/tishlang/tish-waterui) / `tish-waterui-run`; use `import { version } from '@tishlang/waterui'` or `from 'tish:waterui'`. **`@tishlang/pg`** (package in this repo under `npm/pg`) wraps the **`cargo:tish_pg`** native module from the **`tishlang_pg`** crate; use `import { connect, prepare, queryPrepared } from '@tishlang/pg'` when the **`tish`** binary is built with the **`pg`** feature (default **`full`**). **`tish:winint`** is registered by [`tish-shadertoy-run`](https://github.com/tishlang/tish-shadertoy) alongside **`tish:shadertoy`**; it currently exports `version` (the local `tish-winint` workspace crate). Like other native crates, this applies to the **Rust native backend** / host binaries, not Cranelift-only or JS output alone.

**`tish:shadertoy`** ([`tish-shadertoy`](https://github.com/tishlang/tish-shadertoy)): `import { … } from 'tish:shadertoy'`. **`run(source)`** opens the viewer and **blocks** until the window closes. For **script-driven** control (native compile path and `tish-shadertoy-run`), use **`openPumpable(source, options?)`** then **`while (pump()) { … }`**: each **`pump()`** returns **`true`** until the user closes the window, so Tish can interleave work (timers, queues, future HTTP hooks) between frames. **`setWindowTitle(title)`** updates the winit title when the window exists. **`reloadShader(source)`** recompiles the fragment shader on the GL thread (for live reload). Optional **`options.onKeyDown`** is a **function** invoked on key down with **`{ key: string, repeat: bool }`**; it works when that function is a **compiled** `Value::Function` (Rust closure from **`tish build`**). The tree-walking runner **`tish-shadertoy-run`** cannot call AST `fn` bodies from winit yet—omit **`onKeyDown`** there or only use **`setWindowTitle` / `reloadShader`** from the **`while (pump())`** body. For **`tish build`**, add the crate as a dependency and set **`package.json` → `tish.module`** (see that repo); the export object is **`shadertoy_object()`** in Rust.

**Types (TS-like; gradually checked — see [type-system-roadmap.md](type-system-roadmap.md)):** `let x: number = 1`, `fn f(a: T): R`, `T[]`, **`T?`** (`= T | null`), `{ k: T }`, **`[T, U]`** tuples, **literal types** `"a" | "b"` / `42` / `true`, `T | U`, rest `...args: T[]`, function types `(T) => R`, grouping parentheses `(A | B)[]` / `((T) => R)?`, quoted keys in object types `{ "function": T }`, **generics** `fn f<T>(…)` / `type Box<T> = …` / `Array<T>`, **`expr as T`** casts, and **`interface`**. Run the gradual checker with **`tish build --check warn|error`** (or live in `tish-lsp`); it runs only in the Rust codegen (`--target native --native-backend rust`) — `--target js` builds skip it silently. Typed numeric/string/array/struct/rest-param code lowers to native Rust on `--native-backend rust`; generic type params currently erase to `Value` (run correctly, boxed) pending monomorphization.

---

## Semantics

- **Lexical scope** for `let`/`const`: block bodies (`{ … }`), `if`/`else`/`loop` bodies, `catch`, and function bodies each introduce bindings; an inner name can **shadow** an outer one, and the outer binding is visible again after the inner scope ends (see `tests/core/scopes.tish`). **Closures** close over lexical environments as usual.
- **Not** the full ECMAScript binding rules: there is **no `var`**, so no `var`-style hoisting to the whole function/script. Tish also does **not** implement ECMAScript’s **`let`/`const` temporal dead zone** (the spec phase where a binding exists but must not be read before its initializer). Tish uses a **source-order, lexical-frame** model instead: think “declaration runs where it appears,” not “hoisted to block top + TDZ.” Implementations may report errors for invalid use-before-declaration without matching JS TDZ wording.
- `const` cannot be reassigned: a runtime `TypeError` on `--backend interp` and on `--target js`. **In 4.2.7 the default VM (`tish run`) does not enforce it** — the assignment silently succeeds.
- `void expr` evaluates `expr` and returns `null`.
- **`new`:** Parsed like JavaScript (`new` chains, optional `(...)` with spread). On **VM**, **interpreter**, and **native Rust** output, construction uses host **`construct`** / `__construct` (not full ECMA `[[Construct]]`: no `this`, no prototypes). **`tish build --target js`** emits the engine’s **`new`**. There is still **no `class`**, so idiomatic Tish rarely uses `new`; see [ecma-alignment.md](ecma-alignment.md) and the [Tish vs JavaScript](https://tishlang.com/docs/language/vs-javascript) site page for limitations.

---

## Builtins (core)

- **Console:** `log`, `info`, `debug`, `warn`, `error`. Filter with env **`TISH_LOG_LEVEL`**: `debug` | `info` | `log` (default) | `warn` | `error` — honored by Rust native output (`tishlang_runtime`). The VM (`tish run` default) and `--target js` ignore it and print every level; `--backend interp` reads it as a number `0`–`4` (debug…error, default `2` = log, so `info`/`debug` are hidden unless set).
- **Math:** `abs`, `sqrt`, `min`, `max`, `floor`, `ceil`, `round`, …
- **JSON:** `parse`, `stringify`
- **URI:** `encodeURI`, `decodeURI`
- **Parsing:** `parseInt`, `parseFloat`, `isFinite`, `isNaN`
- **Globals:** `Infinity`, `NaN`
- **Symbol:** `Symbol(description?)`, `Symbol["for"](key)` (`Symbol.for` is a parse error — `for` is a keyword), `Symbol.keyFor(sym)` — primitive symbols and a global registry for `for` / `keyFor`. **`new Symbol(...)`** is accepted on native / VM paths and delegates like `Symbol(...)` (not a spec-accurate `TypeError`). Symbol values stringify for display; **`JSON.stringify`** omits symbol keys on objects and encodes symbol *values* as JSON `null` (VM / interpreter; `--target js` uses the engine, which drops the property instead). **`new Symbol(...)`** throws on `--target js`. **`Object.keys` / `values` / `entries`** enumerate string-keyed properties only.
- **Number:** `n.toFixed(digits?)` → string (0–20 digits)
- **Object:** `keys`, `values`, `entries`
- **Map / Set:** `new Map(iterable?)` / `new Set(iterable?)`; `get` `set` `has` `delete` `clear` `size`, `keys` / `values` / `entries`; iterable with `for..of` and spread. No `forEach` on the VM / interpreter (works on `--target js`); no `WeakMap` / `WeakSet` on the VM / interpreter.
- **Array:** usual methods (`map`, `filter`, `reduce`, `slice`, `push`, `pop`, …)
- **String (instance):** `length`; `indexOf` / `lastIndexOf` (optional second index; character positions, see note); `includes`; `slice`; `substring`; `split`; `trim`; `toUpperCase` / `toLowerCase`; `startsWith` / `endsWith`; `replace` / `replaceAll`; `charAt` / `charCodeAt`; `repeat`; `padStart` / `padEnd`
- **String (global):** `String.fromCharCode(…)`
- **Note:** String indices follow **Unicode scalar values** (Rust `char`), matching **BMP** JavaScript string indices. **Astral symbols** (e.g. some emoji) are one Tish index but **two UTF-16 code units** in JS, so indices can differ from V8/Node for those characters.

---

## HTTP (`import { … } from 'http'`)

Requires **`http` feature**.

- **`fetch(url, opts?)`** → **`Promise`** → response object: **`status`**, **`ok`**, **`headers`**, **`body`**, **`text`**, **`json`**.
- **`body`** (client response): opaque **`ReadableStream`**, **not** a string. Use **`body.getReader()`** and loop **`await reader.read()`** → **`{ done, value: number[] }`** (raw UTF-8 bytes). Or consume the whole body with **`await res.text()`** or **`await res.json()`** (each returns a **`Promise`**).
- **Single-consumer rule:** after **`getReader()`**, do not use **`await res.text()`** / **`await res.json()`** on the same response (body is locked / consumed).
- **`fetchAll(requests[])`** → **`Promise`** array of the same response shape.
- **`serve(port, handler)`** — server **`req.body`** / response **`body`** are **strings** (not the client stream shape).

### Native HTTP servers

A tish HTTP server compiles to a standalone native binary. Write the handler, call `serve(port, handler)` — either at the top level or from a `fn main() { … }` entry (auto-invoked; see **Entry point (`main`)** above) — and build:

```bash
tish build server.tish -o server --target native --feature http --feature process
PORT=8080 ./server          # binds and serves until terminated
```

Two backends share the same `serve` API and can be produced from one source:

- **`tiny_http`** (default) — prefork across worker processes (`SO_REUSEPORT`); handlers run in parallel per process. No extra flags.
- **`hyper`** (opt-in) — async, non-blocking, single tokio runtime per core, for high-concurrency Linux deployments. Compile with `--feature http-hyper` and select at runtime with `TISH_HTTP_BACKEND=hyper` (HTTP/1.1). The same binary runs either backend, so you can A/B without rebuilding.

Both backends are guarded in CI (`scripts/test_serve_smoke.sh` / the *Native smoke* workflow) against static, JSON, and dynamic routes.

**Top-level `await`:** supported by `tish run …` (VM and interpreter, module programs) and inside an `async fn main` entry (which the native backend lowers to the generated binary's `async fn main`). On `tish run`, calling a *user* `async fn` returns its value directly, not a `Promise` (no `.then`); the VM lets you `await` that value, but `--backend interp` rejects it (`await requires a Promise`) — there, `await` only built-in promises (`fetch`, `reader.read()`, …). `--target js` returns real `Promise`s.

**See also:** [`tish_runtime/tests/fetch_readable_stream.rs`](https://github.com/tishlang/tish/blob/main/crates/tish_runtime/tests/fetch_readable_stream.rs) (chunked client body over `getReader()`).

---

## Feature flags

| Flag | Enables |
|------|---------|
| `http` | `fetch`, `fetchAll`, `serve`, `Promise` (and `await`); also enables `timers` |
| `timers` | `setTimeout`, `setInterval`, `clearTimeout`, `clearInterval` (global + `import from "timers"` / `tish:timers`) |
| `fs` | `readFile`, `writeFile`, `fileExists`, `isDir`, `readDir`, `mkdir` |
| `process` | `process.exit`, `env`, `argv`, `cwd`, `exec`/`execFile` (exit code), `execCapture`/`execFileCapture` (→ `{ code, stdout, stderr }`) |
| `regex` | `RegExp` |
| `ws` | WebSocket client / server |
| `tty` | Interactive terminal: raw mode, key/resize events, size, alt screen (`import from "tish:tty"`) |
| `full` | all of the above |

Build: `cargo build --features full`. CLI artifact output: `tish build … --feature http` (etc.; for `--target native`, picks what is linked in — omit = same set as the `tish` binary). `tish run` / `test` / `repl` take the same `--feature` flags to **restrict** a script (omit = every capability compiled into `tish`); the restriction is enforced on the VM (the default backend), not on `--backend interp`.

---

## Native compile (implementation status)

**Runtime model today:** untyped values are **dynamically tagged** (`Value` in Rust) — that is the fallback representation. On the Rust native backend, type annotations **and inference over untyped code** actively **drive codegen** (see the table below): typed/inferred numeric, string, `number[]`, and struct-shaped code lowers to unboxed native Rust representations, **on by default** (`TISH_NATIVE_OPT=0` disables the whole typed stack). `type` aliases and `declare …` statements are also parsed for tooling (formatter, resolve walks, LSP name sites). Type **checking** is gradual: opt-in at build time (`tish build --check warn|error`, or `TISH_CHECK`) and always-on as live `tish-lsp` diagnostics — flagging only provable annotation violations; it is not a sound type system, and annotations are erased at runtime on the interpreter/VM backends.

**Ambient builtins (`stdlib/builtins.d.tish`):** The repo ships **`stdlib/builtins.d.tish`** as the canonical **`declare` / `type`** surface for globals (`console`, `Math`, timers, …). Lines of the form **`// @tish-source <symbol> <path-from-repo-root> <1-based-line>`** tie symbols (including dotted names like **`console.log`**) to Rust sources; **`tish-lsp`** uses them for **Go to definition** when **`TISHLANG_SOURCE_ROOT`** or LSP **`tishlangSourceRoot`** points at the `tish` checkout.

**Native host packages (`tish:macos`, …):** A package may ship **`lsp-pragmas.d.tish`** beside **`package.json`**. Each line is **`// @tish-source <dotted-symbol> <path-from-package-root> <1-based-line>`** with an optional **`| one-line hover`** suffix. **`tish-lsp`** uses these when **`receiver.member`** comes from a native import but there is no matching **`pub fn`** to jump to (typical for object maps built from closures).

**Type-only syntax:** `type Name = TypeExpr`; **`interface Name { k: T, … }`** (desugars to `type Name = { … }` — structural, lowers to a native struct on the Rust backend, checked by the gradual checker; `interface X extends Y { … }` desugars to an intersection of the parents with the body); `declare let` / `declare const`; `declare function` (no body). Function types use **`=>`**. These forms are erased at runtime in **`tish run`** and bytecode backends. *(The `tree-sitter-tish` editor grammar does not yet parse any type syntax — annotations, `type`, `declare`, `interface` — a separate gap from the compiler/LSP, which do.)*

| Route | What you get |
|-------|----------------|
| `tish build --native-backend rust` (default) | Rust source emitted by `tishlang_compile`. Untyped code calls **`tishlang_runtime`** (`get_index`, arithmetic on `Value`, etc.); **explicitly-typed** numeric code lowers to native `f64` / `Vec<f64>` kernels (no boxing in the hot loop), and the **default-on** typed-native passes (single opt-out `TISH_NATIVE_OPT=0`; the old per-pass env flags are no longer read) extend that to params, inferred numerics, recursive calls, unboxed structs, and interprocedural arrays-of-structs (unboxing an array-of-objects into a native `Vec<Struct>`). *(Historical snapshot — may be stale: typed `fib(35)` once dropped ~11× and matmul ~16×. These are illustrative ratios, not a current verdict; regenerate on your machine with `scripts/perf_record.sh` + `scripts/perf_compare.sh`, or gate typed-vs-node with `scripts/run_perf_gauntlet.sh`.)* See **[type-system-roadmap.md](type-system-roadmap.md)**. |
| `tish build --native-backend cranelift` | Native binary that loads **embedded serialized bytecode** and runs **`tishlang_vm`** (`tish_cranelift_runtime`). Cranelift is used only to build a tiny object file holding the blob; **bytecode is not lowered to CLIF**. Throughput is **VM-class** (similar order to `tish run --backend vm`), not “rustc/LLVM on numeric loops.” |
| `tish build --native-backend llvm` | Same **embedded bytecode + VM** link pattern as Cranelift (see `tishlang_llvm` + `tishlang_cranelift_runtime`). |
| `tish build --target js` | Emitted JavaScript; the host (V8, etc.) may **JIT** tight loops. **`--format bundle`** (default) merges every module into one file; **`--format esm`** emits one `.js` per `.tish` module with real `import`/`export` (so `-o` is a directory) for Vite/Rollup tree-shaking — see [js-target.md](js-target.md). JSX lowers to `h` / `Fragment`; the runtime import is **auto-injected** per module in `--format esm` / `compile-module` when missing (configurable via `--jsx-import-source`, default `lattish`). |
| `tish compile-module FILE --target js --format esm --vite-dev` | Compiles a **single** `.tish` file (no graph resolution) to one ES module on stdout, keeping relative `.tish` specifiers so a bundler owns the graph. Used by the [`@tishlang/vite-plugin-tish`](../npm/vite-plugin-tish/README.md) plugin for in-graph dev / HMR; `--source-map` (default) emits a `{ "js", "map" }` JSON envelope with a map back to the `.tish` source. |

**Interop:** `tish:*` and npm-style native imports require **`--native-backend rust`**. The Cranelift/LLVM native-binary paths are **pure Tish** only (no external native modules).

**Direction (in progress):** Where semantics allow, lower to **Rust or machine primitives** (e.g. `Vec<f64>`, `f32`/`f64` buffers, fixed layouts) instead of universal `Value`; use optional types and **inference** to choose representations; add **real bytecode → Cranelift IR** (or similar) for AOT hot paths. The syntax resembles JS/TS; **compiled output is not intended to stay a boxed dynamic VM forever.** **Landed (default-on; `TISH_NATIVE_OPT=0` opts out):** typed scalar params (M1), numeric param/return inference (M4), native monomorphic numeric functions (M5), and native `string` concat/equality (M2) — details and benchmarks in **[type-system-roadmap.md](type-system-roadmap.md)** (treat any numbers there as a snapshot; re-validate with `scripts/perf_record.sh` + `scripts/perf_compare.sh` and the typed-vs-node gate `scripts/run_perf_gauntlet.sh`).

---

## Native UI hooks (`tishlang_ui`, `tish:macos`, `tish:native-ui`, …)

Embeds that ship **`tishlang_ui`** expose **`useState`** and **`useMemo`** on the native module object (e.g. `import { useState, useMemo } from "tish:macos"`).

- **`useState(initial)`** returns a two-element array `[value, setValue]`; **`setValue`** schedules a coalesced re-render (hook cursor resets each pass). **`setValue(x)`** sets the slot to **`x`**. **`setValue(updater)`** may pass an **updater function** **`(prev) => next`** (same idea as React): the runtime calls it with the **current** slot value and stores the return value—use that in **timers**, **`useEffect`** closures, and other callbacks so you do not read a **stale** render-time **`value`**.
- **`useMemo(factory, deps?)`** runs **`factory()`** once per render pass and **reuses the last result** when **`deps`** is unchanged. Dependencies are compared with a **shallow structural** rule on **`number` / `string` / `bool` / `null` / nested arrays** of those scalars. Omit **`deps`** or pass **`[]`** to memoize for the lifetime of the root. **Function** values are not compared by identity in **`deps`** today.

**`tish:macos` (AppKit):** **`macos.run(App, options?)`** starts the app; the **first** committed root vnode picks the window shell — default content window, or **`sidebar_window`** / **`SidebarWindow`** for **`NSSplitViewController`** (collapsible sidebar) plus a unified toolbar. The sidebar root must have **exactly two** pane subtrees (first = sidebar, second = detail); whitespace-only JSX text between them is ignored. **`macos.openWindow(App, options?)`** opens **another** **`NSWindow`** in the **same process** (a new independent Tish root). **`macos.spawnPeer()`** starts a **second process** (same binary, separate `NSApplication`). **`postSessionMessage`** / **`onSessionMessage`** coordinate peers via distributed notifications and **`TISH_MACOS_SESSION_ID`**.

**Handles and globals:** With **`autoRunEventLoop: false`**, **`macos.run`** returns **`{ show, runEventLoop, spawnPeer, nsWindow }`**. **`macos.openWindow`** returns the same shape. **`nsWindow`** exposes per-window methods (e.g. **`setTitle`**, **`focus`**) for that handle’s **`NSWindow`**. **`app.runEventLoop`**, **`app.spawnPeer`**, and **`app.activate`** are application-wide. Import **`window`** for global **`window.*`** — it resolves to the **current** Tish root’s window (the tree that is rendering or whose UI fired the callback). On **`sidebar_window`**, **`window.innerWidth`** / **`innerHeight`** follow the **detail** pane when the host wires metrics that way. **`window.toggleSidebar()`** toggles the sidebar pane via **`NSSplitViewController`**; **`window.sidebarCollapsed()`** is **`true`** when that pane is collapsed (also on **`nsWindow`** for a specific handle).

**`Window` / `SidebarWindow` lifecycle (vnode props):** optional function props **`onOpen`** (alias **`on_open`**), **`onClose`** (**`on_close`**), **`onMinimize`** (**`on_minimize`**), **`onMaximize`** (**`on_maximize`**). **`onOpen`** runs after the window is ordered on-screen; **`onClose`** runs when the window is about to close, before the Tish root is torn down; **`onMinimize`** runs when the window miniaturizes to the Dock; **`onMaximize`** runs when the window becomes zoomed (green traffic-light maximize). Only **compiled** function values are invoked.

**`SidebarWindow` toolbar chrome (vnode props):** the expand/collapse control is AppKit’s **`NSToolbarToggleSidebarItemIdentifier`**. Optional props (default **`true`**): **`sidebarToolbarToggle`** (aliases **`sidebar_toggle`**, **`showSidebarToolbarToggle`**) and **`sidebarTrackingSeparator`** (aliases **`sidebar_tracking_separator`**, **`showSidebarTrackingSeparator`**).

For **`button`**, optional **`bezelStyle`** / **`bezel`** maps to AppKit **`NSBezelStyle`** (e.g. **`toolbar`**, **`glass`** / **`liquidGlass`** for macOS 26+ Liquid Glass, **`circular`** for a round disc, **`accessoryBar`**, **`accessoryBarAction`**, **`borderless`** / **`shadowless`** → **`NSShadowlessSquare`** for a flat template icon). Symbol-only **`toolbar`** and **`glass`** buttons default to **`bordered: true`**; set **`bordered`** / **`buttonBordered`** / **`toolbarBordered`** / **`glassBordered`** to **`false`** for a flat template icon.

For **`image`**, set **`symbol`** (or **`sfSymbol`** / **`sf_symbol`**) for **`NSImage.imageWithSystemSymbolName`** (SF Symbols); otherwise **`src`** is still a named image or file path as before.

**`VisualEffect` / `visual_effect` (AppKit):** maps to **`NSVisualEffectView`**. Props include **`material`** (semantic string such as **`sidebar`**, **`header`**, **`popover`**, **`menu`**, **`sheet`**, **`underPage`**, …, or a numeric **`NSVisualEffectMaterial`** raw value), **`blendingMode`** / **`blending`** (**`withinWindow`** | **`behindWindow`**), **`state`** (**`active`** | **`inactive`** | **`followsWindow`**), **`emphasized`** (boolean), optional **`scrollerGutterRight`** / **`scroller_gutter_right`** (number of points to shave off the **right** edge so a sibling **`NSScrollView`** vertical scroller is not painted over in **`ZStack`** overlays), optional **`appearance`** / **`nsAppearance`** (same names as the window shell), and the usual merged **`style`** layer fields (**`backgroundColor`**, **`borderRadius`**, **`opacity`**, **`borderWidth`**, **`borderColor`**) for rounded corners and overlays.

**`ZStack` / `zstack` (AppKit):** overlay stack. Children are committed in **source order** (earlier = farther back). By default (**`fillIndex`** / **`fill_index`** / **`fillChild`** omitted or **`0`**), the **first** child receives the pane’s bounded height (**`height="fill"`**); later siblings share the same top-left, use intrinsic height, and draw **on top**. **Two-child pattern (`GroupedTable` + `VisualEffect`):** the host marks the **`GroupedTable`** **`NSScrollView`** and, when a **`ZStack`** has **exactly** those two children (in either order), **reparents** the **`FlippedVisualEffectView`** **into** the scroll view **above** the clip view but **below** the vertical scroller so **`NSVisualEffectView`** vibrancy blurs **scrolling list rows** while the scroller stays visible; pair with **`documentTopInset`** on **`GroupedTable`**. For other **`ZStack`** overlays, a **`VisualEffect`** stacked **after** a plain **`ScrollView`** is still drawn above the whole scroll surface (use **`scrollerGutterRight`** on the effect only as a layout hint). **`ZStack`** changes force a full rebuild (no incremental patch).

**`ScrollView` / `GroupedTable` document inset (AppKit):** optional numeric **`documentTopInset`** (alias **`contentInsetTop`**) adds empty space at the **top of the scroll document** so the first row is not hidden under a **`ZStack`** overlay; that inset scrolls away so content can pass under a translucent header. When **`documentTopInset` > 0**, the host also sets **`NSScrollView` `scrollerInsets.top`** to the same value so the vertical scroller is not clipped under the overlay.

**`ScrollView`** / **`list`** / **`text_editor`** / **`markdown_text` (AppKit):** optional **`scrollerGutterRight`** / **`scroller_gutter_right`** sets **`NSScrollView` `contentInsets.right`** so document content does not paint into an **overlay** vertical scroller track; when a **`VisualEffect`** is a **`ZStack`** overlay above the scroll view, the same value on **`VisualEffect`** narrows the effect’s frame.

**`GroupedTable` scroller layout (AppKit):** the host uses **`NSScrollerStyle::Legacy`** and lays out the flipped document (and embedded two-child **`VisualEffect`** header width) at **scroll width minus the vertical scroller lane**, so rows shrink with the pane and the scroller is not drawn on top of row content. **`scrollerGutterRight`** on **`GroupedTable`** does not drive that lane (it is for **`ScrollView`**-style **`contentInsets.right`** only).

**`GroupedTable` section chrome (AppKit):** optional **`vibrantSectionHeaders`** / **`vibrant_section_headers`** (boolean, default **`true`**) controls whether **`section`** headers use **`NSVisualEffectView`**. Set **`false`** when stacking blur would look muddy (e.g. with a separate overlay header).

**`GroupedTable` / `grouped_table` (AppKit):** scrollable grouped list using the same flipped **`NSScrollView`** document model as **`ScrollView`**. Children must be **`section`** / **`Section`** nodes with **`title`** (or **`label`**) plus row content; each section header uses vibrancy (**`NSVisualEffectMaterial.header`**). Section headers scroll with the list (they are not pinned like **`NSTableView`** floating group rows). Outside **`GroupedTable`**, **`section`** is laid out like **`column`** / **`Column`**. Host changes under this tag force a full rebuild (no incremental patch).

**Render model:** Each flush still re-runs the root component and passes a new vnode tree to the host. **`useMemo`** avoids recomputing **subtrees or derived values** and returns a **`Value`** that can **`Rc`‑reuse** inner vnode objects when unchanged. **Hosts** (e.g. AppKit) may still **rebuild native widgets from scratch** until they implement incremental **`commit_root`** diffing; **`React.memo`‑style automatic component skipping** is not the default in the language today.

---

## CLI

```bash
tish run main.tish
echo 'console.log(1)' | tish run -   # stdin (like `node -`)
echo 'console.log(1)' | tish         # stdin when piped (like `bun`)
echo 'console.log(1)' | tish -      # same; `-` before clap (not a subcommand)
tish build main.tish -o app
tish build main.tish -o app --native-backend cranelift
tish build main.tish -o app --target native | js | wasm | wasm-gpu | wasi | bytecode | rust-lib   # default native
tish build main.tish -o app --platform macos --surface native
tish resolve-id ./Button --importer /app/App.tish --platform macos --surface webview
```

`--platform` / `--surface` (also `TISH_PLATFORM` / `TISH_SURFACE`) select React Native–style platform files during import resolve. See **Platform module resolution** below. `--target` remains the **backend** (native / js / wasm / …), not the OS platform.

---

## Testing

```bash
tish test                      # discover *.test.tish / *.spec.tish under .
tish test ./my-pkg             # directory root
tish test -t "adds" --bail     # name pattern + stop on fail
```

Import the Bun/Jest-shaped API from **`tish:test`** (`describe` / `it` / `expect` / hooks). Use Node assert via **`tish:assert`** or **`node:assert/strict`** (default import supported). **`tish test` runs on the Tish VM — it does not execute JavaScript**, so moving a suite off `tish build --target js && node` changes what is being tested. Details, CLI flags, and the deliberate divergences from Jest/Bun/Node: [testing.md](./testing.md).

---

## Platform module resolution

Relative imports such as `import { Button } from "./Button"` resolve to the first existing file in a platform/surface cascade (same rules in `tish build`, `compile-module`, and `tish resolve-id` for Vite):

| Token | Meaning |
|-------|---------|
| `ios` / `android` / `macos` / `windows` / `linux` | OS-native |
| `desktop` | Family: macos \| windows \| linux |
| `mobile` | Family: ios \| android |
| `native` | Any native surface (not web / not webview) |
| `webview` | DOM UI inside a shell webview (broker bridge) |
| `web` | Pure browser (no native / Tauri) |
| *(none)* | Base `Name.tish` |

Examples for `./Button`:

- `--platform macos --surface native` → `Button.macos.tish` → `Button.desktop.tish` → `Button.native.tish` → `Button.tish`
- `--platform macos --surface webview` → `Button.webview.tish` → `Button.web.tish` → `Button.desktop.tish` → `Button.tish`
- `--platform ios --surface native` → `Button.ios.tish` → `Button.mobile.tish` → `Button.native.tish` → `Button.tish`
- `--platform android --surface native` → `Button.android.tish` → `Button.mobile.tish` → `Button.native.tish` → `Button.tish`
- `--platform web` or `--surface web` → `Button.web.tish` → `Button.tish`

Cross-platform component/library status: [tish-desktop docs/PARITY.md](../../tish-desktop/docs/PARITY.md).

Vite apps should pass `platform` / `surface` into `@tishlang/vite-plugin-tish` (or set the env vars) so `resolveId` calls `tish resolve-id` with the same cascade.

---

## Informal grammar

```
Program     := Statement*
Statement   := Block | VarDecl | ExprStmt | If | While | For | Return | Break | Continue | FunDecl | Import | …
Block       := Indent Statement* Dedent | '{' Statement* '}'
VarDecl     := ('let'|'const') Ident TypeAnn? ('=' Expr)? ';'?
FunDecl     := ('async')? ('fn'|'function') Ident '(' TypedParams? ')' TypeAnn? ('=' Expr | Block)
For         := 'for' '(' init ';' cond ';' update ')' Stmt
            |  'for' '(' ('let'|'const') Ident ('of'|'in') Expr ')' Stmt
TypeAnn     := ':' Type
Type        := Ident | Type '[]' | '{' … '}' | Type '|' Type | '(' … ')' '=>' Type
Expr        := … | NewExpression
NewExpression := 'new' NewExpression | MemberExprNoCall ('(' CallArgs? ')')?
```

---

## Examples

```tish
let name = "World"
console.log(`Hello, ${name}!`)
fn add(a, b) = a + b

import { serve } from 'http'
fn handleRequest(req) {
    if (req.path === "/health") {
        return { status: 200, body: "OK" }
    }
    return { status: 404, body: "Not Found" }
}
serve(8080, handleRequest)
```

---

## Roadmap: checked types (Phase 2)

**Today:** a **gradual type checker** (`tishlang_compile::check_program`, in `crates/tish_compile/src/check.rs`) runs in `tish build` (Rust native codegen only; `--target js` skips it) behind **`TISH_CHECK`** (`=warn` prints `line:col` diagnostics, `=error` blocks the build; off by default). It flags *provable* annotation violations — wrong-typed initializers, returns, reassignments, call arguments, and struct-literal fields — and is gradual, so anything it can't prove (dynamic values, unsignatured calls, `any`, unannotated locals) is never flagged (zero corpus false positives). Also exposed as **`tish build --check warn|error`** and as live **`tish-lsp`** diagnostics in editors. **Next:** a dedicated `Ty` IR for real unions/narrowing; turning the codegen unbox-`panic!`s into compile-time errors for checked code; richer navigation on `: Foo`. (`interface` with **structural** matching — including `extends`, which desugars to an intersection of the parents — has shipped; see **Type-only syntax** above.) Generics, declaration merging, and full ECMAScript type compatibility stay **out of scope** until spelled out here. Keep **`tree-sitter-tish`** in sync when the grammar surface changes. Full status: **[type-system-roadmap.md](type-system-roadmap.md)**.

---

## Omitted vs typical JS

No `==`, `var`, `this`, `class`, prototypes, `instanceof`, generators, `BigInt` (on `--target js`, `this` is passed through to the engine unchecked). **Present:** `delete`, `for..in`, the `in` operator, and `Map` / `Set` (subset — see **Builtins**). **`Symbol`** is a small subset (`Symbol`, `Symbol["for"]`, `Symbol.keyFor`, symbol keys on objects). Prefer Tish docs and tests under `examples/` and `tests/` for edge cases.

**VM note:** The default bytecode VM applies peephole jump chaining. An implementation bug (fixed) once followed `JumpIfFalse` like an unconditional `Jump`, which miscompiled `===` with `||` when nested as an outer `if` condition. See [ecma-alignment.md — Bytecode VM: jump peephole](ecma-alignment.md#bytecode-vm-jump-peephole-implementation).
