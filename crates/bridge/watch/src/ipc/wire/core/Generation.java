package ipc.wire.core;

import java.util.Properties;

/** Re-attach counter and sign-in mark kept in one system property because each attach gets its own class loader. */
public final class Generation {
    private static final String KEY = "ipc.wire.gen";
    private static final String LOGIN_TRIED = "+";

    private Generation() {}

    public static String next() {
        Properties props = System.getProperties();
        synchronized (props) {
            String next = Long.toString(parse(counter()) + 1);
            props.setProperty(KEY, loginTried() ? next + LOGIN_TRIED : next);
            return next;
        }
    }

    public static boolean isCurrent(String generation) {
        return generation.equals(counter());
    }

    /** Remembers a sign-in, a scan or a quick-login call until the host process exits. */
    public static void markLoginTried() {
        Properties props = System.getProperties();
        synchronized (props) {
            if (!loginTried()) {
                props.setProperty(KEY, counter() + LOGIN_TRIED);
            }
        }
    }

    public static boolean loginTried() {
        return value().endsWith(LOGIN_TRIED);
    }

    private static String counter() {
        String value = value();
        return value.endsWith(LOGIN_TRIED) ? value.substring(0, value.length() - LOGIN_TRIED.length()) : value;
    }

    private static String value() {
        return System.getProperty(KEY, "");
    }

    private static long parse(String value) {
        try {
            return Long.parseLong(value);
        } catch (NumberFormatException e) {
            return 0;
        }
    }
}
