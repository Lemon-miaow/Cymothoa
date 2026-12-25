package ipc.wire.core;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;

/** Remembers the latest pushed value and wakes everyone waiting for the next one. */
public final class ValueWatch<T> {
    private final List<CompletableFuture<T>> waiters = new ArrayList<>();
    private T latest;

    public synchronized CompletableFuture<T> next() {
        CompletableFuture<T> f = new CompletableFuture<>();
        waiters.add(f);
        return f;
    }

    public synchronized void forget(CompletableFuture<T> f) {
        waiters.remove(f);
    }

    public synchronized T latest() {
        return latest;
    }

    public synchronized void reset() {
        latest = null;
    }

    public synchronized void publish(T value) {
        latest = value;
        for (CompletableFuture<T> f : waiters) {
            f.complete(value);
        }
        waiters.clear();
    }
}
