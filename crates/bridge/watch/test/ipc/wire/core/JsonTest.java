package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import java.math.BigInteger;
import java.util.Arrays;
import java.util.List;
import java.util.Map;

final class JsonTest {
    private JsonTest() {}

    static void run() {
        roundTripsNestedDocument();
        escapesAndUnescapesStrings();
        parsesNumberKinds();
        rejectsMalformedInput();
    }

    private static void roundTripsNestedDocument() {
        String text = "{\"a\":[1,2.5,true,null,\"x\"],\"b\":{\"c\":\"d\",\"e\":[]},\"f\":{}}";
        equal(text, Json.write(Json.parse(text)), "round trip keeps order and shape");
        Map<String, Object> doc = Trees.object(Json.parse(" { \"k\" : [ 1 , { \"z\" : false } ] } "));
        equal(Arrays.asList(1L, java.util.Collections.singletonMap("z", false)), doc.get("k"), "whitespace tolerated");
        equal("[1,null]", Json.write(Arrays.asList(1, Double.NaN)), "NaN written as null");
    }

    private static void escapesAndUnescapesStrings() {
        String raw = "q\"\\\n\r\t\b\f\u0001/中";
        String encoded = Json.write(raw);
        equal("\"q\\\"\\\\\\n\\r\\t\\b\\f\\u0001/中\"", encoded, "escape set");
        equal(raw, Json.parse(encoded), "escape round trip");
        equal("中😀/", Json.parse("\"\\u4e2d\\ud83d\\ude00\\/\""), "unicode escapes and surrogate pairs");
    }

    private static void parsesNumberKinds() {
        List<Object> nums = Trees.list(Json.parse("[0,-7,9223372036854775807,18446744073709551615,1.5,-2e3]"));
        equal(0L, nums.get(0), "zero is Long");
        equal(-7L, nums.get(1), "negative Long");
        equal(Long.MAX_VALUE, nums.get(2), "max Long");
        equal(new BigInteger("18446744073709551615"), nums.get(3), "u64 overflow kept exact");
        equal(1.5, nums.get(4), "fraction is Double");
        equal(-2000.0, nums.get(5), "exponent is Double");
        equal("18446744073709551615", Json.write(nums.get(3)), "BigInteger written verbatim");
    }

    private static void rejectsMalformedInput() {
        raises(IllegalArgumentException.class, null, () -> Json.parse("{\"a\":}"), "missing value");
        raises(IllegalArgumentException.class, null, () -> Json.parse("[1,]"), "trailing comma");
        raises(IllegalArgumentException.class, "trailing", () -> Json.parse("1 2"), "trailing data");
        raises(IllegalArgumentException.class, null, () -> Json.parse("\"abc"), "unterminated string");
        raises(IllegalArgumentException.class, null, () -> Json.parse("\"a\nb\""), "raw control char");
        raises(IllegalArgumentException.class, null, () -> Json.parse("tru"), "bad literal");
        StringBuilder deep = new StringBuilder();
        for (int i = 0; i < 2000; i++) {
            deep.append('[');
        }
        raises(IllegalArgumentException.class, "deep", () -> Json.parse(deep.toString()), "depth guard");
        check(Json.parse("null") == null, "bare null");
    }
}
