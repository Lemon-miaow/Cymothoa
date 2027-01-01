package ipc.wire;

import ipc.wire.core.Generation;

/** Called by the native agent on the host main thread once the dex is loaded. */
public final class Entry {
    private Entry() {}

    public static void start(String sockPath) {
        try {
            String generation = Generation.next();
            ClassLoader hostLoader = Entry.class.getClassLoader().getParent();
            Daemons.thread("ipc-wire", () -> Bridge.launch(sockPath, generation, hostLoader)).start();
        } catch (Throwable ignored) {
        }
    }
}
