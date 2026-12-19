package ipc.wire.core;

import java.util.Collections;
import java.util.List;
import java.util.Map;

/** Readers that return empty defaults for absent or mistyped JSON values. */
public final class Trees {
    private Trees() {}

    @SuppressWarnings("unchecked")
    public static Map<String, Object> object(Object tree) {
        return tree instanceof Map ? (Map<String, Object>) tree : Collections.<String, Object>emptyMap();
    }

    @SuppressWarnings("unchecked")
    public static List<Object> list(Object tree) {
        return tree instanceof List ? (List<Object>) tree : Collections.emptyList();
    }

    public static Map<String, Object> object(Map<String, Object> map, String key) {
        return object(map.get(key));
    }

    public static List<Object> list(Map<String, Object> map, String key) {
        return list(map.get(key));
    }

    /** Returns the value as text, or an empty string when absent. */
    public static String string(Map<String, Object> map, String key) {
        Object v = map.get(key);
        return v == null ? "" : String.valueOf(v);
    }

    public static long number(Map<String, Object> map, String key, long fallback) {
        Object v = map.get(key);
        if (v instanceof Number) {
            return ((Number) v).longValue();
        }
        if (v instanceof String) {
            try {
                return Long.parseLong(((String) v).trim());
            } catch (NumberFormatException e) {
                return fallback;
            }
        }
        return fallback;
    }

    public static boolean flag(Map<String, Object> map, String key) {
        return Boolean.TRUE.equals(map.get(key));
    }
}
