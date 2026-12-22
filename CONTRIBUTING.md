# Contributing to Cymothoa

This guide covers verification commands, code style, UI conventions, and testing rules across Cymothoa (`crates/`, `loaders/`). Follow these rules on all new features, bug fixes, and refactors so the codebase stays straightforward to read and review.

---

## 1. Verification Before Committing

Run the relevant checks for every change:

- **Rust (`crates/`)**:
  - `cargo fmt --check`
  - `cargo test --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
- **C Entry Loaders (`loaders/`)**:
  - `cargo xtask loaders` (must pass `-Wall -Wextra -Werror`, and automatically verifies the dynamic export table of each `.so` contains only its documented ABI entrypoints—for `audit_register.so`: `la_version`, `la_objopen`, `la_symbind64`—and glibc `<= 2.36`, while updating `loaders/compile_commands.json`).
- **Watch Host (`loaders/jvmti_attach/`, `crates/bridge/watch/`)**:
  - `cargo xtask watch` cross-compiles the freestanding JVMTI agent for `x86` and `armeabi-v7a` (verifies ELF32 target, sole export `Agent_OnAttach`, and no `DT_NEEDED`), compiles the Java bridge with `javac --release 8 -encoding UTF-8 -Xlint:all,-options -Werror`, runs `ipc.wire.core.CoreTest` on the JVM, and packs `bridge.dex` (`<= 256 KiB`) with `d8 --min-api 26`. It needs Zig, a JDK, and an Android SDK found through `ANDROID_HOME` / `ANDROID_SDK_ROOT`, or explicit `D8` and `ANDROID_JAR`.
- `cargo xtask check` runs `fmt`, `clippy`, workspace tests, `loaders`, and `watch` sequentially.

---

## 2. Rust Code Style (`crates/`)

### Straight-Line Control Flow
- Keep the happy path left-aligned with explicit early returns (`?`, `let ... else`, guard clauses).
- Keep control-flow nesting shallow (extract a helper before nesting past 2–3 levels of `if`/`match`/`for`).
- Avoid hidden DSLs, callback pyramids, future combinator chains, or clever abstractions that obscure execution order; prefer `async fn` + `?`.

### Stateless Helpers vs. Owner Methods
- Do **not** attach stateless helper logic (parsing, formatting, validation, frame codecs, payload mapping that does not depend on struct state, DB, channels, or clock) as methods on service/engine/server structs. Write them as module-level free functions so their dependencies are explicit and unit tests stay simple.
- Keep methods on state owners thin, maintaining only that type's own fields and invariants; split types whose method count exceeds ~10.
- `&mut self` methods belong only on the sole owner of that state; other tasks request changes through typed channels.
- Value-type domain methods (e.g., `cfg.validate()`, `state.is_terminal()`, `Peer::key()`) remain idiomatic Rust.

### Function Granularity
- Split long, multi-phase, or heavily branching functions into cohesive phase helpers with clear names (target ≤ 50 lines; `clippy.toml` warns above 50).
- **Do not split mechanically by line count**: Keep short single-lock concurrency primitives, declarative struct/HTML builders, and flat linear `match` / `?` dispatch shells intact rather than fragmenting them into one-off wrappers.

### Typed Enums & Fail-Closed Matches
- Represent finite states, modes, roles, reasons, and actions with `enum`s; never use boolean parameters to switch behavior.
- Use exhaustive `match` statements with fail-closed error/refusal paths; never silently fall through or synthesize default values to mask failures.
- No global mutable state in Rust. State lives with its sole owner and is accessed via parameters or typed channels.
- Limit method chains to 3 calls (builders excluded) and iterator chains to 3 adapters; closures inside iterators must not perform I/O or mutate external state.
- Naming uses domain terms (`msg_id`, `uin`, `uid`, `peer`, `conversation`, `outbox`, `slot`), not vague names (`utils`, `helpers`, `manager`, `handler`, `data`).

### Errors & Data Determinism
- Each crate defines its own boundary error enum (`thiserror`); propagate internally with `?`.
- Never use `unwrap()`. Use `expect()` only for proven invariants with a message stating the invariant.
- Omit uncertain values: represent them with `Option` or explicit pending/unknown enum variants. Never fabricate IDs, fuzzy-match to backfill missing fields, or mask errors with fallback values.
- Catch only errors you can genuinely handle; every fallback requires an explicit technical reason.

### Performance, Signals & Cleanup
- **Short-circuit before heavy I/O**: Check caps, size limits, permissions, and cheap metadata guards *before* reading files, writing `redb`, or issuing bridge RPCs.
- **Scoped signal handling**: Wire cancellation / `SIGTERM` only into paths that actually propagate cancellation into cancellable I/O. Never swallow `SIGTERM` around synchronous blocking work that ignores cancellation.
- **Resource cleanup**: Preserve drop/close ordering when extracting helpers; never leak file descriptors, Unix sockets, child processes, or spawned tasks on error paths. Spawn tasks only in pipeline orchestration functions, and keep `select!` arms strictly to dispatch.

### Comments
- Write concise, single-sentence English comments (≤ 20 words, including `///` doc comments) **only** for non-obvious constraints, concurrency/ABI invariants, host quirks, or security boundaries.
- Never narrate what the code already says, never write design rationale essays, history, incident recaps, or commented-out code. Re-read every added comment before committing and trim or delete unnecessary ones.

