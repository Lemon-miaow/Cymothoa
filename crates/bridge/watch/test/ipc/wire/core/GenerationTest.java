package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;

final class GenerationTest {
    private GenerationTest() {}

    static void run() {
        String first = Generation.next();
        check(Generation.isCurrent(first), "first attach is current");
        check(!Generation.loginTried(), "new process has tried no login");
        String second = Generation.next();
        check(!Generation.isCurrent(first) && Generation.isCurrent(second), "re-attach replaces the first");
        check(!Generation.loginTried(), "re-attach alone is no login");
        Generation.markLoginTried();
        Generation.markLoginTried();
        check(Generation.loginTried(), "login mark is kept");
        check(Generation.isCurrent(second), "login mark leaves the attach current");
        String third = Generation.next();
        check(Generation.loginTried(), "login mark survives a re-attach");
        check(!Generation.isCurrent(second) && Generation.isCurrent(third), "marked re-attach replaces the second");
        equal(3, new java.util.HashSet<>(java.util.Arrays.asList(first, second, third)).size(), "attaches stay distinct");
    }
}
