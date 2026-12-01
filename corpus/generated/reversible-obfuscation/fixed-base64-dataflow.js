(function () {
    const table = ["YQ==", 17, "Y!Q==", "YQ", "", "YWJjZA=="];
    const char = String.fromCharCode;
    function decode(index) {
        const item = table[index];
        return typeof item === char(115, 116) + "rin" + char(103) ? function(input) {
            var a = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
            var cursor, s0, s1, s2, s3, b0, b1, b2;
            let output = "";
            for (cursor = 0, input = input.replace(/[^A-Za-z0-9+\/=]/g, ""); cursor < input.length;) {
                s0 = a.indexOf(input.charAt(cursor++));
                s1 = a.indexOf(input.charAt(cursor++));
                s2 = a.indexOf(input.charAt(cursor++));
                s3 = a.indexOf(input.charAt(cursor++));
                b0 = s0 << 2 | s1 >> 4;
                b1 = (s1 & 15) << 4 | s2 >> 2;
                b2 = (s2 & 3) << 6 | s3;
                output += String.fromCharCode(b0);
                if (64 !== s2) {
                    output += String.fromCharCode(b1);
                }
                if (s3 === 64) {} else {
                    output += String.fromCharCode(b2);
                }
            }
            return output;
        }(item) : item;
    }
    console.log(decode(0), decode(1), decode(2), decode(3), decode(4), decode(5));
})();
