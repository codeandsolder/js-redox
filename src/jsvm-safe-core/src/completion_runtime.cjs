// Test-only oracle for synthetic, bounded source transformations.
// No recovered or external JavaScript is executed by this harness.
const fs = require("node:fs");
const vm = require("node:vm");
const cases = JSON.parse(fs.readFileSync(0, "utf8"));

function encode(value) {
  switch (typeof value) {
    case "undefined":
      return ["undefined"];
    case "number":
      return ["number", Object.is(value, -0) ? "-0" : String(value)];
    case "bigint":
      return ["bigint", String(value)];
    case "string":
    case "boolean":
      return [typeof value, value];
    case "object":
      return value === null ? ["null"] : ["object", JSON.stringify(value)];
    default:
      throw new Error("Unsupported synthetic completion type " + typeof value);
  }
}

function observe(source, choice, mode, awaitCompletion) {
  const events = [];
  const context = {
    // Node's VM contexts omit this ordinary web intrinsic.
    atob: globalThis.atob,
    choice,
    emit(label, value) {
      events.push([label, encode(value)]);
      return value;
    },
  };
  const code = mode === "eval" ? "eval(" + JSON.stringify(source) + ")" : source;
  const normal = value => ["normal", encode(value), events];
  const abrupt = error => {
    if (error?.code === "ERR_SCRIPT_EXECUTION_TIMEOUT") {
      throw new Error("Unexpected timeout in bounded fixture: " + source);
    }
    const thrown = error && typeof error === "object" && typeof error.name === "string"
      ? ["error", error.name, error.message]
      : encode(error);
    return ["throw", thrown, events];
  };
  let value;
  try {
    value = vm.runInNewContext(code, context, { timeout: 750 });
  } catch (error) {
    return abrupt(error);
  }
  if (!awaitCompletion) return normal(value);

  // The vm timeout only covers synchronous execution. Bound the synthetic
  // awaited completion too, without yielding between synchronous cases.
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("Async fixture timeout: " + source)), 750);
    Promise.resolve(value).then(normal, abrupt).then(resolve, reject).finally(() => clearTimeout(timer));
  });
}

async function main() {
  const failures = [];
  let comparisons = 0;
  for (const [family, original, rewritten, awaitCompletion] of cases) {
    for (const choice of [false, true]) {
      for (const mode of ["script", "eval"]) {
        const before = awaitCompletion
          ? await observe(original, choice, mode, true)
          : observe(original, choice, mode, false);
        const after = awaitCompletion
          ? await observe(rewritten, choice, mode, true)
          : observe(rewritten, choice, mode, false);
        comparisons++;
        if (JSON.stringify(before) !== JSON.stringify(after)) {
          failures.push({ family, original, rewritten, choice, mode, before, after });
        }
      }
    }
  }
  process.stdout.write(JSON.stringify({ comparisons, failures }));
}
main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
