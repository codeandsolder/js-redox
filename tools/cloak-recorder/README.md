# CloakBrowser capture recorder

`recorder.mjs` drives a fresh persistent CloakBrowser profile, accepts consent,
scrolls through the page to exercise lazy/ad loading, and writes a provenance-rich
capture for `js-redox`. Scrolling tolerates bounded page-initiated navigation/context
churn and records every retry instead of aborting the capture on a transient context loss.

## Run

```bash
cd tools/cloak-recorder
npm install
npm run record -- https://example.com
```

Useful options:

```bash
npm run record -- https://example.com \
  --headed \
  --scroll-passes 2 \
  --max-scroll-steps 120 \
  --max-body-mib 64 \
  -o ../../work/captures/example
```

`--all-bodies` additionally keeps images, media and fonts. `--proxy` is passed to
CloakBrowser. HTTP cache is disabled by default so a capture does not silently
depend on an old profile response.

## Consent

The build bundles DuckDuckGo `@duckduckgo/autoconsent` and its maintained rules
into an init script that exists before navigation. The recorder asks AutoConsent
for opt-in behavior because the goal is to exercise the page after advertising
consent. It enables generated rules and heuristic detection.

AutoConsent is bounded by the recorder's own timer; the capture does not wait
forever for a CMP that is absent or broken. If AutoConsent did not act, a
conservative cross-frame exact-text fallback clicks common "accept all" phrases.

## Capture channels

The recorder intentionally uses overlapping channels instead of trusting a HAR
export after the fact:

- Playwright request/response events retain request metadata and immediately
  request response bodies. This is the cross-frame/OOPIF path.
- CDP `Network.streamResourceContent` starts at `responseReceived` for the main
  target, every out-of-process iframe target, and auto-attached worker-like target,
  streaming bytes as they arrive and reducing dependence on Chromium's inspector
  response cache. If streaming loses a race with a completed binary response, a
  base64 `Network.getResponseBody` result is accepted as an exact-byte fallback;
  decoded-text fallbacks are deliberately not promoted to exact bytes. Worker
  targets enable Network before Runtime/Debugger so their first fetch retains its
  exact initiator stack.
- CDP `Debugger.scriptParsed` + `getScriptSource` retain runtime/eval/inline/blob
  JavaScript from the main page, out-of-process iframe targets, and Chromium
  worker-like targets even when it never exists as a network response.
  `scriptParsed` generation stack traces and execution-context auxiliary data are
  retained so nested `eval`/Function children can be linked back to the captured
  script that compiled them.
- WebSocket frames and SSE/EventSource messages are recorded separately.
- Final per-frame DOM, MHTML, cookies/localStorage/sessionStorage/IndexedDB state,
  console/exception data and a screenshot are retained. `frames.json` also keeps
  each frame's `document.characterSet` plus external script `src`/`charset`/`type`
  metadata so classic-script byte decoding can be reconstructed when CDP source
  capture is unavailable.
- Network bodies are content-addressed by SHA-256. The generated `capture.har`
  embeds bodies needed by the existing importer and points back to capture
  status/provenance.

By default the body policy keeps script, document, stylesheet, fetch/XHR, JSON,
WASM/octet-stream and unknown response types while omitting obvious images,
media, fonts and PDF. Every eligible response is represented in the manifest
with capture success/failure. A response that Chromium explicitly aborts after headers, or
that is still in flight when the capture window ends, is reported separately from a completed
response whose body was lost; only the latter makes the relevant-body completeness check fail.

If the top page/context/browser target closes itself after acquisition has begun, the recorder emits a `salvaged: true` partial bundle instead of discarding already captured evidence. Network/CDP/runtime/HAR/failure artifacts are drained and written normally; unavailable final-page artifacts such as frame HTML, MHTML, screenshot or storage state are represented as missing/null and the terminal-close phase is retained in `salvageReason`. Non-target-close recorder errors still fail normally.

## Feed into js-redox

```bash
cargo run --locked -p jsvm-lift --bin capture-project -- \
  work/captures/example/capture.har \
  work/example-project
```

Keep raw captures under `work/` or the private corpus; do not commit real captured
site bodies to the public repository.

## Worker-target coverage

The recorder uses Chromium Target auto-attach for dedicated, shared, service and
worklet-style worker targets. First-level worker targets are attached before page
navigation and arrive paused; Network capture is enabled first, then
Debugger/Runtime, then the worker resumes. This keeps their earliest fetches, CDP
initiator stacks, and worker-local generated script source in the same
session-scoped provenance model as page/OOPIF capture.

Worker sessions also install recursive auto-attach for child workers. Chromium can
report a recursively created child as already running while that policy is being
installed; those sessions are still captured, but the manifest counts them as
`workerCdpSessionsUnpausedAtAttach` and does not claim early-event completeness for
them. Observed events remain exact evidence. Playwright response capture remains
the cross-target byte fallback when Chromium does not expose a corresponding
target/session.

