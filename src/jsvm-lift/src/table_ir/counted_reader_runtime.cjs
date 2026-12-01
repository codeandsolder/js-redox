// Synthetic test cases only. Each unsigned one-byte bound takes every
// possible value. The observer counts actual calls, not CFG events.
const assert = require("node:assert/strict");
let samples = 0;
for (const { source, report } of cases) {
    assert.equal(report.bounds.status, "bounded", source);
    const run = new Function("n", "flag", source);
    let minimum = Infinity, maximum = -Infinity;
    for (let length = 0; length < 256; length++) {
        for (const flag of [false, true]) {
            let cost = 0;
            const readers = {
                b() { cost += 1; return length; },
                r() { cost += 2; return 0; },
                s() { cost += 3; return 0; },
            };
            run(readers, flag);
            assert(cost >= report.bounds.minimum && cost <= report.bounds.maximum,
                source + ": observed " + cost + " outside " + JSON.stringify(report.bounds));
            minimum = Math.min(minimum, cost);
            maximum = Math.max(maximum, cost);
            samples++;
        }
    }
    assert.equal(minimum, report.bounds.minimum, source + ": minimum");
    assert.equal(maximum, report.bounds.maximum, source + ": maximum");
}
console.log(samples);
