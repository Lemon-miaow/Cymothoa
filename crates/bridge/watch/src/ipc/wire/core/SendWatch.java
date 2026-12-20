package ipc.wire.core;

import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

/** Matches message update records against pending send and multi-forward confirmations. */
public final class SendWatch {
    private static final int STATUS_FAILED = 0;
    private static final int STATUS_SENT = 2;
    private static final int ELEMENT_MULTI_FORWARD = 16;
    private static final String MULTI_MSG_ARK = "com.tencent.multimsg";

    private final List<Waiter> waiters = new ArrayList<>();

    public synchronized CompletableFuture<Map<String, Object>> expectSend(String msgId) {
        return add(false, msgId);
    }

    /** Waits for a multi-forward card that {@code selfUid} posted into {@code peerUid}. */
    public synchronized CompletableFuture<Map<String, Object>> expectForward(String peerUid, String selfUid) {
        return add(true, forwardKey(peerUid, selfUid));
    }

    public synchronized void forget(CompletableFuture<?> future) {
        waiters.removeIf(w -> w.future == future);
    }

    public synchronized boolean idle() {
        return waiters.isEmpty();
    }

    public synchronized void offer(Map<String, Object> record) {
        int status = (int) Trees.number(record, "sendStatus", -1);
        if (status == STATUS_SENT && isMultiForward(record)) {
            Waiter w = take(true, forwardKey(Trees.string(record, "peerUid"), Trees.string(record, "senderUid")));
            if (w != null) {
                w.future.complete(record);
            }
        }
        if (status != STATUS_SENT && status != STATUS_FAILED) {
            return;
        }
        Waiter w = take(false, Trees.string(record, "msgId"));
        if (w == null) {
            return;
        }
        if (status == STATUS_SENT) {
            w.future.complete(record);
        } else {
            w.future.completeExceptionally(new HostException("send failed with sendStatus=" + status));
        }
    }

    private static String forwardKey(String peerUid, String senderUid) {
        return peerUid + '\n' + senderUid;
    }

    static boolean isMultiForward(Map<String, Object> record) {
        for (Object item : Trees.list(record, "elements")) {
            Map<String, Object> el = Trees.object(item);
            boolean resource = Trees.number(el, "elementType", -1) == ELEMENT_MULTI_FORWARD
                    && !Trees.string(Trees.object(el, "multiForwardMsgElement"), "resId").isEmpty();
            String ark = Trees.string(Trees.object(el, "arkElement"), "bytesData");
            if (resource || ark.contains(MULTI_MSG_ARK)) {
                return true;
            }
        }
        return false;
    }

    private CompletableFuture<Map<String, Object>> add(boolean forward, String key) {
        Waiter w = new Waiter(forward, key);
        waiters.add(w);
        return w.future;
    }

    private Waiter take(boolean forward, String key) {
        Iterator<Waiter> it = waiters.iterator();
        while (it.hasNext()) {
            Waiter w = it.next();
            if (w.forward == forward && w.key.equals(key)) {
                it.remove();
                return w;
            }
        }
        return null;
    }

    private static final class Waiter {
        final boolean forward;
        final String key;
        final CompletableFuture<Map<String, Object>> future = new CompletableFuture<>();

        Waiter(boolean forward, String key) {
            this.forward = forward;
            this.key = key;
        }
    }
}