## Execution observation modes

By default the recorder queries **best-effort V8 function coverage** once per
attached CDP session at capture completion. It enables the Profiler domain
only at that final snapshot, reading V8's existing invocation counters without
calling `Profiler.startPreciseCoverage` or disabling the optimizing compiler. The observer still attaches Debugger/Network and drives
consent and scrolling, so this is not an unmodified browser experiment.

```bash
npm run record -- https://example.com --coverage best-effort # default
npm run record -- https://example.com --coverage none        # no V8 coverage
npm run record -- https://example.com --coverage precise     # disables optimizing compiler
```

- `best-effort` collects `Profiler.getBestEffortCoverage` at the end. Positive
  function counters witness execution, but GC and JIT optimization can hide
  earlier calls. No block-level completeness is claimed.
- `none` never enables the Profiler domain or requests V8 coverage. The script
  inventory still captures `Debugger.scriptParsed` and script sources; parsing
  does not prove execution. Use `--no-consent --keep-cache --scroll-passes 0`
  when a minimally driven experiment is preferable, though CDP and worker
  auto-attach remain active.
- `precise` deliberately starts `Profiler.startPreciseCoverage` before
  navigation/worker resume, with function counts and block-level counters.
  V8 disables optimizing compilation in this mode; results are evidence for
  this instrumented run, not an invisible view of optimized production behavior.

The capture's `execution-coverage.json` uses
`js-redox/execution-coverage/v2` and records its exact mode, CDP session,
script IDs, UTF-16 function/block ranges, counters and capture availability.
The Rust importer carries `coverage_mode` into runtime script instances,
source-graph edges and `src/_observed/` proof records. Only positive
counters count as execution witnesses. Zero, missing or unavailable coverage
never proves non-execution. `recorder-manifest.json` separately records the
coverage mode, debugger attachment, worker waiting, cache policy and optional
consent/trace instrumentation.

## Optional selective debugger trace (second-pass only)

Use --trace-points PATH with a JSON configuration containing 1-24 points.
Each point specifies a zero-based lineNumber, one of url, urlRegex, or
scriptHash, and up to eight side-effect-checked expressions. maxHits limits
actual debugger stops, and maxScopeProperties bounds recorded locals.

Example: {"maxHits":8,"points":[{"url":"https://example.test/app.js",
"lineNumber":2,"expressions":["opcode","handler"]}]}

The optional selective-trace.json preserves CDP target/script identity,
actual paused call stacks, local and closure variable descriptors, expression
results and session-local heap object identities when available. V8 is resumed
after every attempted capture. These are observations from selected executions,
not proofs of all possible branches or handlers. Tracing affects timing.


### Resolving observed function definitions

When the selected breakpoint exposes a JavaScript function value, the recorder
reads V8's internal [[FunctionLocation]] descriptor through
Runtime.getProperties without invoking the function, getters, or proxy traps.
Only a structurally valid (scriptId, lineNumber, columnNumber) location is
recorded; native, bound, proxy or unavailable locations remain unresolved.
The per-pause maxFunctionLocations setting defaults to 16 and accepts 0-64,
with inspector handles cached only during that pause. The Rust importer
independently joins each location to the exact captured CDP session/script
identity before the source graph and the human-readable invocation pages link
to its original source definition. Such a link proves a function value was
observed with that code location, not that the function was invoked,
that its closure contents are known, or that every possible input selects it.

### Follow a bounded sequence of actual debugger steps

A trace point may additionally specify `followSteps` (0-32, default 0),
`stepMode` (`into` or `over`, default `into`) and `stepExpressions` (up to 8
side-effect-checked expressions per step). Example:

    {"maxHits":2,"points":[{
      "url":"https://example.test/dispatcher.js", "lineNumber":42,
      "expressions":["opcode", "handler === registry[opcode]"],
      "followSteps":12,"stepMode":"into",
      "stepExpressions":["value", "value === 34"]
    }]}

The recorder captures the initial paused state, uses real Chromium debugger
step commands and stores each subsequent paused call stack/locals/expression
snapshot under the corresponding `hits[].steps[]`, in execution order. A
per-CDP-session controller resumes execution after the bounded number of
steps or after a failed debugger command, with a final resume fallback.
The capture summary counts `observedStepLocations`. Import verifies the
exact CDP session/script/captured SHA for **each** frame independently.
The provenance graph materializes distinct observed-step nodes with order
edges and exact top-frame source edges. The generated source project also
contains an ordered, human-readable `src/_observed/invocations/NNNN-path.md`
linked from its general invocation page.

A condition such as `value === 34` being observed true at a paused point and
the next debugger step entering its taken branch is concrete evidence for
that one execution. This is not a full execution trace or an unconditional
rewrite rule for other inputs. If no next step arrives, the path is marked
incomplete rather than treating the missing step as unreachable code. A
stepInto after the relevant script returns may enter unrelated browser code;
the captured script identity remains explicit instead of attributing that
code to the original script.
