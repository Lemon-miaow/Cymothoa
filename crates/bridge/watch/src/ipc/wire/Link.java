package ipc.wire;

import android.net.LocalSocket;
import android.net.LocalSocketAddress;

import ipc.wire.core.Frames;
import ipc.wire.core.LineSplitter;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.function.Supplier;

/** NDJSON session over the engine socket with reconnect, replay and a single writer thread. */
final class Link {
    private static final long MIN_BACKOFF_MS = 500;
    private static final long MAX_BACKOFF_MS = 5000;
    private static final int OUTBOX_CAPACITY = 4096;
    private static final int READ_CHUNK = 64 * 1024;

    interface Peer {
        List<String> replay();

        void onLine(String line, long connection);

        boolean isCurrent();
    }

    private final String path;
    private final Peer peer;
    private final BlockingQueue<Supplier<byte[]>> outbox = new LinkedBlockingQueue<>(OUTBOX_CAPACITY);
    // Guards the replay snapshot and the open flip against send, so no event slips between them.
    private final Object gate = new Object();
    private long connection;
    private volatile boolean open;
    private volatile boolean closed;
    private volatile LocalSocket socket;

    Link(String path, Peer peer) {
        this.path = path;
        this.peer = peer;
    }

    void start() {
        Daemons.thread("ipc-wire-link", this::run).start();
    }

    /** Queues a lazily encoded line; frames produced while disconnected are dropped. */
    void send(Supplier<byte[]> line) {
        synchronized (gate) {
            if (open) {
                outbox.offer(line);
            }
        }
    }

    /** Queues a reply only for the connection that asked, since every engine numbers its calls from 1. */
    void reply(long asked, byte[] line) {
        synchronized (gate) {
            if (open && asked == connection) {
                outbox.offer(() -> line);
            }
        }
    }

    void close() {
        closed = true;
        open = false;
        closeQuietly(socket);
    }

    private void run() {
        long backoff = MIN_BACKOFF_MS;
        while (!closed && peer.isCurrent()) {
            LocalSocket s = connect();
            if (s != null) {
                backoff = MIN_BACKOFF_MS;
                serve(s);
            }
            if (closed || !sleep(backoff)) {
                return;
            }
            backoff = s == null ? Math.min(backoff * 2, MAX_BACKOFF_MS) : backoff;
        }
    }

    private LocalSocket connect() {
        LocalSocket s = new LocalSocket();
        try {
            s.connect(new LocalSocketAddress(path, LocalSocketAddress.Namespace.FILESYSTEM));
            return s;
        } catch (IOException e) {
            closeQuietly(s);
            return null;
        }
    }

    private void serve(LocalSocket s) {
        socket = s;
        if (closed) {
            closeQuietly(s);
            return;
        }
        long current;
        synchronized (gate) {
            current = ++connection;
            outbox.clear();
            for (String line : peer.replay()) {
                outbox.offer(() -> Frames.encodeLine(line));
            }
            open = true;
        }
        Thread writer = Daemons.thread("ipc-wire-out", () -> drain(s));
        writer.start();
        read(s, current);
        open = false;
        closeQuietly(s);
        writer.interrupt();
        join(writer);
    }

    private void read(LocalSocket s, long current) {
        LineSplitter splitter = new LineSplitter(Frames.MAX_LINE_BYTES);
        byte[] chunk = new byte[READ_CHUNK];
        try {
            InputStream in = s.getInputStream();
            int n;
            while ((n = in.read(chunk)) > 0) {
                if (!splitter.feed(chunk, 0, n, line -> peer.onLine(line, current))) {
                    return;
                }
            }
        } catch (IOException ignored) {
        }
    }

    private void drain(LocalSocket s) {
        try {
            OutputStream out = s.getOutputStream();
            while (open) {
                byte[] line = encode(outbox.take());
                if (line != null) {
                    out.write(line);
                }
            }
        } catch (InterruptedException | IOException e) {
            closeQuietly(s);
        }
    }

    private static byte[] encode(Supplier<byte[]> line) {
        try {
            return line.get();
        } catch (RuntimeException e) {
            return null;
        }
    }

    private static boolean sleep(long ms) {
        try {
            Thread.sleep(ms);
            return true;
        } catch (InterruptedException e) {
            return false;
        }
    }

    private static void join(Thread t) {
        try {
            t.join(MAX_BACKOFF_MS);
        } catch (InterruptedException ignored) {
        }
    }

    private static void closeQuietly(LocalSocket s) {
        if (s == null) {
            return;
        }
        try {
            s.shutdownInput();
        } catch (IOException | RuntimeException ignored) {
        }
        try {
            s.close();
        } catch (IOException ignored) {
        }
    }
}
