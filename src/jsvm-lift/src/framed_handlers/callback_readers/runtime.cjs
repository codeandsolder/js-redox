// Only synthetic fixtures from the Rust test are executed. Observe exact
// cursor displacement over every tag and every small packed-length value.
const assert = require("node:assert/strict");
let comparisons = 0;
for (const {helpers, wrapper, proof} of cases) {
    const make = new Function("m", helpers + ";return (" + wrapper + ");");
    let minimum = Infinity, maximum = -Infinity;
    for (let tag = 0; tag < 256; tag++) {
        for (let length = 0; length < 16; length++) {
            const memory = Object.create(null);
            memory[3] = 0;
            memory[1000] = tag;
            memory[1001] = length >> 2;
            memory[1002] = length & 3;
            for (let i = 3; i < 32; i++) memory[1000 + i] = (i * 53 + tag) & 255;
            make(memory)();
            const displacement = memory[3];
            assert(displacement >= proof.cost.minimum && displacement <= proof.cost.maximum,
                JSON.stringify({tag, length, displacement, cost: proof.cost}));
            minimum = Math.min(minimum, displacement);
            maximum = Math.max(maximum, displacement);
            comparisons++;
        }
    }
    assert.equal(minimum, proof.cost.minimum);
    assert.equal(maximum, proof.cost.maximum);
}
console.log(comparisons);