---

## 3. C Entry Loaders & Inline JS Bridge (`loaders/`, `crates/bridge/src/bridge.js`)

- Keep every C loader minimal (~80–150 lines), warning-free under `-Wall -Wextra -Werror -fvisibility=hidden`, and completely outside Rust's `unsafe_code = "forbid"` workspace.
- Loaders use only documented dynamic-linker and N-API entry points; host memory and host files on disk stay unmodified.
- Keep `bridge.js` strictly as a stateless pass-through (host event forwarding + atomic RPCs). Never put OneBot conversion, persistence, media caching, third-party packages, or TCP listeners inside the host process.
- Never load external `.js` files, never call CJS `require()` on local files, and never use `vm.Script` or `vm.compileFunction` inside the host process. Access Node built-ins strictly via `process.getBuiltinModule('node:...')`.
- Runtime paths handed to the host (deployed `.so`, bridge Unix socket, shared data paths) use randomized neutral names.
- The watch host follows the same split: the JVMTI agent only fetches the dex over the bootstrap socket and hands it to `InMemoryDexClassLoader`; the Java bridge speaks the same NDJSON `BridgeFrame` protocol as `bridge.js`. No ART hooks, class redefinition, Frida/Xposed, APK repacking, or dex files on disk.
- Keep `crates/bridge/watch/src/ipc/wire/core/` on `java.*` only so `CoreTest` runs on a plain JVM; host classes are reached by reflection, and compile-time stubs for host superclasses live in `stub/` and never enter the dex.

---

## 4. Web Console Style (`crates/webui/`)

### Pure Logic & Template Separation
- Separate pure view logic (sorting, filtering, validation, formatting, status-to-badge mapping) into pure helper functions rather than embedding logic inside `maud` markup blocks.
- Do not introduce black-box automatic form generators over plain HTML/htmx forms.

### Page Boundaries & Interactive State
- Split pages along real UI boundaries (toolbar, table/row items, cards, dialogs) into focused modules; avoid packing an entire page into a single giant function.
- Keep modal dialogs and confirmation controls mounted outside periodic SSE swap targets so background refreshes never destroy an open dialog mid-interaction.
- Reuse thin shared UI primitives (`widgets.rs`: callout, form field, table, card, dialog, button, badge) instead of duplicating markup.
- Avoid deeply nested inline conditionals in templates; map homogeneous enum/status branches through centralized lookup helpers (label, badge class, icon).

### Interface Copy
- Use formal, objective product-documentation copy: neutral statements, no colloquialisms, no anthropomorphism, no second-person pronouns ("你"), no internal codenames, consistent terminology across every page.

---

## 5. Testing Rules

- **Test behavior, not source text**: Never write tests that `grep` or read `.rs`, `.c`, or `.js` source files for internal identifiers or formatting. Assert runtime behavior, wire contracts, database transactions, rendered HTML/HTTP responses, or CLI stdout/stderr/exit codes.
- **Test each rule once at the layer where the risk lives**: persistence and transactions against real `redb` temp files, bridge framing over real Unix sockets, OneBot auth/status codes in adapter handlers, console auth/CSRF/escaping in `webui` router tests. Never duplicate DB logic inside fakes and assert the fake.
- **Independent expectations**: Derive expected values from requirements, failure cases, or independent inputs—never copy constants or re-implement the algorithm under test. Do not assert verbatim log wording, third-party library internals, trivial getters/setters, or write assertion-free / always-skipped tests.
- **Keep tests intact during pure refactors**: Do not modify existing tests during structural refactors unless removing a brittle source-grep test or adapting an explicitly changed internal signature.
- **Keep test volume proportional to real risk**: If new test code significantly exceeds implementation code, check for redundant coverage.
- **Mutation check for critical logic**: Before finishing critical codec, state-machine, auth, or safety logic, temporarily introduce a compiling bug in that logic, verify a test catches it, then revert cleanly.

---

## 6. Releases

- Push a signed `vX.Y.Z` tag; the release workflow builds the packages and image and injects the version from the tag through `CYMOTHOA_VERSION`, so no version-bump commit is needed.
- Local builds report the `Cargo.toml` placeholder `0.0.0-dev` unless `CYMOTHOA_VERSION` is set.
