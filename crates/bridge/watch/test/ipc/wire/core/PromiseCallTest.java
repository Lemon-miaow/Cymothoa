package ipc.wire.core;

import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

final class PromiseCallTest {
    public interface Promise {
        void Done(Object ticket);

        void Failed(Object error);

        void Timeout(Object error);
    }

    public static final class Error {
        public int getType() {
            return -1004;
        }

        public String getMessage() {
            return "need password";
        }
    }

    private PromiseCallTest() {}

    static void run() throws Exception {
        PromiseCall cached = new PromiseCall("pskey fetch");
        cached.promise(Promise.class);
        equal("ticket", cached.await("ticket", 10), "a returned value answers without waiting for the promise");

        PromiseCall refreshed = new PromiseCall("pskey fetch");
        Promise later = (Promise) refreshed.promise(Promise.class);
        new Thread(() -> later.Done("fresh")).start();
        equal("fresh", refreshed.await(null, 2000), "a null return waits for Done");

        PromiseCall failed = new PromiseCall("pskey fetch");
        ((Promise) failed.promise(Promise.class)).Failed(new Error());
        raises(HostException.class, "pskey fetch Failed: -1004 need password", () -> failed.await(null, 1000),
                "Failed carries the host error type and message");

        PromiseCall expired = new PromiseCall("pskey fetch");
        ((Promise) expired.promise(Promise.class)).Timeout(null);
        raises(HostException.class, "pskey fetch Timeout", () -> expired.await(null, 1000), "Timeout is a failure");

        PromiseCall silent = new PromiseCall("pskey fetch");
        silent.promise(Promise.class);
        raises(HostException.class, "did not answer within 20 ms", () -> silent.await(null, 20),
                "a promise that never fires times out");
    }
}
