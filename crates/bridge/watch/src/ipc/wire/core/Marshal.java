package ipc.wire.core;

import java.lang.reflect.Array;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.GenericArrayType;
import java.lang.reflect.Modifier;
import java.lang.reflect.ParameterizedType;
import java.lang.reflect.Type;
import java.lang.reflect.TypeVariable;
import java.lang.reflect.WildcardType;
import java.math.BigInteger;
import java.util.ArrayList;
import java.util.Base64;
import java.util.Collection;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/** Converts host records to JSON trees and back, keeping 64-bit integers as decimal strings. */
public final class Marshal {
    private static final int MAX_DEPTH = 48;
    private static final String SERIAL_FIELD = "serialVersionUID";
    private static final Map<Class<?>, Map<String, Field>> FIELDS = new ConcurrentHashMap<>();

    private Marshal() {}

    public static Object toTree(Object value) {
        return toTree(value, 0);
    }

    public static Object fromTree(Object tree, Type type) {
        return fromTree(tree, type, 0);
    }

    private static Object toTree(Object value, int depth) {
        if (value == null || depth > MAX_DEPTH) {
            return null;
        }
        if (value instanceof String || value instanceof Boolean) {
            return value;
        }
        if (value instanceof Long || value instanceof BigInteger) {
            return value.toString();
        }
        if (value instanceof Number) {
            return value;
        }
        if (value instanceof Character || value instanceof CharSequence) {
            return value.toString();
        }
        if (value instanceof byte[]) {
            return Base64.getEncoder().encodeToString((byte[]) value);
        }
        if (value instanceof Enum) {
            return ((Enum<?>) value).ordinal();
        }
        if (value instanceof Collection) {
            return listTree((Collection<?>) value, depth);
        }
        if (value instanceof Map) {
            return mapTree((Map<?, ?>) value, depth);
        }
        if (value.getClass().isArray()) {
            return arrayTree(value, depth);
        }
        return recordTree(value, depth);
    }

    private static List<Object> listTree(Collection<?> items, int depth) {
        List<Object> out = new ArrayList<>(items.size());
        for (Object item : items) {
            out.add(toTree(item, depth + 1));
        }
        return out;
    }

    private static List<Object> arrayTree(Object array, int depth) {
        int n = Array.getLength(array);
        List<Object> out = new ArrayList<>(n);
        for (int i = 0; i < n; i++) {
            out.add(toTree(Array.get(array, i), depth + 1));
        }
        return out;
    }

    private static Map<String, Object> mapTree(Map<?, ?> map, int depth) {
        Map<String, Object> out = new LinkedHashMap<>();
        for (Map.Entry<?, ?> e : map.entrySet()) {
            out.put(keyText(e.getKey()), toTree(e.getValue(), depth + 1));
        }
        return out;
    }

    private static String keyText(Object key) {
        return key instanceof Enum ? String.valueOf(((Enum<?>) key).ordinal()) : String.valueOf(key);
    }

    private static Map<String, Object> recordTree(Object record, int depth) {
        Map<String, Object> out = new LinkedHashMap<>();
        for (Field f : fields(record.getClass()).values()) {
            Object v = toTree(read(f, record), depth + 1);
            if (v != null) {
                out.put(f.getName(), v);
            }
        }
        return out;
    }

    private static Object read(Field f, Object record) {
        try {
            return f.get(record);
        } catch (IllegalAccessException e) {
            return null;
        }
    }

    private static Map<String, Field> fields(Class<?> type) {
        Map<String, Field> cached = FIELDS.get(type);
        if (cached != null) {
            return cached;
        }
        Map<String, Field> found = new LinkedHashMap<>();
        for (Field f : type.getFields()) {
            int mod = f.getModifiers();
            if (Modifier.isStatic(mod) || f.isSynthetic() || SERIAL_FIELD.equals(f.getName())) {
                continue;
            }
            f.setAccessible(true);
            found.put(f.getName(), f);
        }
        FIELDS.put(type, found);
        return found;
    }

    private static Object fromTree(Object tree, Type type, int depth) {
        if (depth > MAX_DEPTH) {
            throw new IllegalArgumentException("value nested too deep");
        }
        if (type instanceof ParameterizedType) {
            return fromGeneric(tree, (ParameterizedType) type, depth);
        }
        if (type instanceof Class) {
            return fromClass(tree, (Class<?>) type, depth);
        }
        if (type instanceof GenericArrayType) {
            Type component = ((GenericArrayType) type).getGenericComponentType();
            return fromList(tree, component, rawClass(component), depth);
        }
        return fromTree(tree, upperBound(type), depth);
    }

