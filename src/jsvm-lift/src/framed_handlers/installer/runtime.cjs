// Only the checked-in synthetic fixture is executed.
const assert = require("node:assert/strict");
const crypto = require("node:crypto");
let compared = 0;
for (const {source, bytes, records, stop} of cases) {
    const factory = new Function(source + ";return factory;")();
    const memory = [];
    for (const [i, byte] of bytes.entries()) memory[1000 + i] = byte;
    factory(memory);
    const installer = memory[107];
    assert.equal(bytes[memory[3]++], 7);
    memory[4] = installer;
    for (const record of records) {
        assert.equal(memory[3], record.record_start + 1);
        assert.equal(memory[4], installer);
        memory[4]();
        assert.equal(memory[3], record.body_end + 1);
        const body = Buffer.from(bytes.slice(record.body_start, record.body_end));
        assert.equal(crypto.createHash("sha256").update(body).digest("hex"), record.body_sha256);
        assert.equal(typeof memory[100 + record.key], "function");
        assert.equal(memory[100 + record.key](), record.key === 17 ? 41 : 123);
        compared++;
    }
    assert.equal(memory[3], stop + 1);
    assert.equal(memory[4], memory[117]);
}
console.log(compared);
