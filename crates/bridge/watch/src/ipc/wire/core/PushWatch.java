package ipc.wire.core;

import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.function.Predicate;

/** Lets a caller collect the host pushes that arrive after it starts listening. */
public final class PushWatch<T> {
    private final List<BlockingQueue<T>> queues = new CopyOnWriteArrayList<>();

    public Subscription subscribe() {
        return new Subscription();
    }

    public void publish(T value) {
        for (BlockingQueue<T> q : queues) {
            q.offer(value);
        }
    }

    public final class Subscription implements AutoCloseable {
        private final BlockingQueue<T> queue = new LinkedBlockingQueue<>();

        Subscription() {
            queues.add(queue);
        }

        /** Returns the first accepted push within the timeout, or null. */
        public T await(Predicate<T> accept, long timeoutMs) throws InterruptedException {
            long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs);
            for (long left = timeoutMs; left > 0; left = TimeUnit.NANOSECONDS.toMillis(deadline - System.nanoTime())) {
                T value = queue.poll(left, TimeUnit.MILLISECONDS);
                if (value != null && accept.test(value)) {
                    return value;
                }
            }
            return null;
        }

        @Override
        public void close() {
            queues.remove(queue);
        }
    }
}
