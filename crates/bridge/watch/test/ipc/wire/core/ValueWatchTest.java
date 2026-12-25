package ipc.wire.core;

import static ipc.wire.core.CoreTest.equal;

final class ValueWatchTest {
    private ValueWatchTest() {}

    static void run() {
        ValueWatch<String> groups = new ValueWatch<>();
        groups.publish("groups of the first account");
        groups.reset();
        equal(null, groups.latest(), "reset forgets the pushed value");
        groups.publish("groups of the second account");
        equal("groups of the second account", groups.latest(), "later pushes are remembered");
    }
}