    private static Type upperBound(Type type) {
        if (type instanceof WildcardType) {
            return ((WildcardType) type).getUpperBounds()[0];
        }
        if (type instanceof TypeVariable) {
            return ((TypeVariable<?>) type).getBounds()[0];
        }
        return Object.class;
    }

    private static Class<?> rawClass(Type type) {
        if (type instanceof Class) {
            return (Class<?>) type;
        }
        if (type instanceof ParameterizedType) {
            return (Class<?>) ((ParameterizedType) type).getRawType();
        }
        return Object.class;
    }

    private static Object fromGeneric(Object tree, ParameterizedType type, int depth) {
        Class<?> raw = rawClass(type);
        Type[] args = type.getActualTypeArguments();
        if (tree == null) {
            return null;
        }
        if (Collection.class.isAssignableFrom(raw)) {
            return toArrayList(tree, args[0], depth);
        }
        if (Map.class.isAssignableFrom(raw)) {
            return toHashMap(tree, args[0], args[1], depth);
        }
        return fromClass(tree, raw, depth);
    }

    private static ArrayList<Object> toArrayList(Object tree, Type element, int depth) {
        List<?> items = asList(tree);
        ArrayList<Object> out = new ArrayList<>(items.size());
        for (Object item : items) {
            out.add(fromTree(item, element, depth + 1));
        }
        return out;
    }

    private static HashMap<Object, Object> toHashMap(Object tree, Type key, Type value, int depth) {
        if (!(tree instanceof Map)) {
            throw mismatch(tree, "object");
        }
        HashMap<Object, Object> out = new HashMap<>();
        for (Map.Entry<?, ?> e : ((Map<?, ?>) tree).entrySet()) {
            out.put(fromTree(e.getKey(), key, depth + 1), fromTree(e.getValue(), value, depth + 1));
        }
        return out;
    }

    private static Object fromList(Object tree, Type element, Class<?> component, int depth) {
        if (tree == null) {
            return null;
        }
        List<?> items = asList(tree);
        Object out = Array.newInstance(component, items.size());
        for (int i = 0; i < items.size(); i++) {
            Array.set(out, i, fromTree(items.get(i), element, depth + 1));
        }
        return out;
    }

    private static Object fromClass(Object tree, Class<?> type, int depth) {
        if (type.isPrimitive()) {
            return fromPrimitive(tree, type);
        }
        if (tree == null || type == Object.class) {
            return tree;
        }
        Object scalar = fromBoxed(tree, type);
        if (scalar != null) {
            return scalar;
        }
        if (type == byte[].class) {
            return bytes(tree);
        }
        if (type.isArray()) {
            return fromList(tree, type.getComponentType(), type.getComponentType(), depth);
        }
        if (type.isEnum()) {
            return enumValue(tree, type);
        }
        if (Collection.class.isAssignableFrom(type)) {
            return toArrayList(tree, Object.class, depth);
        }
        if (Map.class.isAssignableFrom(type)) {
            return toHashMap(tree, String.class, Object.class, depth);
        }
        if (type.isInstance(tree)) {
            return tree;
        }
        return record(tree, type, depth);
    }

    private static Object fromPrimitive(Object tree, Class<?> type) {
        if (tree == null) {
            return Defaults.of(type);
        }
        return fromBoxed(tree, Defaults.boxed(type));
    }

    private static Object fromBoxed(Object tree, Class<?> type) {
        if (type == String.class) {
            return text(tree);
        }
        if (type == Long.class) {
            return toLong(tree);
        }
        if (type == Integer.class) {
            return (int) toLong(tree);
        }
        if (type == Short.class) {
            return (short) toLong(tree);
        }
        if (type == Byte.class) {
            return (byte) toLong(tree);
        }
        if (type == Double.class) {
            return toDouble(tree);
        }
        if (type == Float.class) {
            return (float) toDouble(tree);
        }
        if (type == Boolean.class) {
            return toBoolean(tree);
        }
        if (type == Character.class) {
            String s = text(tree);
            return s.isEmpty() ? '\0' : s.charAt(0);
        }
        return null;
    }

    private static String text(Object tree) {
        if (tree instanceof String) {
            return (String) tree;
        }
        if (tree instanceof Number || tree instanceof Boolean) {
            return tree.toString();
        }
        throw mismatch(tree, "string");
    }

    private static long toLong(Object tree) {
        if (tree instanceof Long || tree instanceof BigInteger) {
            return ((Number) tree).longValue();
        }
        if (tree instanceof Number) {
            double d = ((Number) tree).doubleValue();
            if (d != Math.rint(d)) {
                throw mismatch(tree, "integer");
            }
            return (long) d;
        }
        if (tree instanceof String) {
            return parseLong(((String) tree).trim());
        }
        throw mismatch(tree, "integer");
    }

