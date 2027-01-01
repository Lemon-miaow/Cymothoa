package ipc.wire.core;

import java.util.Objects;

public final class CoreTest {
    interface Suite {
        void run() throws Exception;
    }

    interface Action {
        void run() throws Exception;
    }

    private static int passed;
    private static int failed;

    private CoreTest() {}

    public static void main(String[] args) {
        suite("json", JsonTest::run);
        suite("marshal", MarshalTest::run);
        suite("frames", FrameTest::run);
        suite("host call", HostCallTest::run);
        suite("send watch", SendWatchTest::run);
        suite("value watch", ValueWatchTest::run);
        suite("qr login", QrLoginTest::run);
        suite("file relay", FileRelayTest::run);
        suite("media watch", MediaWatchTest::run);
        suite("outbound media", OutboundMediaTest::run);
        suite("push watch", PushWatchTest::run);
        suite("promise call", PromiseCallTest::run);
        suite("generation", GenerationTest::run);
        System.out.println(passed + " checks passed, " + failed + " failed");
        if (failed > 0) {
            System.exit(1);
        }
    }

    private static void suite(String name, Suite suite) {
        try {
            suite.run();
        } catch (Throwable t) {
            fail(name + " crashed: " + t);
            t.printStackTrace(System.out);
        }
    }

    static void check(boolean condition, String what) {
        if (condition) {
            passed++;
        } else {
            fail(what);
        }
    }

    static void equal(Object expected, Object actual, String what) {
        check(Objects.equals(expected, actual), what + ": expected <" + expected + "> got <" + actual + ">");
    }

    static void raises(Class<? extends Throwable> type, String fragment, Action action, String what) {
        try {
            action.run();
            fail(what + ": nothing thrown");
        } catch (Throwable t) {
            boolean ok = type.isInstance(t) && (fragment == null || String.valueOf(t.getMessage()).contains(fragment));
            check(ok, what + ": got " + t);
        }
    }

    private static void fail(String what) {
        failed++;
        System.out.println("FAIL " + what);
    }
}
