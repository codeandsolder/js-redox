// Synthetic fixtures only. Replay the certificate against an independent
// data-memory copy, and compare the complete ordered memory event trace.
const assert = require("node:assert/strict");
let samples = 0;
for (const { body, effect } of cases) {
    const construct = new Function("memory", "return (" + body + ")");
    for (const cursor of [0, 11, 1000]) {
        for (let sample = 0; sample < 256; sample++) {
            const initial = Object.create(null);
            const { cursor_address: cell, stream_base: base } = effect.origin;
            initial[cell] = cursor;
            initial[7] = 10000;
            initial[8] = "prior";
            initial[9] = { preserved: sample };
            initial[9999] = "stack";
            initial[10000] = 17;
            initial[base + cursor] = sample;
            initial[base + cursor + 1] = 255 - sample;
            initial[100 + sample] = { dispatch: sample };
            initial[400 + sample] = { register: sample };
            const args = [sample, 2];
            const observed = [];
            const memory = new Proxy({ ...initial }, {
                get(target, key) {
                    const address = Number(key);
                    assert(Number.isSafeInteger(address));
                    const value = target[key];
                    observed.push(["read", address, value]);
                    return value;
                },
                set(target, key, value) {
                    const address = Number(key);
                    assert(Number.isSafeInteger(address));
                    observed.push(["write", address, value]);
                    target[key] = value;
                    return true;
                },
            });
            const returned = construct(memory)(...args);
            const replay = { ...initial };
            const expected = [], eventValues = [];
            function packed(packing) {
                let value = 0;
                packing.fields.forEach((offset, index) => {
                    if (offset === null) return;
                    const byte = initial[cursor + offset];
                    assert(Number.isInteger(byte) && byte >= 0 && byte <= 255);
                    value += (packing.signed && index === 3 && byte >= 128 ? byte - 256 : byte) * 256 ** index;
                });
                return value;
            }
            function scalar(value) {
                switch (value.kind) {
                    case "undefined": return undefined;
                    case "integer": return value.value;
                    case "cursor": return cursor + value.offset;
                    case "packed_bytes": return packed(value.packing);
                    case "packed_index": return value.base + packed(value.packing);
                    case "auxiliary_read": {
                        assert(value.event < eventValues.length);
                        return eventValues[value.event];
                    }
                    case "argument": return args[value.index];
                    case "symbolic_integer": {
                        const expression = effect.integer_expressions[value.expression];
                        const left = scalar(expression.left), right = scalar(expression.right);
                        assert(Number.isSafeInteger(left) && Number.isSafeInteger(right));
                        const result = expression.operator === "add" ? left + right : left - right;
                        assert(Number.isSafeInteger(result));
                        return result;
                    }
                    default: assert.fail("unknown value: " + JSON.stringify(value));
                }
            }
            function address(value) {
                switch(value.kind) {
                    case "fixed": return value.address;
                    case "packed_index": return value.base + packed(value.packing);
                    case "symbolic_index": {
                        const result = scalar(value.value);
                        assert(Number.isSafeInteger(result) && result !== cell);
                        return result;
                    }
                    default: assert.fail("unknown address: " + JSON.stringify(value));
                }
            }
            for (const event of effect.events) {
                let value;
                switch(event.kind) {
                    case "read_cursor":
                        value = replay[cell];
                        assert.equal(value, cursor + event.offset);
                        expected.push(["read", cell, value]);
                        break;
                    case "write_cursor":
                        replay[cell] = cursor + event.offset;
                        expected.push(["write", cell, replay[cell]]);
                        break;
                    case "read_stream": {
                        const key = cursor + event.offset;
                        value = replay[key];
                        expected.push(["read", key, value]);
                        break;
                    }
                    case "read_auxiliary": {
                        const key = address(event.address);
                        value = replay[key];
                        expected.push(["read", key, value]);
                        break;
                    }
                    case "write_auxiliary": {
                        const key = address(event.address);
                        value = scalar(event.value);
                        replay[key] = value;
                        expected.push(["write", key, value]);
                        break;
                    }
                    default: assert.fail("unknown event: " + JSON.stringify(event));
                }
                eventValues.push(value);
            }
            assert.deepEqual(observed, expected, body);
            assert.deepEqual(returned, scalar(effect.returned), body);
            assert.equal(replay[cell], cursor + effect.width, body);
            samples++;
        }
    }
}
console.log(samples);
