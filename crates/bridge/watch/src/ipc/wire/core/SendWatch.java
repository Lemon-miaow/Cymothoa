package ipc.wire.core;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/** Matches message update records against pending send and multi-forward confirmations. */
public final class SendWatch {
    private static final int STATUS_FAILED = 0;
    private static final int STATUS_SENT = 2;
    private static final int ELEMENT_MULTI_FORWARD = 16;
    private static final int CLAIMED_IDS = 256;
    private static final String MULTI_MSG_ARK = "com.tencent.multimsg";

    private final List<Waiter> waiters = new ArrayList<>();
    // The host repeats updates, so an id that belonged to one request must never confirm a later forward.
    private final ArrayDeque<String> claimed = new ArrayDeque<>();

    public synchronized CompletableFuture<Map<String, Object>> expectSend(String msgId) {
        claim(msgId);
        return add(new Waiter(msgId, null));
    }

    /** Waits for the chat's earlier forward to settle, then watches for the card {@code selfUid} posts there. */
    public synchronized CompletableFuture<Map<String, Object>> expectForward(
            String peerUid, String selfUid, long sinceSec, long turnWaitMs) throws HostException, InterruptedException {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(turnWaitMs);
        while (forwardPending(peerUid)) {
            long left = TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime());
            if (left <= 0) {
                throw new HostException("another forward to this chat is still awaiting confirmation");
            }
            wait(left);
        }
        return add(new Waiter(null, new Card(peerUid, selfUid, sinceSec)));
    }

    public synchronized void forget(CompletableFuture<?> future) {
        waiters.removeIf(w -> w.future == future);
        notifyAll();
    }

    public synchronized boolean idle() {
        return waiters.isEmpty();
    }

    public synchronized void offer(Map<String, Object> record) {
        int status = (int) Trees.number(record, "sendStatus", -1);
        Waiter w = waiting(record);
        if (w == null || (status != STATUS_SENT && status != STATUS_FAILED)) {
            return;
        }
        waiters.remove(w);
        if (status == STATUS_SENT) {
            w.future.complete(record);
        } else {
            w.future.completeExceptionally(new HostException("send failed with sendStatus=" + status));
        }
    }

    // A forward learns its message id from the first new card and follows only that id afterwards.
    private Waiter waiting(Map<String, Object> record) {
        String msgId = Trees.string(record, "msgId");
        for (Waiter w : waiters) {
            if (msgId.equals(w.msgId)) {
                return w;
            }
        }
        if (claimed.contains(msgId) || !isMultiForward(record)) {
            return null;
        }
        for (Waiter w : waiters) {
            if (w.msgId == null && w.card.matches(record)) {
                w.msgId = msgId;
                claim(msgId);
                return w;
            }
        }
        return null;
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

    private CompletableFuture<Map<String, Object>> add(Waiter w) {
        waiters.add(w);
        return w.future;
    }

    private void claim(String msgId) {
        if (claimed.size() == CLAIMED_IDS) {
            claimed.removeFirst();
        }
        claimed.addLast(msgId);
    }

    private boolean forwardPending(String peerUid) {
        for (Waiter w : waiters) {
            if (w.card != null && w.card.peerUid.equals(peerUid)) {
                return true;
            }
        }
        return false;
    }

    /** The forward card a request expects to appear, told apart from older ones by its message time. */
    private static final class Card {
        final String peerUid;
        final String senderUid;
        final long sinceSec;

        Card(String peerUid, String senderUid, long sinceSec) {
            this.peerUid = peerUid;
            this.senderUid = senderUid;
            this.sinceSec = sinceSec;
        }

        boolean matches(Map<String, Object> record) {
            return peerUid.equals(Trees.string(record, "peerUid"))
                    && Trees.string(record, "senderUid").equals(senderUid)
                    && Trees.number(record, "msgTime", 0) >= sinceSec;
        }
    }

    private static final class Waiter {
        final Card card;
        final CompletableFuture<Map<String, Object>> future = new CompletableFuture<>();
        String msgId;

        Waiter(String msgId, Card card) {
            this.msgId = msgId;
            this.card = card;
        }
    }
}
