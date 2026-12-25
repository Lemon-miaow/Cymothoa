package ipc.wire.core;

public final class HostException extends Exception {
    private static final long serialVersionUID = 1L;

    private final boolean unsupported;

    public HostException(String message) {
        this(message, false);
    }

    private HostException(String message, boolean unsupported) {
        super(message);
        this.unsupported = unsupported;
    }

    public static HostException unsupported(String what) {
        return new HostException(what + " is not supported by the watch host", true);
    }

    public static HostException unsupported(String what, String reason) {
        return new HostException(what + " is not supported by the watch host: " + reason, true);
    }

    public static HostException unavailable(String label) {
        return new HostException("host method unavailable: " + label, true);
    }

    public boolean isUnsupported() {
        return unsupported;
    }
}