    private static long parseLong(String s) {
        try {
            return Long.parseLong(s);
        } catch (NumberFormatException signedOverflow) {
            try {
                return Long.parseUnsignedLong(s);
            } catch (NumberFormatException e) {
                throw mismatch(s, "integer");
            }
        }
    }

    private static double toDouble(Object tree) {
        if (tree instanceof Number) {
            return ((Number) tree).doubleValue();
        }
        if (tree instanceof String) {
            try {
                return Double.parseDouble(((String) tree).trim());
            } catch (NumberFormatException e) {
                throw mismatch(tree, "number");
            }
        }
        throw mismatch(tree, "number");
    }

    private static boolean toBoolean(Object tree) {
        if (tree instanceof Boolean) {
            return (Boolean) tree;
        }
        if ("true".equals(tree) || "false".equals(tree)) {
            return Boolean.parseBoolean((String) tree);
        }
        throw mismatch(tree, "boolean");
    }

    private static byte[] bytes(Object tree) {
        if (tree instanceof String) {
            try {
                return Base64.getDecoder().decode((String) tree);
            } catch (IllegalArgumentException e) {
                throw mismatch(tree, "base64");
            }
        }
        List<?> items = asList(tree);
        byte[] out = new byte[items.size()];
        for (int i = 0; i < out.length; i++) {
            out[i] = (byte) toLong(items.get(i));
        }
        return out;
    }

    private static Object enumValue(Object tree, Class<?> type) {
        Object[] values = type.getEnumConstants();
        if (tree instanceof String && !isDigits((String) tree)) {
            for (Object v : values) {
                if (((Enum<?>) v).name().equals(tree)) {
                    return v;
                }
            }
            throw mismatch(tree, type.getSimpleName());
        }
        long ordinal = toLong(tree);
        if (ordinal < 0 || ordinal >= values.length) {
            throw mismatch(tree, type.getSimpleName() + " ordinal");
        }
        return values[(int) ordinal];
    }

    private static boolean isDigits(String s) {
        if (s.isEmpty()) {
            return false;
        }
        for (int i = 0; i < s.length(); i++) {
            if (!Character.isDigit(s.charAt(i))) {
                return false;
            }
        }
        return true;
    }

    private static Object record(Object tree, Class<?> type, int depth) {
        if (!(tree instanceof Map)) {
            throw mismatch(tree, type.getSimpleName());
        }
        Map<?, ?> entries = (Map<?, ?>) tree;
        Object out = instantiate(type);
        Map<String, Field> fields = fields(type);
        int matched = 0;
        for (Map.Entry<?, ?> e : entries.entrySet()) {
            Field f = fields.get(String.valueOf(e.getKey()));
            if (f != null && !Modifier.isFinal(f.getModifiers())) {
                assign(f, out, e.getValue(), depth);
                matched++;
            }
        }
        if (matched == 0 && !entries.isEmpty()) {
            throw new IllegalArgumentException(type.getSimpleName() + " has none of the fields " + entries.keySet());
        }
        return out;
    }

    // Absent values keep the host default; anything else must convert or the whole call is refused.
    private static void assign(Field f, Object target, Object tree, int depth) {
        if (tree == null || ("".equals(tree) && f.getType() != String.class)) {
            return;
        }
        try {
            f.set(target, fromTree(tree, f.getGenericType(), depth + 1));
        } catch (FieldMismatch e) {
            throw e;
        } catch (IllegalArgumentException | IllegalAccessException e) {
            throw new FieldMismatch(f.getDeclaringClass().getSimpleName() + "." + f.getName() + ": " + e.getMessage());
        }
    }

    private static final class FieldMismatch extends IllegalArgumentException {
        private static final long serialVersionUID = 1L;

        FieldMismatch(String message) {
            super(message);
        }
    }

    private static Object instantiate(Class<?> type) {
        if (type.isInterface() || Modifier.isAbstract(type.getModifiers())) {
            throw new IllegalArgumentException("cannot build " + type.getName());
        }
        try {
            Constructor<?> ctor = type.getDeclaredConstructor();
            ctor.setAccessible(true);
            return ctor.newInstance();
        } catch (ReflectiveOperationException e) {
            throw new IllegalArgumentException("cannot build " + type.getName(), e);
        }
    }

    private static List<?> asList(Object tree) {
        if (tree instanceof List) {
            return (List<?>) tree;
        }
        throw mismatch(tree, "array");
    }

    private static IllegalArgumentException mismatch(Object tree, String expected) {
        String got = tree == null ? "null" : tree.getClass().getSimpleName();
        return new IllegalArgumentException("expected " + expected + ", got " + got);
    }
}
