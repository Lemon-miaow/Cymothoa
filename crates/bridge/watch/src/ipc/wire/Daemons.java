package ipc.wire;

import java.util.concurrent.ThreadFactory;
import java.util.concurrent.atomic.AtomicInteger;

final class Daemons {
    private Daemons() {}

    static Thread thread(String name, Runnable body) {
        Thread t = new Thread(body, name);
        t.setDaemon(true);
        return t;
    }

    static ThreadFactory factory(String prefix) {
        AtomicInteger seq = new AtomicInteger();
        return body -> thread(prefix + "-" + seq.incrementAndGet(), body);
    }
}
