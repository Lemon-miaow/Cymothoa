package ipc.wire.core;

import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.function.Predicate;

/** Matches rich media download completions against pending download requests. */
public final class MediaWatch {
    private final List<Waiter> waiters = new ArrayList<>();

    public synchronized CompletableFuture<Map<String, Object>> expect(String msgId, String elementId, long downloadType)
            throws HostException {
        long message = id(msgId, "msgId");
        long element = id(elementId, "elementId");
        return add(info -> isElement(info, message, element, downloadType));
    }

    /** Waits for a group file, which no message carries, by the model id the kernel lists it under. */
    public synchronized CompletableFuture<Map<String, Object>> expectModel(String fileModelId) {
        return add(info -> fileModelId.equals(Trees.string(Trees.object(info, "commonFileInfo"), "fileModelId")));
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
            if (!w.accept.test(info)) {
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

    private static boolean isElement(Map<String, Object> info, long msgId, long elementId, long downloadType) {
        try {
            return id(Trees.string(info, "msgId"), "msgId") == msgId
                    && id(Trees.string(info, "msgElementId"), "msgElementId") == elementId
                    && Trees.number(info, "fileDownType", -1) == downloadType;
        } catch (HostException e) {
            return false;
        }
    }

    private CompletableFuture<Map<String, Object>> add(Predicate<Map<String, Object>> accept) {
        Waiter w = new Waiter(accept);
        waiters.add(w);
        return w.future;
    }

    private static final class Waiter {
        final Predicate<Map<String, Object>> accept;
        final CompletableFuture<Map<String, Object>> future = new CompletableFuture<>();

        Waiter(Predicate<Map<String, Object>> accept) {
            this.accept = accept;
        }
    }
}
