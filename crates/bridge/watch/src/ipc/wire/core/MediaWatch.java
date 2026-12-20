package ipc.wire.core;

import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;

/** Matches rich media download completions against pending download requests. */
public final class MediaWatch {
    private final List<Waiter> waiters = new ArrayList<>();

    public synchronized CompletableFuture<Map<String, Object>> expect(String msgId, String elementId, long downloadType)
            throws HostException {
        Waiter w = new Waiter(id(msgId, "msgId"), id(elementId, "elementId"), downloadType);
        waiters.add(w);
        return w.future;
    }

    public synchronized void forget(CompletableFuture<?> future) {
        waiters.removeIf(w -> w.future == future);
    }

    public synchronized boolean idle() {
        return waiters.isEmpty();
    }

    public synchronized void offer(Map<String, Object> info) {
        Iterator<Waiter> it = waiters.iterator();
        while (it.hasNext()) {
            Waiter w = it.next();
            if (!w.matches(info)) {
                continue;
            }
            it.remove();
            long code = Trees.number(info, "fileErrCode", 0);
            if (code == 0) {
                w.future.complete(info);
            } else {
                String detail = Trees.string(info, "fileErrMsg");
                w.future.completeExceptionally(new HostException(
                        "rich media download failed: " + (detail.isEmpty() ? String.valueOf(code) : detail)));
            }
        }
    }

    // Engine ids are unsigned decimals while host longs print signed, so both forms name the same id.
    static long id(String text, String what) throws HostException {
        try {
            return text.startsWith("-") ? Long.parseLong(text) : Long.parseUnsignedLong(text);
        } catch (NumberFormatException e) {
            throw new HostException("bad " + what + ": " + text);
        }
    }

    private static final class Waiter {
        final long msgId;
        final long elementId;
        final long downloadType;
        final CompletableFuture<Map<String, Object>> future = new CompletableFuture<>();

        Waiter(long msgId, long elementId, long downloadType) {
            this.msgId = msgId;
            this.elementId = elementId;
            this.downloadType = downloadType;
        }

        boolean matches(Map<String, Object> info) {
            try {
                return id(Trees.string(info, "msgId"), "msgId") == msgId
                        && id(Trees.string(info, "msgElementId"), "msgElementId") == elementId
                        && Trees.number(info, "fileDownType", -1) == downloadType;
            } catch (HostException e) {
                return false;
            }
        }
    }
}
