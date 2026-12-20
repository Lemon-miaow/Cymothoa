package ipc.wire.core;

import static ipc.wire.core.CoreTest.equal;

final class PushWatchTest {
    private PushWatchTest() {}

    static void run() throws Exception {
        PushWatch<String> watch = new PushWatch<>();
        watch.publish("before");
        try (PushWatch<String>.Subscription pushes = watch.subscribe()) {
            watch.publish("other");
            watch.publish("wanted");
            equal("wanted", pushes.await(v -> v.startsWith("w"), 1000), "first accepted push after subscribing");
            equal(null, pushes.await(v -> true, 20), "earlier pushes never delivered, then timeout");
        }
        PushWatch<String>.Subscription closed = watch.subscribe();
        closed.close();
        watch.publish("late");
        equal(null, closed.await(v -> true, 20), "closed subscription receives nothing");
    }
}
