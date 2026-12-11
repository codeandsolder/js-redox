# js-redox

Provenance-preserving static recovery for hostile browser JavaScript and embedded WebAssembly. The pipeline reconstructs captured source projects, applies only proof-gated semantic rewrites, recovers module/VM/WASM structure, and keeps exact captured bytes authoritative.

## Layout

- `data/` — original uploaded archives.
- `corpus/taobao/` — extracted real-world Fireye / ET samples.
- `corpus/generated/` — source ↔ virtualized ground-truth pairs.
- `corpus/manifest.json` — asserted positive/negative regression corpus.
- `src/jsvm-safe-core/` — proof-gated semantics-preserving JavaScript rewrites.
- `src/jsvm-lift/` — capture/project analysis, structural scanning, VM recovery and bundle/module tooling.
- `src/jsvm-lift/src/bin/sourcemaps.rs` — `sourcemaps compose|project`, backed by the shared Rust source-map recovery implementation.
- `src/wasm-redox/` — WASM validation/readability, deep CFG/state-machine recovery and JavaScript/WASM boundary proofs.
- `scripts/` — capture pipeline, proof correlation, build, benchmark and regression helpers.
- Large unpinned-corpus acquisition, grading, catalog, and review tooling lives in [`codeandsolder/js-redox-corpus`](https://github.com/codeandsolder/js-redox-corpus); this repository keeps only engine-facing and pinned-regression tooling.
- `third_party/` — pinned reference implementations / corpus generators.
- `work/` — disposable derived analysis output.

## Build

The Rust side is one Cargo workspace with five crates: `jsvm-safe-core`, `jsvm-lift`, `knitsail-ast-site-probe`, `wasm-redox`, and `work-budget`. It uses a single root `Cargo.lock`, shared dependency-version pins, and `rust-version = "1.100"`. Whole-workspace correctness gates are therefore ordinary Cargo commands:

```sh
cargo fmt --all -- --check
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Workspace lints additionally deny unsafe code and Clippy's `unwrap_used`, `expect_used`, `panic`, `todo`, and `unimplemented` classes across every member and target. Detector mismatches are expected to fail closed instead of terminating analysis.

Use the managed site `cargo` command (with the workspace's pinned `rust-toolchain.toml`), which executes through the mandatory sccache runtime. Build or run only the tools needed; ordinary builds retain leased intermediates rather than publishing a second target tree:

```sh
cargo build --locked -p jsvm-lift -p wasm-redox --bins
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- --help
```

When native host execution is actually required, explicitly materialize an invocation-owned bundle in a **new** directory and use the managed artifact runner:

```sh
cargo --destination-artifacts "$HOME/build/js-redox-native" build --locked -p jsvm-lift --bin capture-project
sccache --cargo-destination-list "$HOME/build/js-redox-native"
sccache --cargo-destination-exec "$HOME/build/js-redox-native" 0 --host -- capture.har work/capture-project
```

Use the listed artifact index, and delete the bundle once finished. Do not copy compiler outputs into a second workspace target directory or invoke the raw rustup Cargo binary.

### Deep lazy-cell handler provenance (on demand)

For source files whose structural scan reports a lazy-registry indirect-call candidate, run the separate Rust proof pass on the **exact original or recovered child bytes**:

```sh
cargo run --locked -p jsvm-lift --bin lazy-cell-explain -- path/to/embedded-child.js \
  --output work/lazy-cell-explained
```

The static-entrypoints command accepts an imported browser capture project and constructs the *initial* HTML script-root graph from captured document markup, including script ordinals, parser-blocking/deferred/async/module classification, first base href and exact candidate captured source bodies matched by URL and SHA-256. For each captured executable script it also builds a reusable source-local direct-call graph from AST-resolved lexical function bindings and immediately invoked function literals, retaining unresolved dynamic calls and possible rather than actual top-level reachability. It never assumes script completion order from HTML ordinals or turns callback arguments into executed calls. Usage: cargo run --locked -p jsvm-lift --bin static-entrypoints -- path/to/capture-project --output path/to/report.json. The same command composes existing source-index and contextual JS-reference/import-map artifacts to traverse static ESM imports and re-exports across captured modules, retaining all same-URL response versions as candidates and dynamic imports as untraversed candidate edges. JS reference spans are bound to the *formatted* source SHA rather than incorrectly used as original raw script positions. Both SHA identities are reverified, and every traversed imported source is independently checked against its original capture-manifest body SHA and URL. When V8 precise coverage artifacts exist, the same report also joins exact captured HTML script bytes to counter-positive runtime script IDs, CDP sessions, execution contexts and correlated URLs. Positive source bytes do not establish which HTML tag ran or which function/call executed; V8 coverage offsets are UTF-16 and are never silently applied to original/analyzed UTF-8 source-byte spans. The output schema is intentionally v3. It does not prove import-map timing, selected response versions, or runtime dispatch; source-condition-dependent execution is a separate proof stage.

For any JavaScript file, the standalone source-surface command lists exact original-function byte spans when called with only a path. Add one or more --function START:END arguments to inspect calls, external references, member writes, direct eval candidates, dynamic imports, and nested lexical depth for those functions. This is an opt-in and source-independent syntactic inventory, not a runtime-effects analysis; all event offsets are SHA-256-bound to the input. Usage: cargo run --locked -p jsvm-lift --bin source-surface -- path/to/code.js [--function START:END].

The reusable function-surface API accepts multiple selected function spans and collects evidence in a single AST traversal (scaling with AST size and lexical nesting, rather than rescanning the source once per recovered handler). The singleton API delegates to the same code, with no separate semantics.

The analyst-facing handler project also emits a generic, source-mapped behavior inventory for every captured function: exact call expressions, member writes, potential direct eval/Function constructors, dynamic imports, nested-function depths, and external lexical references with resolved declaration identities. The per-handler evidence JSON is explicitly syntactic, not proof of executed effects. This makes exact handler-key attribution and cross-file navigation possible without executing untrusted code.

The separate research-grade `lazy-resolver-probe` example can derive *possible* phase values from proven prototype-method phase closures and check each exact handler capture against independently proven state-field, prototype-carrier, and resolver-index semantics. It is intentionally opt-in and keeps its output distinct from the source project:

```sh
cargo run --locked -p jsvm-lift --example lazy-resolver-probe -- \
  path/to/embedded-child.js
```

Both tools emit a scope-aware phase-binding mutation audit. A single syntactic initialization is not taken as proof of immutability if a nested direct eval call, with statement, or later resolved write can reach the same binding. The audit does not establish when initialization executed. A separate reusable proof API, `proven_original_prototype_phase_return_at_event`, composes source-wide lexical phase-function stability with a source-exact flattened-machine equality at one event. It refuses any mutation hazard and returns the value the original phase function **would return if called at that event**; it does not claim the call executed or that the equality persists to a later dispatch. The optional `receiver-proof-inventory --phase-closures --phase-event-start=N --phase-event-end=M` report exposes this composite proof alongside the independently established equality and mutation audit.
Both tools use the reusable, budgeted lexical-mutation analyzer for any resolved JavaScript binding. It distinguishes syntactic direct eval from indirect comma-sequence eval, excludes shadowed/unrelated scopes, and supplies the innermost enclosing-function span for each hazard. The source project joins those exact sites to captured original handler spans and links each containing handler in its README. This is evidence of source containment only: it never implies the handler ran.\n\nBoth tools emit a scope-aware phase-binding mutation audit. A single syntactic initialization is not taken as proof of immutability if a nested direct eval call, with statement, or later resolved write can reach the same binding. The audit does not establish when initialization executed.

Its JSON reports `conditional_phases`: `compatible_return_structure=true` means the original handler is selected **under that explicit phase premise**. It does **not** prove the phase at a particular interpreter call, registry-slot persistence, or an observed invocation. The optional final integer argument limits focused analysis to the first N independently proven handler captures; omitting it examines all.

The analyst report now has schema jsvm-lazy-cell-proof/v2, with mutation-hazard source intervals and source-linked containing functions; consumers of the draft v1 format should update directly. No compatibility shim is provided.\n\nThis deliberately stays outside the fast default browser-project pipeline. Its `analysis.json` records SHA-256-bound source spans, exact constructor/receiver origin, specialized lazy-cell factory calls, original registry-install provenance, and individually proven captured handler functions. `handlers/` contains independently formatted readable views of those original function literals with a local navigation README. A proof that a wrapper **captured** a handler is not a proof that a given browser invocation **returned or executed** that handler: dynamic resolver phases, registry-slot persistence, and observed control flow remain separate obligations. An existing nonempty output directory is refused to avoid stale generated files.

## Readable JavaScript source-tree reconstruction

Optional execution-observed eval inputs can be attached directly to the static source-tree command, using native Rust/OXC evidence checking (no Node or ZIPP required at import). [Usage and provenance contract](src/jsvm-lift/OBSERVED-EVAL-IMPORT.md).

A browser capture is **not** required to statically reconstruct ordinary JavaScript files.
The source-tree mode recursively scans JS, MJS, and CJS files, applies AST-driven
constant recovery, nested numeric-state control-flow reconstruction (for and
adjacent-initializer while dispatch), and removal of unread dispatcher-state
writes, then writes a **navigable directory of real transformed JavaScript**.
The regular safe transform also evaluates ECMAScript abstract equality across
statically known primitive values (`null`, `undefined`, strings, numbers,
booleans), restructures constant `switch` dispatch with strict-case matching
and source-order fallthrough, and simplifies empty `if` arms without losing
the condition's side effects. Unselected switch cases with observable hoisted
or lexical bindings are retained; dynamic tests are not guessed. The numeric
state-graph reducer also handles `for (var state = initial; ...)`, state
transitions inside `var` declaration initializers, and sequential terminating
`return` cases, preserving function-scoped hoisted variables across branches.
Arithmetic-switch dispatchers also retain the exact primitive types of
conditional state assignments: string, boolean, null and undefined labels are
matched using JavaScript's strict `switch` equality rather than numeric
coercion. Even an `undefined` state is not assumed to terminate a loop: only
the original loop condition may establish termination, and the next switch
case (including `default`) is simulated when the loop continues.
Static and recovered register-array lookups use JavaScript `ToPropertyKey`,
not `ToNumber`: canonical keys such as `"1"` may resolve an indexed
array element, but
`true`, `null`, `"01"` and other non-index property keys are not
mistaken for numeric array elements.
For a nonadjacent state initializer, a direct `eval` in an unrelated sibling
callback does not block reconstruction of another callback's **own** numeric
state. That exception is proven by the exact Oxc lexical state symbol and its
owning function scope; captured ancestor state, direct eval, `with`, or mapped
`arguments` in the state-owning function remain protected.
An effect-aware primitive evaluator simplifies expressions with a known result
while preserving original calls, getters and assignments in evaluation order,
including logically dead RHS expressions; return-value comma expressions drop
inert prefixes without altering the indirect-call semantics of callee commas.
Within function bodies, discarded expression values can also be lowered to
normal statements: comma sequences become ordered statements, `&&`/`||`
become conditional branches, and ternaries become `if/else`. Dynamic tests
are evaluated once, direct/indirect calls preserve their syntax, and generated
blocks cannot accidentally introduce string directives. The original
statement is left intact at top level, where its completion value can be
observable through JavaScript `eval`. An `if ((setup(), ..., condition))`
whose `if` already occupies a statement slot in a function/block is likewise
split into ordered setup statements followed by the original final test and
branch bodies, without creating a new lexical scope. Bare nested/unbraced
`if`, loop and labelled bodies retain their original single-statement shape.
Assignment-right comma expressions are also split for lexically resolved,
stable identifier targets, retaining
operation order; dynamic/computed member targets and RHS anonymous function
or class name-inference hazards remain intact. Semantic recovery always
runs first to a fixed point, with presentation-level expression lowering only
on subsequent no-op semantic passes; this prevents cosmetic AST rewrites from
hiding decoder calls or other semantic patterns before they are recovered.
The fixed-point engine also hashes each complete intermediate source using
SHA-256, verifies an exact byte match before declaring a repeated state, and
stops immediately on a multi-pass rewrite cycle (A → B → A or longer), rather
than silently burning the iteration limit. Cycle reports include the first
and repeated iteration, period and source digest; they are distinct from an
ordinary unchanged fixed point. Static decoder recovery uses the same guard.
A bounded bitwise algebra pass recovers simpler 32-bit formulas from
symbol-resolved, locally established primitive Number and Int32 facts. It derives
Boolean truth tables for each output bit of an exact linear combination of
bitwise expressions, using the signed weight of the sign bit. Up to four
input symbols are supported: all Boolean assignments are evaluated in
parallel as 16-bit selector masks. Relative to the all-zero input, each
input-bit contribution must preserve or toggle only its corresponding
output bit; carries, borrows and non-Int32 results outside that certificate
are rejected. Equal truth tables are grouped into arbitrary word masks.
Memoized Boolean decomposition and mask composition choose the shortest
of the generated formulas, emitting it only if shorter than the input.
This is exhaustive equivalence within the admitted arithmetic domain,
not a proof of globally minimal expression size. Possible BigInt/object
coercions, direct eval, deferred writes, potentially observable negative
zero and arithmetic outside the exact JS Number range remain excluded.
This can turn obfuscated byte composition into ordinary `low | high`
without special-casing any provider or function.
A complementary effect-preserving algebra pass rewrites bounded affine
combinations involving complemented bitwise XOR, retaining the original
number and evaluation order of JavaScript coercions even when operand values
are objects with stateful `valueOf` methods. Proven-primitive Int32 bindings
can additionally simplify control-flow bit-mask tests; unproven return values
remain in the two-coercion form instead of making unsafe assumptions.
These passes apply to ordinary JS, not a framework or specific obfuscator.
The original source directory is not modified.

```sh
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- source-tree   path/to/original-js-tree work/readable-js-tree --max-iterations 12 --format-output
```

The output preserves relative source paths and contains linked README.md
navigation plus reconstruction.json with per-file transformation counts.
The --format-output flag creates an **analyst presentation view**: it may alter
behavior in code that inspects Function#toString. Omit it when textual fidelity
matters. Unknown control-flow shapes are left intact and inputs that could not
be recovered are preserved, explicitly labeled rather than silently omitted.

This mode starts from local JavaScript sources. Acquiring HTML/script URLs
and resolving indirect dynamic imports remain separate tasks, and a static
reconstruction does not prove a particular browser execution.

## Pinned real-corpus evaluation

`corpus-eval` is the single engine-facing evaluator for pinned private/real-world JavaScript corpora. The manifest owns capture hashes and acceptance policy; the evaluator formats, safe-deobfuscates, and structurally scans each raw sample through the Rust library APIs in-process. Node is used only as an independent syntax check for generated analyst/deobfuscated source. Reference samples are hash-verified but never executed.

```sh
cargo run --locked -p jsvm-lift --bin corpus-eval -- \
  path/to/manifest.json --corpus-root /path/to/private/corpus \
  --report /path/to/report.json
```

The evaluator includes the safe-deobfuscation structural inventory for each analyzed sample: original and recovered AST counts, short binding/reference counts, maximum sequence length, and maximum direct else-if chain length. Short names are a syntactic proxy, not a measure of semantic naming quality. The evaluator uses a temporary directory for syntax-check inputs and leaves only the explicitly requested report behind. Public metadata can therefore remain in Git while private sample bytes live elsewhere.

## Suspicious-structure triage

`sus-scan` is the cheap first-pass structural scanner used to rank code before deeper recovery. General AST-level obfuscation structures live in `src/jsvm-lift/src/structural_signals.rs` rather than being mixed into the scoring collector.

The structure module uses small detector registries by AST node type. Detectors emit explainable `StructuralSignal` records; the main scanner owns clustering, weighting and output. New families should therefore be added as a detector plus positive/control fixtures in `corpus/generated/sus-scanner/`, without vendor-name checks.

Current structural families include same-array rotation (`x.push(x.shift())`, including literal bracket members), checksum-driven rotation bootstraps, dense operator/call proxy tables, self-disabling one-shot wrapper factories, direct literal-table decoders, numeric-expression helpers, and lexically proved selector-controlled operator dispatchers. Ordinary numeric selection (including enum mappings) remains raw discovery evidence, not actionable residual debt. Scanner v11 also separates generic numeric helpers (including packed-lane arithmetic and bit permutations) from actionable linear mixed Boolean-arithmetic candidates. Complex linear subexpressions remain candidates even inside conversion or nonlinear wrappers. The classification describes expression structure, not proven obfuscation or an equivalence certificate. Selector evidence requires distinct selected operations over the same formal operand cells and shares return-path analysis with safe selector specialization. Low-level evidence may deliberately remain below the standalone cluster threshold; repeated evidence or a stronger composite structure promotes the region.

Coverage is intentionally measured separately from generic suspicion scoring. On the 47-file real corpus plus 3 VM hard negatives, the simple scanner and structural scanner both cluster 49/50 files, but the structural layer names concrete obfuscation families in 17 files (16 real + the Yandex VM-negative that genuinely contains a rotation bootstrap). That named coverage is the useful metric because the families map directly onto safe deobfuscation passes such as table decoding, pure-helper evaluation, and selector specialization.

## Fast analysis of a recorded browser execution

For a browser capture already processed into a project, rerun just the
observed invocation explanations and provenance graph without repeating
deobfuscation, module recovery, or VM scans:

~~~sh
cargo run --locked -p jsvm-lift --bin trace-explain -- path/to/recovered-project
~~~

The invocation path page contains original-source AST guard matches and
concrete, debugger-witnessed selected-arm transitions, with the raw trace
unchanged except for derived witness metadata. A recorded true/false
value alone does not prove the branch was taken: the next pause must be
verified inside the selected AST arm. Missing or ambiguous evidence is
explicitly left unresolved. The general readable tree is never
specialized away based on a single recording.

## Current pipeline

The target is a provenance-preserving **browser capture -> readable source project** pipeline, with VM devirtualization as one transformation stage rather than the whole product.

Live recorder captures can additionally include V8 precise execution coverage
per CDP target session. When available, the project emits a readable view under
src/_observed/ and joins positive execution witnesses to exact runtime script
IDs, sessions, execution contexts, source bytes, and graph nodes. Scripts with
no positive counter remain in the general source tree: zero or missing coverage
does not prove non-execution. V8 ranges use UTF-16 rather than UTF-8 offsets.


```text
HAR or browser "Webpage, Complete" capture
  ↓
capture normalization + exact raw resources/
  ↓
HTML inline-script extraction + source/source-map/module references
  ↓
document import-map normalization + scoped/bare-specifier resolution
  ↓
Oxc parse/codegen validation into readable src/
  ↓
safe static deobfuscation from exact captured bytes + formatted src/_readable/
  ↓
Webpack/Next chunk/direct-table + named global/member-loader module recovery into src/_modules/
  ↓
static generated-code recovery (Function(...) today; eval-like forms next)
  ↓
bounded recursive safe recovery + scanning of generated-code bodies
  ↓
VM/CFF detection + switch/table semantic IR
  ↓
role-normalized devirtualization where the dispatcher linkage is proven
  ↓
exact WASM extraction/dedup + readable/deep analysis + JavaScript/WASM boundary correlation
  ↓
proof-gated static browser API callsite recovery (fetch/XHR/beacon/WebSocket)
  ↓
readable recovered modules + analysis/provenance graph
```

The directory contract is intentionally simple:

- `resources/` preserves captured response bodies or saved-page files exactly.
- `src/` contains parser-validated/readable or recovered source.
- `src/_deobfuscated/` contains semantics-preserving recovery from the exact captured JS bytes.
- `src/_readable/` is the formatted human-facing view of those safe-deobfuscated outputs.
  It now recovers meaningful lexical component names from embedded constant
  `__name`, `displayName`, or `name` metadata through nested factory wrappers
  (e.g. `var v = define({__name:'Footer'})` becomes `var Footer = define(...)`).
  It additionally recovers descriptive lexical names from explicit object
  destructuring (`{footerBg: v}` → `{footerBg: footerBg}`, including defaulted
  and nested bindings) and static property-reference aliases
  (`var x = Object.create` → `var objectCreate = Object.create`). These work
  with ordinary source objects and member paths, not a framework or built-in
  whitelist. Lower-priority operation-result labels preserve explicit call or
  construction origins, including recovered local/import aliases, exact
  computed keys, await and sequence-result wrappers, and detached call
  receivers. Conditional and fallback results inherit a descriptive role
  only when their non-default alternatives agree; unresolved or conflicting
  alternatives remain unnamed. Ordinary unshadowed intrinsic names can
  receive compact conventional labels; none of these
  labels is a proven type or value. Metadata, export/property roles and
  stable copies take precedence. Renaming follows Oxc lexical identities
  and preserves shorthand
  object keys and public export names through explicit aliases. Existing
  meaningful identifiers, name collisions, reserved words and dynamic scopes
  are respected. The presentation layer also eliminates redundant aliases of
  unshadowed standard intrinsic properties, e.g. a stable
  objectCreate = Object.create binding becomes direct Object.create references.
  A formerly detached call stays detached as (0, Object.create)(...), so its
  receiver is not accidentally rebound. It rejects alias writes/redeclarations,
  exports, dynamic scope, shadowed intrinsics, direct local builtin mutations,
  and reads whose initialization cannot be proved. The initialization proof
  follows closure creation and all possible observations of a private hoisted
  callable rather than relying on textual declaration order. Nested declaration
  edits compose from the inside out; source edits use validated original-byte
  ranges. Alias elimination deliberately
  assumes standard intrinsic members have not been monkeypatched by other
  scripts and are ordinary native data properties: it is for source reading,
  **not a proof of cross-script runtime equivalence**. Arbitrary object
  getters/properties are not inlined. **Only this analyst view** changes;
  the proof-checked deobfuscation and captured bytes remain unchanged.
  When a captured ESM dependency exports a descriptive lexical name
  (such as `export {Footer as t}`), the same project stage also recovers that
  name in importing modules (`import {t as b}` → `import {t as Footer}`).
  It handles functions and helpers as well as components, and can recover
  descriptive public export keys when the source binding is minified (e.g.
  `export {S as createApp}`). An explicit source/forwarded identity takes
  precedence over a different public alias. This works through named
  reexports and unambiguous star barrels. It preserves ESM
  public names, import specifiers, object-property keys and export aliases,
  uses the existing captured module resolver rather than guessing URLs, and
  does not rewrite the shared formatter cache or exact deobfuscated source.
  For an individual file, use `js-format --semantic-names INPUT OUTPUT --report REPORT.json` to obtain the initial presentation-pass counts and input/output SHA-256 hashes. The report counts accepted binding renames and intrinsic alias substitutions, separately from proof-checked recovery.
- `src/_modules/` contains explicit Webpack/Next modules from chunk/direct-table shapes plus named factories recovered from global AMD `define("name", [...], factory)` and structurally proven member-loader calls such as `LWR.define(...)`, `Ya.define(...)`, or local `.define + .require/.loadModules` loaders.
- `src/_dynamic_deobfuscated/` contains proven safe recovery of generated-code children; exact recovered bytes remain the fallback when validation refuses a child.
- `src/_dynamic/` contains formatted analyst views of generated-code children after the selected safe stage.
- `src/_devirtualized/` contains semantic modules and pseudocode for supported direct-switch and function-table VMs.
- `analysis/` contains machine-readable provenance, import-map/module-resolution state, VM evidence, transform metadata, and `api-surface.json` static browser-request callsites.

This separation is important: presentation/deobfuscation passes never overwrite the original capture or make provenance ambiguous.

Capture recovery builds the entire project in a private sibling staging directory. It publishes the completed tree only after the selected analysis stages and final budget checks succeed. A failed recovery leaves an existing project unchanged; the single-writer publication uses atomic directory exchange where available, otherwise rename with rollback. It does not promise crash durability. Project-owned scanner and semantic IR reports declare `path_base: "project"` and use project-relative paths, so the published project can be moved without breaking those references. Standalone file reports use absolute external paths; in-memory reports use source labels.

### Capture-to-project prototype

Run the one-command driver through managed Cargo:

```sh
cargo run --locked -p jsvm-lift --bin capture-project -- capture.har work/capture-project
cargo run --locked -p jsvm-lift --bin capture-project -- "Saved Page.html" work/saved-project
# No Chromium needed: fetch the HTML, linked scripts and module dependency graph with HTTP:
cargo run --locked -p jsvm-lift --bin capture-project -- https://example.org/ work/example-site
# Tune bounded network acquisition for large sites:
cargo run --locked -p jsvm-lift --bin capture-project -- https://example.org/ work/example-large --http-max-resources 512 --http-max-resource-mib 32 --http-max-total-mib 256
# Large captures / intentional oversubscription of content-only subprocess stages:
cargo run --locked -p jsvm-lift --bin capture-project -- capture.har work/capture-project --jobs 8
```

The URL form runs an HTTP-only acquisition using a browser-like request and a cookie jar,
follows the HTML's explicit `script src` declarations, `modulepreload` links,
inline/imported literal ES module dependencies, static worker references, and
import maps (including scoped and prefix mappings via the existing resolver).
It persists the fetched HAR in `analysis/http-capture.har` and a concise
coverage/failure report in `analysis/http-static.json` before presenting the
normal deobfuscated `src/` project. **Start in `src/ENTRYPOINTS.md`**: it links
HTML script declarations to the actual formatted/recovered JavaScript files and
follows statically resolvable imports through the captured module tree. HTML
`modulepreload` and `preload as=script` hints are included as separately labeled
roots, so page and framework chunks are discoverable even without a direct
import from an entrypoint. Preload hints do not establish actual execution.
It does **not** run JavaScript; client-generated script URLs and computed
imports may require the browser recorder. Request count and per-resource/total
response size are bounded.

For a normal browser **Save Page / Webpage, Complete** export, the companion `Saved Page_files/` directory is discovered automatically. `--assets-dir` can override it. Saved-page files get stable synthetic URLs for graph resolution; an original page URL from Chromium's `saved from url=(...)` marker is retained separately when available.

The driver runs capture normalization, readable-source materialization, source-map recovery, literal module/worker reference analysis, document import-map resolution, safe deobfuscation, explicit bundle-module extraction, generated-code recovery, VM triage/devirtualization, WASM correlation, static browser-API callsite recovery, provenance-graph construction, and an analyst-facing project README. Import maps are resolved with exact, prefix and scoped mappings; multiple maps keep earlier exact definitions, and document context is propagated only through captured module imports so worker graphs do not accidentally inherit page import maps.

`api-surface --project` analyzes the selected safe-deobfuscated source when available and otherwise the parser-validated source view. The `capture-api-surface/v11` contract recognizes scope-proven browser API calls to `fetch`, `navigator.sendBeacon`, `WebSocket` and stable, non-reassigned `XMLHttpRequest` receivers. Global/static and computed property paths share the same proof-gated, pure constant evaluator; `globalThis[key]` where `key` is an immutable, provable `"fetch"` is equivalent to `globalThis.fetch`, but a dynamically unresolved key never becomes an exact callsite. Exact source spans, static URL/method values and argument expressions are preserved. The v11 callable model additionally follows immutable lexical function aliases (including chained aliases), native `bind` with a known receiver and captured prefix arguments, and aliased WebSocket/XMLHttpRequest constructors. Detached receiver-dependent methods do not count as valid invocations until their receiver is established. Binding and rebinding retain exact source-local declaration/bind witness spans and function-object identity; a bound function's own properties are distinct from the original API's properties. Unknown-length argument spreads terminate exact positional inference. Callsite records expose `api_origin`, `invocation_form` and `binding_witnesses`, including in the source graph. A known mutation of an original API property no longer discards potentially valid calls through a captured function value; those calls retain candidate status and mutation witnesses. Immutable namespace object aliases and nested, computed-key destructuring participate in the same callable model. Explicit `call`, `apply` and `Reflect.apply` dispatch use the original callable's receiver requirements and positional evidence, including bound prefixes; literal arrays preserve holes and unknown spreads without inventing shifted arguments. Known invalid primitive apply argument arrays are excluded. Source-visible replacement of global namespace properties, native Function.prototype dispatch methods or a resolved callable's own bind/call/apply members downgrades dependent invocations, not unrelated direct calls. Reflective mutation calls through supported namespace aliases also produce mutation witnesses.

The callable analysis also specializes source-local, straight-line wrapper functions (function declarations, immutable function initializers, lexical aliases and inline functions) that directly delegate to a recognized API or another proven wrapper. Semantic formal-parameter identity drives exact positional substitution, including reordered arguments, constants, rest forwarding and callable-valued arguments; detached receiver-dependent methods are still excluded. Mutable/ambiguous bindings, dynamic eval scope, mapped arguments-object usage, parameter escapes and cycles do not become exact forwarding proofs. A source-derived positional bound prevents repeated rest forwarding from expanding exponentially. Wrapper rows retain the outer callsite, `forwarded_sink_span` and a chain of source-local function/forwarded-expression witnesses; the original syntactic sink row remains, and the graph links it through `api_forwarded_invocation` when its identity matches. The project summary counts forwarded callsites separately. These are conditional source-specific behaviors, not execution observations. Native dispatch inside those wrappers shares the same target/receiver/argument routing as ordinary native dispatch, including forwarded callable and Reflect namespace values, materialized argument arrays crossing wrapper frames, and rest arrays. Private array values retain ordered element origins rather than copying syntax into a different lexical scope. Indexed apply argument access does not require the array iterator; spreading a known array does, so iterator mutations only downgrade dependent specializations. Bound function mutation identity is the complete creation span (bound_function_span), preventing collisions when nested bind expressions share a start offset. Ordered immutable local declarations use a scope-resolved value frame shared with the formal parameters. Private arrays and plain data records retain argument origins (including computed constant property keys) and reject unsupported initializer effects, forward references and escaping aliases. Synchronous functions returning existing native callable values can be specialized at their outer invocation, including nested return-value aliases and constructor invocations. A returned value does not restore a detached member receiver. Synchronous return factories may also create native bound functions with proven receivers and captured positional arguments. Returned native callable values and immutable aliases are indexed before mutation analysis, so the ordinary native call/apply/Reflect.apply resolver sees their identity and factory dependencies. For a bound value made by a factory, bound_function_span identifies the factory call's allocation site; a separate bind witness identifies the native operation in the function body. Different call sites remain distinct, whereas repeated dynamic allocations from one site are abstracted together. Neither source site establishes runtime object equality. Closure factories that require a new captured environment, async returns and arbitrary initializer calls are not interpreted as native identity. The shared pure ECMAScript primitive evaluator now consumes semantic frame bindings directly, including arithmetic, comparisons, logical and conditional expressions, concatenation, and primitive template substitutions. Computed primitive values retain the original expression span and participate in request-method and property-key inference without source rewriting. Structural reference requirements are cached by function and sink identity; primitive coercion and private-array spread requirements are checked against each specializing invocation, not cached as values.

The mutation model walks globally resolved assignment, increment/decrement and deletion targets with independently proven or unknown property segments. It also recognizes scope-proven `Object.defineProperty`, `Reflect.set`, and `Object.assign` calls, including literal source properties and nested literal spreads; unknown source objects introduce unknown keys. Reflective writes are conservatively possible mutation evidence rather than proof that the write succeeded, because setters, proxies, native API replacement or exceptional exits can alter their effects. It recognizes equivalent `window`, `self` and `globalThis` namespace writes, including replacing an ancestor object such as `window.navigator`. Proven replacement of a standard API binding suppresses that family's standard API claim. When a computed namespace write *might* replace a recognized binding, subsequent matching calls remain visible as `fetch_candidate`, `send_beacon_candidate`, `websocket_candidate` or `xhr_open_candidate` rather than being mislabeled verified. Each record carries `binding_status` (`standard` or `candidate`), a specific proof reason and its statically recovered arguments. Method values under a potentially replaced API use `method_status=conditional`. XHR receivers that escape or may have a mutated constructor/prototype method also remain candidates. Candidate sites never generate verified `api_target` graph edges, even for literal absolute URLs; the selected original/deobfuscated source and callsite are still connected. The artifact additionally stores deterministic `mutation_sites` with source spans, operation, definite/possible status, target-path segments and affected API families. Calls refer to mutation-site ordinals inside their own source unit; the provenance graph attaches each `api_mutation` node to the selected source derivative and links it to related `api_callsite` nodes with `api_mutation_evidence` edges. These edges show static causal possibilities, not runtime execution.

Fetch method inference uses ordered inline RequestInit object overwrites, optional inherited `Object.prototype.method` ambiguity, valid HTTP method-token normalization and forbidden-method checks. Prebuilt `Request` input, mutable variables, computed keys without a proven value, shadowed bindings and argument values with side effects remain unresolved instead of guessed. The model is sound relative to the analyzed source and explicit standard-browser-binding assumptions; it does not prove that no other scripts, extensions, injected code or host activity changed the browser environment. It does not wrap browser APIs, execute captured JavaScript or depend on V8 instruction tracing. Relative URLs remain relative unless a document base is proven; verified `api_target` edges require exact absolute network URLs and non-candidate source semantics. More general RequestInit dataflow, wrapper libraries, axios/GraphQL inference and arbitrary runtime-generated code recursion remain separate work.

`capture-import` normalizes HAR files, recorder bundles, and saved HTML plus its companion resource directory into the same `capture-project/v1` contract in `capture-manifest.json`. `capture-project` is the supported Rust orchestration front door; the supported capture-to-analysis processing path is Python-free. It combines in-process Rust stages with sibling Rust tools and keeps capture-kind dispatch owned by the normalized manifest rather than duplicating importer detection.

`source-materialize` produces the readable `src/` tree. JavaScript is parsed and regenerated by Oxc; parse failures fall back to the exact raw body and are recorded rather than silently discarded. Inline browser `<script>` blocks are classified by their HTML script type: classic/module JavaScript is executable, `importmap`/`speculationrules`/JSON MIME types are structured data, and other non-JavaScript script blocks remain inert text. Content-only work is keyed by exact SHA-256 and parallelized: identical JS bodies are formatted once and the derived result is materialized for every captured occurrence with explicit reuse provenance. Fuzzy similarity is never treated as semantic equivalence; request-specific GTM/config variants and randomized challenge code remain distinct.

`bundle-materialize` treats Oxc spans as UTF-8 byte offsets against the exact derived JS bytes, clears and reproducibly rebuilds `src/_modules/`, keeps captured Webpack/Browserify IDs or explicit named-loader module names as canonical identity, places direct Webpack tables under `module-table-NN/`, Browserify tables under `browserify-modules/`, global AMD factories under `amd-modules/`, and member-loader factories under `member-named-modules/`. Bundle inventory is also exact-content keyed, so duplicate safe-deobfuscated bodies are parsed once. Extracted module wrappers are formatted in parallel from provenance-neutral templates; exact duplicate templates share one formatter invocation, then each output receives its own parent/span provenance line. `bundle-unpack` accepts bare or parenthesized Webpack function/arrow wrappers, canonical Browserify `{id: [factory, dependencyMap]}` tables with symbolic dependency maps preserved, global named AMD `define("name", [deps...], factory)` calls, and structurally module-like member calls such as Salesforce LWR, Yandex `Ya.define`, and Amazon APS. Unresolved global member loaders are keyed by their stable global path; resolved local objects remain conservative and need loader evidence (`define` with `require`/`requirejs`, or `define` with `loadModules` and multiple named factories). Dependency arrays are authoritative; `require`/`exports`/`module` pseudo-dependencies are mapped to their actual factory parameters before scope-aware export collection, so parameter renaming does not lose exports and shadowed nested bindings do not invent edges. DOM registries such as `customElements.define(...)` do not match because they lack the required dependency/factory module shape. Named exports and static `module.exports` writes are carried into `analysis/bundles.json`, provenance-graph nodes, module-file headers, and the generated `src/_modules/README.md` navigation index. Cross-bundle graph resolution also keeps embedded direct object module tables in their private namespace: a direct table wholly inside the source module is excluded as a candidate for that source module's outer-loader dependency, while nested JSONP chunk registrations remain eligible.

Safe deobfuscation resolves ambiguous JavaScript as browser Script vs ES Module from syntax/semantic validation before rewriting, then pins that resolved source mode across all iterations; CommonJS is only a fallback for genuinely CJS-only syntax. This avoids rejecting valid classic-script patterns such as duplicate top-level function declarations merely because they are invalid under module strictness. Classic scripts containing `with` fail closed before semantic rewriting or classic string-decoder recovery because identifier resolution inside `with` is environment-dependent; the pipeline preserves exact captured bytes instead of routing around that boundary with textual heuristics. The `js-safe-deobfuscate/v4` report has an explicit tagged analysis: validated sources carry syntax and alias inventories plus fixed-point, iteration-limit or cycle completion; opaque browser-legacy preservation carries only its reason. Downstream forwarding and WASM proof passes use the core-selected parser mode rather than re-infer it from normalized text. All bounded rewrite stages share one validated iteration driver, including validation of the final changed candidate at the iteration cap. The `js-static-string-recovery/v13` report includes explicit per-stage rejection, convergence, iteration limit, or cycle status; cyclic decoder attempts publish no rewrite counts or changed bytes. Base91 decoder rows distinguish stable first formals, confined rest index zero and conditional affine rest-slot evidence, and distinguish assigned lookup digits from conditional with-receiver aliases, and direct guarded final-byte emission from conditional flattened final-byte control flow. Lookup input evidence distinguishes for-of elements, zero-based indexed characters and conditional receiver aliases; indexed bounds must describe the same input's length. Transform input origin distinguishes a direct first formal from conditional argument flow. Its separate argument evidence checks rest-slot confinement, including nonzero scratch writes and explicitly conditional affine scratch-key hypotheses. Kernel-order evidence requires the complete lookup, guard, pair, drain and reset schedule, and distinguishes resolved argument sinks from conditional with-intercepted sinks. Initialization evidence records the expected pending, accumulator, bit count and empty output values, distinguishing pre-loop witnesses from conditional dispatcher cases. The two decoder stages share one resolved source mode, and per-pass transformation maps account for every published replacement, including fresh own-property reads and decoder table initialization rewrites.

The string-recovery path likewise reads and writes explicit UTF-8 bytes rather than newline-normalizing text I/O, so unchanged CRLF captures remain byte-identical and hash/provenance validation stays exact. Classic javascript-obfuscator table, Base64/RC4, alias and rotation recovery and flattened rotated-Base91 recovery are owned by the Rust `static-string-recover` proof engine. Base91 uses a conditional local decoder model rather than an exception to safe deobfuscation: its alphabet candidate comes from the actual identified lookup receiver rather than an arbitrary literal in the transform, and its structural kernel/alias/affine analysis shares a latched work budget. In particular, the generic deobfuscator still rejects dynamic `with`, while the Base91 stage may analyze such a file only to identify a conditional decoder scaffold and rewrites a call only when Oxc resolves that exact decoder symbol without crossing a `with` scope. The old Python text/table/concat pass is gone; immutable string-table exposure and literal concatenation use the existing Oxc-backed Rust pass. `deobfuscate-safe source` owns the single-source proof/report contract, while `deobfuscate-safe project` owns mode-sensitive capture-project grouping, exact/readable materialization, and the `STRING_RECOVERY`/`DEOBFUSCATION` artifacts in Rust.

To refresh *only* the presentation-layer ESM names in an already materialized capture, run `deobfuscate-safe project-names path/to/project`. It reads the existing source index, deobfuscation manifest, and resolved JavaScript references, then links explicit captured export identities to the importing local bindings under `src/_readable/`. It does not fetch resources, rerun proof-oriented deobfuscation, change `src/_deobfuscated/`, or rewrite public ESM export keys. It also generates a navigable `src/ESM_SYMBOLS.md` index linking source-backed names, public export keys, and captured importing modules. Repeating it is idempotent; the underlying readable files must already contain the source-backed names produced by the local naming/formatter pass.

`capture-project` owns recursive VM scanning in Rust and prefers a proven safe-deobfuscated view for captured units while retaining the captured file as provenance. Core scanning, static string recovery, safe deobfuscation, formatting, hashing, deduplication, and artifact emission run in-process; semantic switch/table IR lifting runs through shared Rust stages. Static `Function(...)` payloads become bounded recursive code units: each exact recovered child is passed through the same Rust string-recovery + deob stack, hash/provenance validated, and scanned from the furthest proven-safe result. Base91 recovery is gated by an Oxc string literal containing exactly 91 unique symbols, proves the bounded returning rotation loop and resolves decoder/provider/transform links by Oxc symbol identity. Decoder call rewriting remains conditional on recognized transform semantics and ordinary array intrinsics/prototype reads; the report records those assumptions. Private literal tables with nonescaping computed reads support exact initialized own-index arguments without treating unknown keys as values. The recognizer and accepts affine/CFF-hidden decoder constants only when their semantic positions uniquely determine the backing-array state. Rewrites are limited to ASCII-safe decoded strings and statically resolved decoder calls; references whose lookup may be intercepted by dynamic `with` are left untouched. Proven immutable literal-table reads and literal concatenations then use the shared Oxc string-exposure pass, which is itself `with`-aware. Recovery is bounded to a fixed point so one proven rewrite can expose later safe work without creating an unbounded deobfuscation loop. On the flattened-Base91 VM regression this stricter Rust path proves 408 top-level `olQJbc` calls (656 Base91 calls total) and still recovers the 74-handler opcode registry plus both confirmed function-table dispatchers, without the Python implementation's blanket dynamic-scope table substitutions. Supported direct-switch and linked function-table VMs use the shared `vm-ir switch` and `vm-ir table` standalone commands, respectively. Table IR v1 derives context property observations and member substitutions from the full source AST and exact lexical bindings, including stable initialized copy aliases. It excludes deferred nested callable bodies, preserves expression-bodied arrow returns, and only labels a linked byte stream when its reference identity agrees across scopes. The resulting role labels and handler pseudocode remain analyst heuristics rather than runtime-effect proofs. The scanner also reports `lazy_registry_indirect_calls` separately from confirmed `table_vms`: these candidates combine an exact allocation-origin handler registry, a recognized lazy registry-accessor result, and an indirect invocation reachable on a CFG path without intervening writes. They intentionally do not prove the accessor returned an installed handler, the path is feasible, or a particular call executed. Each edge retains the registry identity, source spans, local binding, and exact-key/definite-result flags, leaving real dispatcher proof and devirtualization for stronger evidence. Large unlinked handler tables remain explicit VM candidates only when they are handler-dense (at least 75% function entries) and also have runtime-indexed calls from a loop; exact spans already proven to be Webpack module tables are excluded from candidate scoring. Base VM scanning is exact-content cached when no generated-code dumps are present, while generated-code-bearing units keep independent dump provenance. Generated child recovery is separately exact-content cached by raw child SHA: duplicate children still receive distinct occurrence paths/recovery rows/graph edges, but string recovery, safe deobfuscation and readable formatting execute once per exact body. Classic captured-table reversal recognizes confined source-local allocations initialized from a proved provider and ordinary Array.from/Array.prototype.reverse/join chains on strings. Its code-point reversal is conditional on standard String iteration and Array intrinsics, and explicit source writes to those intrinsic roots reject the reversal certificate. Closed private callable copy graphs distinguish an early function capture from an actual early invocation; unproved exposures retain the earliest-read bound. Classic recovery reports record the ordinary-intrinsic assumptions. Rust classic-decoder recovery remains an independent proof stage: if the generic safe stage rejects a source, it emits an exact identity result with zero rewrites; Base91 can still proceed only under its own narrower proof and never relaxes the global deobfuscator's safety boundary. Every derived output is hash/provenance checked. Unconfirmed numeric direct-switch maps remain visible in scanner JSON, but weak VM-candidate promotion requires evidence score >=3 rather than treating every numeric switch as suspicious; this excludes codec enum/bitstream tables such as H.264 aspect-ratio parsing without changing confirmed VM thresholds.

## WebAssembly recovery

WASM is treated as another exact binary source, not as an opaque attachment. Captured and statically recoverable inline modules are content-addressed while preserving every origin; readable WAT and deeper analysis are derived artifacts. The current machine contracts are `wasm-redox/deep-v15`, `jsvm-wasm-import-semantics/v9`, and `wasm-js-boundary-correlation/v7`. Cross-language WASM/JavaScript boundary correlation is Rust-owned and runs the JavaScript semantic analyzer plus bounded fresh-state WASM evaluator in-process; the supported capture pipeline no longer shells out to a Python correlator.

`static-byte-artifacts` is the shared proof-gated byte-producer layer. Static carriers cover direct Base64 literals, standard Base64 data URLs, and bounded JSON-serialized literal data; every candidate is accepted only after full core-WebAssembly validation. Split/generated modules are recovered from semantic operations rather than protector or site identities: exact local `Uint8Array` allocation, unshadowed Base64 decoding, bounded local byte-copy loops, and exact WebAssembly sinks. Symbol resolution crossing dynamic `with`, escaping copy helpers or buffers, unknown local calls, ambiguous writes, out-of-bounds copies, and magic-prefixed but invalid modules all reject the proof. Unary IIFEs and function-valued literal dispatch containers are traversed only as structural containers around the same proof. Byte production and sink reachability are deliberately separate proof layers: materialization can preserve exact embedded modules even when the surrounding loader is not understood, while exact module identity is claimed only at independently proven sinks. `wasm-materialize` now owns capture provenance and calls both the shared static-byte producer and the `wasm-redox` library in-process instead of maintaining subprocess glue or a second Base64 extractor. Proven assembled bytes feed exact-module identity as `assembled_exact_bytes`; vendor names and corpus URLs are not transform inputs.

The JavaScript/WASM boundary is fail-closed. The correlation layer can prove exact recovered module bytes, exact import-object binding, instance/export/module-memory identity, selected typed-array copy semantics, destination alignment, and whether intervening linear-memory effects can touch the copied interval. Concrete input-word interpretation is emitted only when both byte integrity and alignment are independently proven; ambiguous host effects or unconstrained memory writes remain barriers.

Deep semantic returns and runtime boundaries carry raw structured expression IR alongside a separately derived normalized IR. Runtime-boundary discovery records exact direct SSA dependencies, but typed IR is the sole semantic expression constructor; readable strings are rendered from that IR rather than reinterpreting Waffle SSA through a parallel expression traversal. Runtime-reference leaves are keyed by exact Waffle SSA value identity, and raw + normalized leaf sets must both exactly equal the separately recorded direct runtime-dependency edges; SSA references must resolve to same-report definitions in both forms. Normalization never mutates raw provenance: it folds only closed pure i32 subtrees and applies neutral identities that preserve the nonconstant subtree, while definitions targeted by `ssa_value` references are never eliminated. Boundary correlation preserves both forms: proven copied-input loads become `source_word` leaves, while other runtime leaves retain their identity plus any transitively proven source-word provenance. Human-readable `$runtimeN`/`source_u32(...)` projections are rendered directly from the validated structured IR; the canonical display uses normalized IR while the raw-IR projection remains separately inspectable. No runtime-token regex participates in either proof or presentation.

`fresh-eval` is a bounded proof helper for closed internal `i32` computations. It can execute a sequence of internal calls in one fresh interpreter state, feed earlier proven results into later calls, and report the relevant memory accesses. Imported calls, unsupported mutable host state, ambiguous control flow, and exhausted fuel fail closed. Public synthetic fixtures exercise the complete proof boundary; private real-world corpus material is validation data rather than hard-coded names, addresses, or exceptions.

## Useful inspection commands

After a JSON scan:

```sh
cargo run --locked -p jsvm-lift --bin debug-utils -- width-consensus work/scans/taobao.jsonl
cargo run --locked -p jsvm-lift --bin debug-utils -- dump-linked-bytecode work/scans/taobao.jsonl
```

The bytecode dumper preserves unresolved constant-decoder calls symbolically rather than inventing values.

### Extract framed generated-function bodies

Some interpreters store JavaScript handler bodies inside a binary stream instead of ordinary source-level function tables. After identifying the install-record layout from the interpreter, use:

~~~sh
debug-utils extract-framed-handlers input.js --literal-start 1234 --layout layout.json --output-dir recovered-handlers
debug-utils inspect-generated-contexts input.js --output context-linkage.json
debug-utils extract-framed-handlers input.js --literal-start 1234 --installer-bind-start 5678 --output-dir recovered-from-source
debug-utils inspect-handler-reader-paths input.js --bind-start 1234 --context-argument 0 --output reader-paths.json handler1.js handler2.js
~~~

Omit `--literal-start` for raw binary input; otherwise the offset is the exact byte start (opening quote) of a JavaScript string literal, decoded with browser-style forgiving Base64. For example, a hypothetical format with a one-byte install opcode, one-byte key and two-byte little-endian body length uses:

~~~json
{
  "start": 0,
  "header_bytes": 4,
  "opcode": {"offset": 0, "width": 1, "order": "big"},
  "install_opcode": 7,
  "key": {"offset": 1, "width": 1, "order": "big"},
  "length": {"offset": 2, "width": 2, "order": "little"},
  "encoding": "utf8"
}
~~~

Integer fields may occupy one to eight nonoverlapping header bytes with independent byte order. The length counts body bytes, and `encoding` selects `latin1` or `utf8`. The reader follows only consecutive matching records starting at the specified offset. It stops at another opcode, end of payload, truncation, or the record limit; it does not guess instruction lengths or search for a new synchronization point. The output directory must be new.

Alternatively select a source-derived installer by its exact bind-site byte offset, with an optional publication-site offset for ambiguity. The literal offset remains an explicit payload-selection hypothesis. The derived layout and complete certificate are recorded from the same source snapshot as the decoded payload.

The `js-framed-handlers/v3` manifest binds the carrier SHA-256, literal span (if applicable), decoded payload hash, selected layout and its provenance, stop reason, and every record's exact byte range and body hash. Identical bodies are stored once under `bodies/<sha256>/`, while repeated keys and occurrences remain distinct. Raw bytes are authoritative; malformed bodies remain raw. Valid zero-parameter function bodies receive isolated wrappers, hash-bound safe deobfuscation reports and separate readable views. Optional `--context-argument 0` supplies an explicit argument-origin hypothesis: each recovered wrapper receives a source-hash-bound `context.json` report with exact member, call, argument and indexed-access spans. Stable initialized context aliases are followed; implicit arguments mutation, object escape and dynamic lookup make the origin unavailable. The report assumes the specified argument is supplied and describes syntactic operations, not execution frequency or runtime slot values. The isolated context report (`js-handler-context/v2`) additionally records callable source origins through initialized lexical aliases, publication into context-derived member paths, and indirect calls through captured context-member values. Each path retains the exact argument read, member-access and key spans (including dynamic keys); a loaded member value is a source snapshot, not evidence that the slot is unchanged. Deferred function bodies have separate explicit lexical binding captures and context accesses, with call/store owner spans; they never inflate immediate operation counts. These observations link possible closure producers and consumer load sites, not actual runtime closure instances or reaching memory. The separate `js-generated-context-linkage/v8` report links one-body-argument Function construction and bind sites to stable lexical allocation origins, with exact computed property assignment keys, constant RHS values and callable coordinates. Its assumptions (ordinary Function and bind semantics) are explicit; direct assignment sites do not certify reaching heap contents, execution or payload linkage. Stable initialized value-binding chains additionally associate uniquely assigned context slots with the certified stream-memory cell. The reader path report conditionally identifies ordinary memory intrinsics using that lexical identity: Array.prototype.slice preserves the cursor while returning a shallow range copy, subject to explicit ordinary-array, intrinsic, species and nonintercepted-access assumptions; argument evaluation is separate. Callable initializers additionally receive optional fixed-width operand-reader certificates: lexical memory identity, cursor cell, stream base, ordered byte reads and writes, byte permutation and signedness. The symbolic straight-line analysis assumes ordinary numeric data memory, disjoint cursor/stream addresses, byte-valued input and exact safe-integer address arithmetic; it does not execute recovered code or infer runtime instruction lengths. When an allocation has one shared reader stream origin, other acyclic callables receive optional ordered cursor/auxiliary memory-effect certificates, including zero-displacement helpers, byte-indexed transfers and guarded acyclic alternatives. Cursor events carry exact values, which may be entry-relative, absolute or derived from earlier memory reads. Stable initialized captured values have lexical binding provenance. Each alternative retains its guard events, ordered memory/property effects, completion and exit cursor. Only paths with contiguous recognized entry-relative reads, matching final displacement and no nonrelative cursor write supply forward-width evidence. Auxiliary values are opaque unless used in explicitly conditional safe-integer address arithmetic; the report preserves an ordered read-event/argument-based integer-expression DAG. Symbolic auxiliary addresses must be distinct from the distinguished cursor, and writes must not alias stream cells. Opaque arguments and read results can also carry object identity into ordered property reads and writes with exact named or evaluated primitive keys. These events assume ordinary nonintercepted properties and side-effect-free key conversion, with receivers distinct from the distinguished memory. A conditional framed-installer certificate derives header field order and widths, unsigned byte order, initial cursor candidate, dispatch table base, publication opcode, and Latin-1 body encoding from the same lexical origin and reader/effect proofs. A straight-line symbolic trace follows exact affine cursor/field dataflow through local aliases and resolved synchronous helper activations, checks the complete slice, source construction, context bind, installation store and following dispatch lookup, and records the source coordinates of initialization/publication sites. These are source-site hypotheses, not a reaching-state or delivered-payload proof. The batch reader-path report selects a bind site and bound argument, carries exact candidate reader provenance, and computes nonnegative direct-call costs over normal CFG paths. Multiple assignments to a slot are ambiguous; unresolved assignment keys are reported. Positive-cost cycles on a path to return have an unbounded structural CFG maximum; zero-cost cycles do not inflate it. A counted-loop refinement proves private lexical induction cells, stable initialized literal or reader-derived bounds, including composed exact-integer expressions with bitwise field packing, monotone exact integer updates and single-entry/single-exit CFG regions. It summarizes each normal iteration and multiplies cost ranges without unrolling, retaining the structural bounds and source-grounded recurrence evidence. Composed limits have a source-span-keyed expression proof DAG with safe-integer intervals and JS ToInt32/ToUint32 known-bit domains; shared aliases are represented once, and overflow, unknown coercions and noninteger arithmetic do not produce a numeric loop certificate. Interprocedural callback-reader certificates propagate proven fixed-reader identities through simple formals, stable local aliases, lexical direct calls and immediately invoked functions, checking every callback reference and refusing escapes, dynamic scope, recursion and unsupported invocation forms. Ordinary Array.from mapping of literal arrays or fixed-length plain array-like objects is an explicit conditional intrinsic edge. Activation-specialized proof DAGs reuse the same integer-expression, counted-region and normal-CFG machinery with interval-valued event costs. The v6 path report retains fixed operand-only costs and separately bounds the sum of recognized forward displacements, including ranged forward effects and bounded callback-reader calls. Recognized ordered effects with no forward-width proof remain classified but do not contribute a width. It does not claim net cursor movement or a dispatch role. Unclassified, indirect and implicit effects remain separate, and structural branch feasibility is not inferred. These are analyst artifacts: neither the supplied layout nor an isolated wrapper proof establishes VM execution, installed-handler identity, or a runnable replacement for the original interpreter.


## Ground-truth families

Current families include:

- Alibaba Fireye (real capture);
- Alibaba ET bytecode-VM build (real capture);
- sibling ET direct-CFF build as a real-world negative;
- js-virtualizer;
- heavily js-confuser-obfuscated js-virtualizer;
- js-vm-obfuscator;
- ssukka `--vm`;
- aggressive non-VM js-confuser CFF negative.

See the Notion page **JavaScript VM obfuscation & static devirtualization — current** and its implementation-log child for detailed findings and pinned third-party revisions.

### Link extracted handlers to their original lexical helpers

The generated source tree can also include real lexical helper implementations from
the full original JavaScript, without Chromium:

~~~sh
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- source-tree \
  path/to/extracted-handlers work/readable-handlers \
  --context-source path/to/original.pretty.js \
  --max-iterations 12 --format-output
~~~

The generated lexical-context/ directory contains the original enclosing
program and transformed helper source, with links from each handler to the
helper definitions it actually references. Lookup begins with unresolved
identifiers in the extracted handler and follows *exact original lexical
symbols* through dependencies. Shadowed parameters are not confused with
external helper calls, and ambiguous names are not guessed.

Helper files are navigation views, not independently runnable modules.
The original enclosing source remains available because captured variables,
later reassignments, and top-level side effects can change their behavior.

The shared first-observable operand proof also separates guaranteed
comma prefixes in expression statements. For example,
`((setup(), object).field = value)` becomes
`(setup()); ((object).field = value);`. Each prefix still performs GetValue
before the same property reference is created. The original assignment RHS,
computed key, receiver and anonymous-function name inference remain in
their evaluation positions. The proof also handles call and member reads,
inert preceding operands, and selected literal branches. It emits directly
in an existing statement list, or retains single-body grammar with a block.
The residual expression supplies the original script/eval completion;
ambiguous comment boundaries and effects behind observable evaluation
remain untouched. The `expression_prefix_lowering` counter records these
semantic rewrites, distinct from whitespace-only navigation views.

Variable declaration initializers use the same prefix proof, including
multi-declarator lists. Extracted effects occur before the corresponding
initializer, with all original lexical bindings instantiated in the same
scope and TDZ/name-inference semantics preserved. This pass only runs
where backward completion demand proves the original declaration's Empty
completion is unobservable. Simple var initializers additionally require a certified
declarative target reference, since their lookup precedes RHS evaluation.
It never rewrites for-header or resource
declarations. The counter is `declaration_prefix_lowering`.

Nested property assignments use a separate
`member_target_comma_reassociation` pass: `((prepare(), object).field = rhs)`
becomes `(prepare(), (object).field = rhs)` **within the same expression**,
without introducing statements or new bindings. This also works when an
enclosing assignment target is unresolved/global and its reference cannot
safely be evaluated later. Computed/private keys, compound operators,
setters, assignment expression values, direct eval, branch guards and
script/eval completion remain at their original evaluation points.
Member *reads/call callees* are not reassociated because their receiver
identity can differ. Ambiguous comments around the rewritten object
sequence are not moved. This semantic pass can expose initialization
effects within heavily nested RHS expressions, including Knitsail's
`Hm` initializer, without hoisting across the enclosing target lookup.

The shared `if_guard_sequence_lowering` proof extracts comma prefixes
from a sibling if guard's first potentially observable evaluation edge.
For example, `if (((prepare(), object).length < bound)) {...}` evaluates
`(prepare());` before the same comparison using `(object).length`. It also
handles reference-sensitive callees, unary and optional-chain operands,
computed keys in fresh object literals, and later array elements or template
substitutions preceded only by inert evaluations. Reference and anonymous
definition name inference barriers are retained where needed. It never
moves effects across an observable reference, iterator operation, coercion,
or conditionally evaluated branch, and preserves AST comment ownership.
The same operand proof serves return, throw and concise arrow recovery;
none of these transformations introduces temporary bindings. The original
if branches, lexical context and normal/jump completion are preserved.

The new if_binary_rhs_effect_lifting pass recovers comma effects on the
**right** side of nested binary comparisons, where hoisting without
capturing earlier values would reorder property getters and coercions.
It captures each earlier operand through GetValue (without ToPrimitive) in
fresh block-scoped const bindings, then evaluates the comma-prefix effects
before the original comparison. Conditional/logical branches are not lifted.
A direct eval or Annex-B function declaration inside the affected if tree
blocks the rewrite because the introduced scope might be observable.
The names are unique across the complete source, and the existing inert
comma optimizer now preserves commas that suppress anonymous function,
arrow, class, and conditional-branch name inference.
All emitted source remains a separate analyst-only view; original captured
bytes and precise source-backed extracts are retained separately.

The `assignment_conditional_lowering` pass restores ordinary `if/else`
control flow from a discarded assignment statement whose right-hand side
is a nested conditional expression. The assignment target must be a
statically resolved lexical identifier without an intervening dynamic
`with` scope; member/computed targets and unresolved names are not moved.
Every selected leaf is assigned once, and all condition effects and
throwing fallbacks (including a numeric call such as `2()`) remain under
their original guards. Anonymous function, class and arrow leaves are
left intact because splitting them could introduce assignment-inferred
names. Non-sibling placements, script/eval completion and comments at
changed syntax boundaries also stay unchanged. Source-backed helper
recovery never edits the captured executable itself.

A separate `lexical-context/annotated-handlers/` tree puts confirmed helper
context **at the first direct call** in each recovered handler. For a short
original, stable, single-return function it quotes that exact return expression
next to the call; for longer helpers it links directly to the original
definition. When a recovered direct call has statically proven literal
arguments, its annotation additionally links to the already generated,
argument-specialized helper body. This applies at **every matching callsite**,
not only the first use of a helper. Helpers whose bindings are subsequently reassigned explicitly
identify the linked code as the *initial definition*, not necessarily the
function called at runtime. Semantic symbol resolution prevents annotations
on local/shadowed parameters or unrecognized call targets. These inline
comments are presentation-only and do not modify the proof-checked handler.
The `lexical-context/context.json` manifest records annotated files and call
counts.

For small, source-backed helpers, `lexical-context/expanded-handlers/` goes
further: it places the **original return expression directly into the
recovered code**, substituting formal parameters by Oxc binding identity.
The expansion requires a stable original helper, side-effect-free and
non-reassigned arguments, and no conflicting lexical captures, dynamic scope
or call-frame-dependent syntax. For shorthand object properties, the original
key is retained (for example, `{J}` becomes `{J: P}`, never `{P}`). The
special `__proto__` shorthand uses a computed key instead of invoking the
object-literal prototype setter. Free-name
collisions are checked in each callsite's actual Oxc lexical scope, so an
unrelated nested binding does not suppress otherwise valid expansion. Calls
without those proofs stay untouched.
This is an analyst projection only; the executable/proof-checked source
tree is always kept separate.

For helpers with at least eight structurally nested calls, the optional
`lexical-context/call-spines/` Markdown views identify the deepest AST call
chain, its original helper line/byte offsets, and which enclosing argument
contains each nested call. Independently, `lexical-context/expression-layouts/`
contains alternate JS source views for either deep calls **or** long
single-line assignments, sequences, comparisons, short-circuits or conditional
operands, even without a deeply nested call. These views insert only
whitespace at AST-confirmed boundaries.

For helpers with long *nested assignment* expressions, the independent
`lexical-context/assignment-outlines/` Markdown index lists the actual
assignment targets and operators, **exact assigned RHS expressions** when
short (with AST-kind/byte-length summaries for complex RHS), source-byte
locations, lexical containment inside other assignment expressions, and nearest short-circuit
or ternary guard ancestry. It keeps assignments in nested callback bodies
separate from the enclosing initializer. This is a source-backed structural
map, not an execution trace or a claim that assignments can safely be hoisted:
outer assignment targets (including free/global names such as `Hm`) are
resolved before their RHS, computed property references can be effectful,
and branch-guarded writes may not run. Original helper and captured
executable remain unchanged.
The view never hoists effects or changes binding, receiver or evaluation
order. Its syntax must parse and regenerate the exact same canonical
JavaScript; if not, the alternate view is refused. This makes
enormous registration expressions navigable without inventing an equivalent
sequence of statements. The list describes **syntax nesting**, not execution
order: short-circuit guards, argument evaluation, computed keys, callback
boundaries and JavaScript receiver identity remain governed by the linked
helper source. Captured source and executable files remain unchanged; the
layout is not suitable where Function#toString or exact source bytes matter.

The `lexical-context/binding-writes/` index adds **original lexical binding
mutation provenance** for every linked symbol that receives a resolved write.
Each report links the original declaration, exact write and operation byte
spans, assignment/update operator, and nearest enclosing function. All
lookups use Oxc symbol identity: shadowed names do not become writes to the
outer binding. Reports include writes inside deferred closures but identify
those function boundaries. Declaration initializers live in the linked
initial-definition helper, not in this reference-write table. Unknown
execution order, direct eval, dynamic scope, and external code must not be
mistaken for a proven reaching definition; the maps are navigation evidence,
not constant-propagation permission. Structured `write_sites` are also
recorded in the source-tree `context.json` helper rows, without changing the
original source, recovered helper code, or captured executable.

For mutable computed-property aliases, the `lexical-context/explained/`
views retain executable property expressions and annotate them with their
**actual** lexical string assignments and conditional overrides. For example,
`target[key /* property alias: "push"; H when (H.length < 2) truthy */]`
shows why blindly replacing `key` with `.push` would be incorrect. The
analysis resolves writes and uses by the same Oxc symbol ID (including nested
closures), so an unrelated shadowed `key` is never joined by spelling. The
`lexical-context/context.json` v2 manifest exposes each original literal,
dynamic write, condition and annotated read count for tools. These are
**alternate browsing views**; the ordinary transformed JS and original
context remain byte-for-byte unchanged, including any source-sensitive
`Function.prototype.toString` behavior.

When original function-capture headers include the unformatted source SHA-256
and exact byte spans, pass `--origin-source path/to/raw-original.js` alongside
`--context-source` to produce `lexical-context/handler-origins/` annotated
views **directly in the individual recovered handlers**. The tool verifies
the raw original hash, exact function span and enclosing lexical symbol,
then annotates a property only if the readable handler still has an unresolved
reference to that same proven external binding. This avoids confusing a
shadowed parameter with the original `push`/`length` alias. A pretty-printed
version of the original is useful for browsing but must not be used as the
span provenance source. `context.json` records the original declaration
spans, assignment alternatives, and linked handler paths.

An opt-in **whole-program lexical reconstruction** can prove additional
statement boundaries which are invisible in detached helper expressions.
Supply `--context-source original.js --context-full-iterations 48` to
`deobfuscate-safe source-tree`. The whole original lexical source is passed
through the existing safe-deobfuscation engine to a checked fixed point
and *then* its functions are re-extracted under their original lexical
symbol identities. The alternate `lexical-context/whole-program/` contains
`readable.js`, a transformation/source-hash report, and a helper index
with extracted source. The whole-program helper index distinguishes original lexical helpers
from derived internal bindings using parsed declaration identities from
the preserved original source, never generated-name prefixes. Derived
bindings remain navigable because transformed code may depend on them, but
they are not counted as recovered original helpers. The v4 helpers.json
report records binding_origin per entry and separates original_helper_count,
derived_internal_binding_count and total_definition_count. The whole-context
summary exposes the same distinction through helper_count (original only),
derived_internal_binding_count and total_definition_count.

The iteration argument is a **cap**, not a requested
rewrite count: if a validated fixed point is not reached below it, the
command fails rather than claiming completion. This additional work is
opt-in so ordinary source-tree capture runs do not needlessly process the
whole enclosing program again. Function#toString-sensitive formatting
and byte offsets belong to the alternate *analyst* view only; the
`lexical-context/original.js` and captured executable files remain exact.
A detached helper can fail to prove an enclosing identifier binding,
so it may retain an opaque assignment sequence that the context-aware
view safely reconstructs. The full-context **derived helper files** then
go through the same single-trip loop reflow and post-reflow control-flow
polishing as ordinary helper views. Long derived expressions also get the
same AST-verified, whitespace-only `expression-layouts/`, nested assignment
`assignment-outlines/`, and deep-call `call-spines/` as original lexical
helpers. These links are included in the whole-program helper index. The
layouts insert whitespace only, retaining identical AST code generation;
the assignment outlines describe containment, **not execution order**.
Both original and whole-program lexical helpers now also offer
`evaluation-phases/` static phase plans for long nested assignments.
These show target-reference formation, GetValue, RHS evaluation and PutValue
within each possible branch path. Mutually exclusive branches are marked;
any step may throw. The phase planner additionally expands ordinary calls,
array initializers and object initializers: it evaluates the callee (and
member getter) before call arguments, retains method receivers through
parentheses but not comma-value expressions, evaluates arguments and iterable
spreads left-to-right, and distinguishes computed object keys (ToPropertyKey
*before* the value), object spread property copying, array holes and deferred
function/getter bodies. Spread iteration and CopyDataProperties are explicit
atomic phases because their internal iterator/getter/Proxy effects are
dynamic. General constructor expressions now evaluate the constructor
reference and GetValue first, then each argument/spread left-to-right, then
IsConstructor (which may reject the value after argument side effects), and
finally Construct (whose Proxy traps, allocation, prototype handling, body
and returned-object override are dynamic). Unlike method calls, new does
not forward a member receiver as this. Destructuring, optional chains and
other unmodeled subtrees remain opaque; direct eval's lexical semantics
are not rewritten.
Computed assignment-target key coercion remains deferred until GetValue or
PutValue, so simple assignment may evaluate its RHS *before* ToPropertyKey,
while compound or logical assignment can convert the same key **twice**.
Numeric, BigInt, boolean, string and null literals are labeled as effect-free
values rather than unknown effects; RegExp literals are fresh object creations.
Unary void evaluates its operand (which may read getters, call functions,
write data or throw) before discarding the result. Coercing unary operators
and reference-sensitive typeof/delete retain opaque behavior until their
individual steps can be modeled. These remain plans for possible evaluation
order and analyst navigation, not runtime traces or executable rewrites.

The **executable safe deobfuscator**, independently of those analyst views,
also removes directly invoked synchronous empty function/arrow literals.
A call whose callee is such a literal, with no body effects or parameter
initialization effects, is replaced by the original nonspread argument
expressions evaluated once in order, followed by void 0. The no-argument
case becomes void 0 directly. Spreads, destructuring/default parameters,
async functions, generators and nonempty bodies remain calls: rewriting
their invocation can change observable iteration, binding or return
semantics. This AST-backed semantic transformation is reported as
empty_iife_eliminated; it applies to actual recovered JavaScript, not
merely to a formatted helper view.
Each view records its source hash and generated artifact hash in the
whole-program `helpers.json` v4 report, without modifying the polished
helper or its source-backed extract. Every exact source-backed helper extract
is kept separately in \`whole-program/source-helpers/\`, with a per-helper
\`helpers.json\` report recording both source hashes, which polishing
passes ran, and any remaining reflow errors. Thus the improved lexical
statement boundaries and the previously proven loop/return recovery are
combined, without losing their traceable source or changing captured code.

For source-level direct-call and constructor forwarding, add
`--caller-view-entry <member-property>` (for instance, a site's exposed API
method name). The output `lexical-context/caller-views/` traces Oxc-resolved
function-to-function calls and explains which final callee parameters still
originate at entrypoint parameters, preserving unknown/dynamic arguments.
This gives an actual caller-oriented view of obfuscated helper plumbing
without making an executable replacement from incomplete lexical fragments.
The same forwarding information is available in `context.json` as
`caller_views`. When the source-tree command specifies
`--caller-view-entry`, it also materializes readable, original-callsite
specialized helper implementations at
`lexical-context/caller-views/specializations/`, including the variants
reached beyond four direct calls. These use the **same shared implementation**
as the standalone `caller-views --specialize` mode; unlike the separately
preserved captured-handler specializations, they are joined by original
function spans and carry original lexical callsites in `context.json` under
`graph_specializations`. This runs only when a caller entrypoint is requested.
The analysis resolves stable function and argument aliases
through direct lexical assignments such as `const local = original`, and also
accepts `let`/`var` aliases when they have no subsequent resolved writes and
the program does not use direct `eval` or `with`. It does not infer dynamic
property dispatch, runtime reassignment, or computed argument values.

To inspect a standalone source file without reconstructing the full handler
tree, use the focused caller-view command:

~~~sh
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- caller-views   path/to/already-formatted-original.js work/caller-views --entry-member someMethod
~~~

The output includes linked Markdown source excerpts and a machine-readable
`caller-views.json` with function spans, exact callsite locations, and
parameter-origin chains. Every entry also exposes all statically reachable
`reachable_edges` in a finite call graph: each distinct callsite is recorded
once, including recursive cycles and edges beyond the short path listing.
`reachable_functions` additionally propagates entry-parameter origins
through arbitrary call depth using a finite fixed-point calculation, retaining
multiple possible source parameters and unknown/non-entry values rather than
guessing a single caller. The analysis distinguishes positional arguments
from spreads, and does not falsely treat default/destructured parameters as
unchanged forwarding. This is a static may-flow analysis, not evidence that
all syntactic paths execute. The browsable path examples intentionally stop
after four call edges to avoid exponential path enumeration; the complete
graph and parameter origins do not.
On individual resolved paths, the caller report can also recognize a
**fresh constructor receiver** passed as an actual this-expression argument.
For example, when an exported function invokes a stable function with new
and that constructor immediately passes its own this to a helper, the helper's
parameter is tagged with the constructor's original callsite byte span.
The label follows exact unchanged parameter forwarding, but never treats a
supplied object or an ordinary function call as a newly allocated receiver.
This proves the receiver's allocation along that path, **not** the absence
of effectful inherited setters or proxies in its prototype chain, and does
not imply all runtime invocations follow that path. The complete may-flow
table retains unknown/non-entry possibilities from other callsites.

The entry member is optional; no provider-specific code or entrypoint name
is baked in.

To turn resolved constant selectors into **actual simplified helper bodies**,
use the same standalone command with `--specialize`:

~~~sh
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- caller-views \
  path/to/original.js work/caller-views --entry-member someMethod --specialize
~~~

When the source has many unrelated helper families, repeat `--only-helper NAME`
to retain only source-resolved entrypoint paths and specialized implementations
for the chosen helpers, without materializing hundreds of other variants.
This filter changes only the analyst output selection; the same lexical symbol,
callsite and exact-argument proofs still determine every variant. An example
using more than one helper:

~~~sh
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- caller-views \
  path/to/original.js work/focused-helpers --specialize \
  --only-helper da --only-helper eU
~~~

Exception-sensitive state dispatchers retain their original try/catch
and preserve catch-visible state assignments and case execution order.
Exact lexical-state reachability
includes catch-resume assignments as additional roots, so unreachable
case comparisons can be removed without erasing recovery paths or moving
potentially throwing operations across the handler. Numeric-state proofs
require actual JavaScript Number assignments, not implicit ToNumber
coercion of string, boolean, or null values. Equality-label and
catch-selector proofs distinguish `===` from `==`: loose comparisons
may coerce strings and booleans, but strict comparisons must not.
Unsupported nonnumeric states leave the original dispatcher intact.
The reachability
proof also recognizes a single nonthrowing numeric-state return guard
*after* the dispatcher in the same try block as an exceptional-graph
terminal. Its actual source remains at the original position after the
normal state case; catch handlers and the one-iteration boundary are
untouched. Effectful return expressions, duplicate case labels and
unmodelled trailing statements block this extension. The normal-state CFG
also composes a modeled state-selection statement followed by any
number of ordered, pure numeric-state guards without else branches. Each
guard sees the state produced by earlier guards, and only branches that
establish its tested state receive its follow-up transition. A guard with no
possible normal-state match is skipped in the CFG even if its body is opaque;
the original guard remains in the source. Source statements,
exceptional roots, and original try/catch evaluation stay in place; this
allows later region recovery in the **complete** lexical program, not only
isolated helper projections. A backward per-case liveness proof can also
discard intermediate literal numeric-state writes that are overwritten on
every normal path before any read. This requires an unaliased, uncaptured
lexical state binding, a catch that provably exits or replaces the state on
all paths, and no read of the prior state in that catch. Catch-state reads,
implicit retries, mapped arguments, closures and still-live branch guards
keep the original writes. Original dynamic tests execute exactly once.
The identical proof is also rerun on already-structured multi-entry SCCs,
identified by an exact lexical state-comparison OR guarding the recovered
inner `for (;;)` dispatcher. This handles later dead writes whose original
compressed expressions were not yet separate statements, while leaving
ordinary single-entry CFG reductions and their transition evidence intact.

Adjacent two-arm numeric state selection followed immediately by a comparison
of that exact lexical state can be folded into the matching arm, without
duplicating or reevaluating the original (possibly effectful) branch test.
Both original inert numeric state assignments remain in execution order,
and the guarded body stays within its original function and try/catch.
Strict/loose primitive numeric equality, signed zero, lexical binding
identity, Annex B declaration scope and aliased/mapped state bindings are
checked independently. Later backward liveness can then remove state writes
whose only previous read was the folded guard.

Within that same exception-preserving CFG, an independently proven
single-entry successor on just one arm of a conditional state assignment can
be inlined behind an exact numeric-state guard. The other arms remain intact,
the absorbed successor's source is emitted only once, and any catch or
initializer entry to that successor prevents the merge. This applies to
general state graphs, including loops, without moving statements outside the
original try/catch or inventing additional state paths.

Multi-entry cyclic components can also be reconstructed when every entry and
normal transition is proven. Rather than picking an invalid single loop
header, the recovery groups the original cycle cases behind their combined
pure state guard and executes one original case per inner iteration, still
inside the original try. The inner loop exits through the final unmatched
else arm, so it does not reevaluate the entire set of state comparisons at
the loop header before doing so again in the case dispatch. It retains every state write, external/catch entry,
exception handler and early exit, and requires a constant-true outer loop
predicate and pure trailing completion. Unrelocatable break/continue targets
and Annex B function declarations block the merge. This lets a catch retry
enter the middle of the same cycle without cloning or losing its recovery
case; the remaining outer dispatcher handles states outside that cycle.

Observable script/eval loop completions use two independent proof paths.
Source-preserving exception-case pruning closes a finite numeric domain for
a private initialized lexical state cell over all direct dispatcher ladders
in the protected try/catch/finally regions, including catch binding and
loop-test writes. It retains original reachable case bodies, iterations,
fallback and abrupt-transfer targets, including their `UpdateEmpty` semantics.
Unknown writes in unreachable cases do not prevent pruning; unknown reachable
writes, aliased state and discarded Annex B declarations do. A stronger
structural rewrite can also use a common exact normal-exit certificate from
the reaching interpreter, restoring the original primitive completion after
the rewritten loop. The certificate excludes escaping break/continue.
Independently dead cell writes retain their original inert numeric RHS
when the statement's completion remains demanded.

When no common exact result is available, a single protected numeric
dispatcher whose skipped tests are proven pure and true for each selected
numeric label (both zero signs), and no per-iteration finalizer
can recover whole source regions without introducing a temporary result
binding. Proven straight-line chains become fallthrough switches with an
entry at every original case and an explicit undefined seed for each
case's completion. Cyclic components run in membership-tested do/while
loops, exiting through the pure loop test rather than a synthetic break
that would overwrite the last result. Original lexical bodies, catch
entry points and exception-visible writes are retained. Disposal and
control-transfer relocation hazards exclude affected cases.

State confinement distinguishes lexical containment from execution
ownership. Nonstatic class field initializers can read or mutate outer
cells later, just like nested callables; their computed names and static
initializers execute immediately. Shared binding facts track the deferred
initializer region and its exact referenced symbol. Deferred writes
invalidate the case-local transition/exception-root proof, while
deferred reads retain intermediate writes that a constructor could
observe. The joint finite-domain proof can still prune unreachable
cases when every reachable deferred writer has a modeled numeric
target; those writes are part of the same domain. Unrelated shadowed
bindings do not contribute to that domain. Name-based route extraction
does not infer outgoing edges from arms with ambiguous spellings;
such an arm may still be the final member of a proven chain.

The same execution-boundary facts protect straight-line bitwise
numeric algebra. Exact lexical lookup and private declarative storage
prove each cell independently: unrelated eval sites and arguments
references do not exclude an entire function, while eval-exposed cells,
mapped parameters, exported cells and ambient script globals remain
ineligible. Deferred writes can invalidate an operand's type before a
later coercion or call; read-only captures cannot change that type.
Semantic write references (including destructuring and iteration targets
inside immediate class execution) invalidate only affected cells.
Unrelated expression effects preserve private-cell facts. Successful
assignments and declaration initializers establish types in evaluation
order, including compound assignments' left-value snapshot, using exact
binding targets. Conditional, logical and sequence results preserve the
common normal-completion Number/Int32 guarantees. Arithmetic operands
require signed Int32; pure Number operands may enter the Boolean proof
only through an original bitwise conversion. A synthesized standalone
Number operand retains an explicit `| 0` conversion. Unknown object or
BigInt coercions, fractional/unsigned raw arithmetic, and observable
negative zero are not erased. These proofs also apply to private module
and script-block cells.

Numeric-state control-flow recovery also structures single-entry reducible
cycles with early exits from the middle of their bodies. The original
state-transition graph determines a common exit; every emitted path must
reach either that exit or the loop header, so the separate for/ternary
reducer leaves irreducible or multi-entry cycles unchanged. Early exits
render as ordinary break/continue
without losing the effects of intermediate states.

The tool recovers source-resolved direct calls, constructors, and eligible
Function.prototype.call forwarding through original lexical function bindings
throughout the reachable graph, not only calls in extracted handlers. For a
function.call(receiver, args...) edge, the receiver is linked separately from
the actual callee formal arguments, preserving their correct parameter indices.
Direct property writes/deletions overriding a function's call method, or dynamic
eval/with, prevent this exact call-method inference. Each callsite's
**primitive arguments and side-effect-free constant expressions** are matched
to the original function's formal parameter symbols. This includes immutable
lexical constants and their chained aliases, resolved by semantic symbol
identity (not spelling); pure JavaScript arithmetic, logical and conditional
expressions use the same value evaluator as the deobfuscator. It also **carries
those values through further helper calls whose arguments are unchanged,
lexically resolved caller parameters**. It also **evaluates pure expressions
of known caller parameters at each original callsite**, including arithmetic,
bitwise, comparison and conditional operators. Original AST symbol references
are matched to formal parameters before any substitution, so shadowed
identifiers do not become unrelated constants.
This works at arbitrary graph depth, including cycles, and preserves each
reachable constant tuple separately rather than combining unrelated caller
values into impossible variants. Recursive computed selectors use
constant-invariant widening after a representative recursion, rather than
enumerating unbounded values from expressions such as f(x + 1). Callers using
mapped arguments, direct eval,
or dynamic with-scope do not forward inferred parameter constants; programs
with dynamic eval/with do not infer lexical-identifier constants. Reassigned
bindings and effects cannot become inferred values. An
example_call_chain in the JSON metadata links each variant to one real
original callsite sequence; the original program stays intact. It can still use stable constants when other formal
parameters are reassigned; shadowed same-name functions are distinguished
by source span, and spread arguments never shift inferred parameter indices.
The output contains `specializations/*.js` with deobfuscated, formatted
original helper bodies, `specializations/original/` for comparison, and
per-variant callsite, source-span, constant-argument, and transform metadata
in `caller-views.json`. With caller-views specialization enabled, --guarded-executable also writes
an executable-guarded.js variant. Each proven constant-selector route gets a
runtime guard inside its original function; the optimized body executes in
that same call frame, and the entire original function body remains as the
fallback. This retains Function.call lookup, receiver identity and external
call sites, rather than replacing the original callable with a separate
specialized function. Pure primitive guards distinguish signed zero and
reject unproven/dynamic literals; unsafe inherited strictness, parameter
initialization, var hoisting and function declarations are not transplanted.
The manifest records the output hash and installed fast-path count.
As with all executable deobfuscation, reflected Function#toString text
changes; the exact captured original stays separately preserved.

The generated specialization index lists the
**20 largest source reductions first**, then all variants grouped by resolved
helper, with direct links to readable and original bodies, call depth,
rewrite count, callsite count and byte-size change. These are also included
as the semantic_rewrites, source_depth, saved_bytes, original_bytes and
readable_bytes fields in the machine-readable metadata. These are
closure-context *reading views*, not standalone executable replacements.
Expensive variant generation is opt-in.

### Specialize original helper code at constant-argument callsites

When the original enclosing JavaScript is supplied with --context-source,
the same source-tree pass also generates a lexical-context/specializations
directory. Each JS file is a rewritten helper body: literal arguments from
an actual extracted handler call replace references to the corresponding
unchanged lexical parameter symbols, and the regular static deobfuscator
then simplifies the result. Derived original-helper and specialized-helper views
also structurally reduce single-trip `for`/`while`/`do-while` loops when an
unconditional terminal break proves that a second iteration is impossible.
This includes a final break guarded by a provably truthy test: every
effectful comma operand is evaluated in order (such as `record()` in
`if ((record(), {})) break`), but provably inert discarded operands are
removed in function contexts. Top-level script/eval loops are left
unchanged because replacing a loop with an `if` can itself change an
observable completion value. The original initializer and loop condition
are evaluated exactly once in eligible functions; updates remain
unreachable, and potential earlier breaks or continues prevent the rewrite.
A second run of the existing proof-oriented static deobfuscator then folds dead conditions and redundant blocks exposed by
that structural change (for example, a specialized `if (false)` branch).
The source-backed helper views also recover direct values from terminal
return temporaries. An assignment immediately feeding a return can become
a direct return even when the function previously read or wrote that
variable: those earlier effects remain in place. Oxc verifies that the
binding belongs to the function being rewritten and that no nested
closure can observe its terminal write. The same symbol-resolved
dataflow applies to labeled branch joins, conditional assignments with a
fallback return, and complete `if/else` joins. Branch blocks may contain
earlier side effects, calls, declarations, and conditional exits: their
original source and lexical scope are retained, and only the final plain
assignment is replaced by a direct return. An outer guard may enclose a
labeled join: the result is returned directly only when that guard executes,
leaving the original fallback return intact. The temporary must belong to
the function being rewritten; writes to captured or enclosing lexical
bindings remain observable even if only written and returned once.
Dynamic scope, `eval`, `arguments` access, or extra reads/writes also
prevent these rewrites.
These improvements are fed through the existing static deobfuscator again;
they are not runtime-execution or value-guessing shortcuts.
Any unsuccessful follow-up analysis is recorded rather than aborting
other helpers. The lexical program remains byte-exact in
`lexical-context/original.js`; reflow counts, follow-up transforms, and
errors are recorded per helper and specialization in
`lexical-context/context.json`. Both original helper and specialized body
are kept and linked by original handler callsite.

Specialization handles primitive literal arguments, including multiple
constant parameters in a call. It rejects parameter writes, direct eval,
arguments aliasing, dynamically scoped with blocks, and substitutions that
would produce invalid JavaScript. Mutable or ambiguously named helper
bindings remain linked to the unspecialized original. A specialized helper
view applies to its recorded fixed arguments; it is not a universal
replacement for the general helper.


### Guarded specialization in whole-program source-tree recovery

The opt-in source-tree flag `--context-guarded-helper NAME` (repeatable,
requires `--context-source` and `--context-full-iterations`) uses the exact
lexical call graph and constant-argument proofs from caller-views against
the fully reconstructed program. Its real helper bodies are specialized,
re-simplified through the safe core, and guarded inside their original call
frames. The normal `lexical-context/whole-program/readable.js`, original
lexical source and protected capture stay unchanged. A separate
`readable-guarded.js` contains executable optimized paths with original
fallbacks. Only verified guards participate in compaction: a broader
source-proven selector replaces redundant narrower guards. The remaining
pure selector checks form a shared decision tree, so common parameter
comparisons execute once. Identical executable subtrees share OR-combined
selector edges without changing the selected bodies. The
manifest distinguishes the original `candidate_variants` from actually
emitted `fast_paths`, so merging cannot be mistaken for lost coverage.
The original and result SHA-256, helper names, and installed fast-path
counts are in `lexical-context/context.json` under
`full_context.guarded_executable`.

For example:

```
cargo run --locked -p jsvm-lift --bin deobfuscate-safe -- source-tree \
  path/to/handlers output/tree --context-source path/to/original.js \
  --context-full-iterations 48 --context-guarded-helper mQ \
  --max-iterations 12 --format-output
```

The generated executable is a reconstructed source variant, not an
identical replacement for scripts reflecting `Function#toString`.
