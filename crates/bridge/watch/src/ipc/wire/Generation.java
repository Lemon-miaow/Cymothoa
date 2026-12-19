package ipc.wire;

import java.util.Properties;

/** Re-attach counter kept in a system property because each attach gets its own class loader. */
final class Generation {
    private static final String KEY = "ipc.wire.gen";

    private Generation() {}

    static String next() {
        Properties props = System.getProperties();
        synchronized (props) {
            String next = Long.toString(parse(props.getProperty(KEY)) + 1);
            props.setProperty(KEY, next);
            return next;
        }
    }

    static boolean isCurrent(String generation) {
        return generation.equals(System.getProperty(KEY));
    }

    private static long parse(String value) {
        try {
            return value == null ? 0 : Long.parseLong(value);
        } catch (NumberFormatException e) {
            return 0;
        }
    }
}
