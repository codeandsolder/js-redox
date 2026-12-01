// Synthetic fixtures only. Replay the certificate against an independent
// data-memory copy, and compare the complete ordered memory event trace.
const assert = require("node:assert/strict");
// Instantiate independent object graphs for execution and certificate replay.
// Stable graph-local identity tokens preserve aliases without inspecting
// proxy values (which would itself add observable property reads).
function world(initial, captured) {
    const trace = [], proxies = new WeakMap(), identities = new WeakMap();
    let nextIdentity = 0;
    function token(value) {
        return value !== null && typeof value === "object"
            ? { object: identities.get(value) }
            : value;
    }
    function clone(source, memory = false) {
        if (source === null || typeof source !== "object") return source;
        if (proxies.has(source)) return proxies.get(source);
        const target = Object.create(null), identity = nextIdentity++;
        function record(op, key, value) {
            if (memory) {
                const address = Number(key);
                assert(Number.isSafeInteger(address));
                trace.push([op, address, token(value)]);
            } else {
                trace.push([op + "_property", identity, key, token(value)]);
            }
        }
        const proxy = new Proxy(target, {
            get(target, key) {
                const value = target[key];
                record("read", key, value);
                return value;
            },
            set(target, key, value) {
                record("write", key, value);
                target[key] = value;
                return true;
            },
        });
        proxies.set(source, proxy);
        identities.set(proxy, identity);
        for (const key of Reflect.ownKeys(source)) target[key] = clone(source[key]);
        return proxy;
    }
    const memory = clone(initial, true);
    return { memory, captured: clone(captured), trace, token };
}

let samples = 0;
for (const { body, effect } of cases) {
    const construct = new Function("memory", "other", "return (" + body + ")");
    for (const cursor of [0, 11, 1000]) {
        for (let sample = 0; sample < 256; sample++) {
            const initial = Object.create(null);
            const { cursor_address: cell, stream_base: base } = effect.origin;
            initial[cell] = cursor;
            initial[7] = 10000;
            initial[8] = "prior";
            initial[9] = { preserved: sample };
            initial[10] = { field: sample, child: { ab: sample + 1 } };
            initial[11] = "field";
            initial[12] = initial[10];
            initial[13] = 2;
            initial[14] = sample % 2 ? 11000 : 0;
            initial[18] = 0;
            initial[19] = 0;
            initial[11000] = 0;
            initial[11001] = 100;
            initial[11002] = sample;
            initial[9999] = "stack";
            initial[9998] = { stack: sample };
            initial[9997] = sample + 1;
            initial[10000] = 17;
            initial[base + cursor] = sample;
            initial[base + cursor + 1] = 255 - sample;
            initial[100 + sample] = { dispatch: sample };
            initial[400 + sample] = { register: sample };
            const args = [sample, 2];
            const captured = { result: 0 };
            const actual = world(initial, captured);
            const returned = construct(actual.memory, actual.captured)(...args);
            let matched = 0;
            for (const effectPath of effect.paths) {
                const expected = world(initial, captured);
                const replay = expected.memory, eventValues = [];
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
                        case "auxiliary_read":
                        case "property_read": {
                            assert(value.event < eventValues.length);
                            return eventValues[value.event];
                        }
                        case "argument": return args[value.index];
                        case "captured_binding": {
                            const declaration = "function outer(memory, other)";
                            const start = declaration.indexOf("other");
                            assert.deepEqual(value.binding_span, [start, start + "other".length]);
                            return expected.captured;
                        }
                        case "symbolic_integer": {
                            const expression = effectPath.integer_expressions[value.expression];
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
                function propertyKey(key) {
                    return key.kind === "named" ? key.name : scalar(key.value);
                }
                let feasible = true;
                for (const event of effectPath.events) {
                    let value;
                    switch(event.kind) {
                        case "read_cursor":
                            value = replay[cell];
                            assert.equal(value, scalar(event.value));

                            break;
                        case "write_cursor":
                            replay[cell] = scalar(event.value);
                            break;
                        case "guard":
                            feasible = Boolean(scalar(event.value)) === event.truthy;

                            break;
                        case "read_stream": {
                            const key = cursor + event.offset;
                            value = replay[key];

                            break;
                        }
                        case "read_auxiliary": {
                            const key = address(event.address);
                            value = replay[key];

                            break;
                        }
                        case "write_auxiliary": {
                            const key = address(event.address);
                            value = scalar(event.value);
                            replay[key] = value;

                            break;
                        }
                        case "read_property":
                            value = scalar(event.receiver)[propertyKey(event.key)];
                            break;
                        case "write_property":
                            value = scalar(event.value);
                            scalar(event.receiver)[propertyKey(event.key)] = value;
                            break;
                        default: assert.fail("unknown event: " + JSON.stringify(event));
                    }
                    eventValues.push(value);
                    if (!feasible) break;
                }
                if (!feasible) continue;
                matched++;
                assert.deepEqual(actual.trace, expected.trace, body);
                assert.deepEqual(actual.token(returned), expected.token(scalar(effectPath.returned)), body);
                assert.equal(actual.memory[cell], scalar(effectPath.exit_cursor), body);
                assert.equal(replay[cell], scalar(effectPath.exit_cursor), body);
                if (effectPath.forward_width !== null) {
                    assert.equal(actual.memory[cell], cursor + effectPath.forward_width, body);
                }
            }
            assert.equal(matched, 1, body);
            samples++;
        }
    }
}
console.log(samples);
