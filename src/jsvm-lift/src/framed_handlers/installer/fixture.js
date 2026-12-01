function factory(memory) {
    const base = 1000, dispatch = 100, cursor = 3;
    function key() {
        return memory[base + memory[cursor]++];
    }
    function length() {
        const p = memory[cursor], a = memory[base + p], b = memory[base + p + 1];
        memory[cursor] = p + 2;
        return a * 256 + b;
    }
    function fetch() {
        const p = memory[cursor], opcode = memory[base + p];
        memory[cursor] = p + 1;
        const handler = memory[dispatch + opcode];
        memory[4] = handler;
        memory[5] = opcode;
    }
    memory[cursor] = 0;
    const context = [];
    context[0] = key;
    context[1] = length;
    context[2] = fetch;
    context[7] = 41;
    memory[dispatch + 7] = function() {
        const k = key(), n = length(), text = String.fromCharCode.apply(null, (function(size) {
            const p = memory[cursor], start = base + p;
            return memory[cursor] = p + size, memory.slice(start, start + size);
        })(n)), generated = new Function(text);
        memory[dispatch + k] = generated.bind(null, context);
        fetch();
    };
    return context;
}
