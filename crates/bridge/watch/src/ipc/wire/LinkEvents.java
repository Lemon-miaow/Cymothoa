package ipc.wire;

import ipc.wire.core.ProxyHandler;

/** Handles the client's own connection callbacks, whose method names are obfuscated. */
final class LinkEvents extends ProxyHandler {
    private static final String ALL_FAILED = "a";
    private static final String CLOSED = "b";
    private static final String OPENED = "c";

    private final Bridge bridge;

    LinkEvents(Bridge bridge) {
        this.bridge = bridge;
    }

    @Override
    protected void handle(String method, Object[] args) {
        switch (method) {
            case ALL_FAILED:
            case CLOSED: bridge.onLink(false); break;
            case OPENED: bridge.onLink(true); break;
            default: break;
        }
    }
}
