// Test only: cases are synthetic fixtures supplied by the Rust test, never
// a recovered carrier or handler. A transparent memory observer records the
// ordered numeric reads and writes without changing the backing data.
const assert = require("node:assert/strict");
let samples = 0;
for (const { body, evidence } of cases) {
    const {
        width, cursor_address, stream_base, order_low_to_high,
        signed_bitwise_result, reads, writes
    } = evidence;
    const construct = new Function("memory", "cell", "base", "return (" + body + ");");
    for (const cursor of [-25, 0, 1, 128, 1000000]) {
        for (let sample = 0; sample < 256; sample++) {
            // Every byte independently traverses all 256 values; different
            // odd multipliers and offsets expose ordering and carry errors.
            const bytes = Array.from({ length: width }, (_, index) =>
                (sample * (2 * index + 1) + 71 * index) & 255
            );
            const memory = Object.create(null);
            memory[cursor_address] = cursor;
            for (let index = 0; index < width; index++) {
                const address = cursor + stream_base + index;
                assert.notEqual(address, cursor_address);
                memory[address] = bytes[index];
            }
            const observedReads = [], observedWrites = [];
            const observer = new Proxy(memory, {
                get(target, key) {
                    const address = Number(key);
                    assert(Object.hasOwn(target, key), "unknown memory read");
                    if (address !== cursor_address) observedReads.push(address - cursor);
                    return target[key];
                },
                set(target, key, value) {
                    assert.equal(Number(key), cursor_address, "non-cursor write");
                    observedWrites.push(value - cursor);
                    target[key] = value;
                    return true;
                },
            });
            let expected = 0;
            for (let position = 0; position < width; position++) {
                expected += bytes[order_low_to_high[position]] * 256 ** position;
            }
            if (signed_bitwise_result && expected >= 2 ** 31) expected -= 2 ** 32;
            const result = construct(observer, 3, 100)();
            assert(Object.is(result, expected), body + ": numeric mismatch");
            assert.equal(memory[cursor_address], cursor + width, body + ": cursor mismatch");
            assert.deepEqual(observedReads, reads.map(read => read.offset), body + ": reads");
            assert.deepEqual(observedWrites, writes.map(write => write.offset), body + ": writes");
            samples++;
        }
    }
}
console.log(samples);
