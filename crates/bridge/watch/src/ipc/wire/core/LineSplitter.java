package ipc.wire.core;

import java.nio.charset.StandardCharsets;
import java.util.Arrays;

/** Splits a byte stream into UTF-8 lines and rejects any line longer than the limit. */
public final class LineSplitter {
    public interface Sink {
        void line(String line);
    }

    private final int maxBytes;
    private byte[] buf = new byte[8192];
    private int len;

    public LineSplitter(int maxBytes) {
        this.maxBytes = maxBytes;
    }

    /** Returns false once a pending line exceeds the limit; the stream must then be dropped. */
    public boolean feed(byte[] data, int off, int count, Sink sink) {
        for (int i = off; i < off + count; i++) {
            byte b = data[i];
            if (b == '\n') {
                flush(sink);
                continue;
            }
            if (len == maxBytes) {
                len = 0;
                return false;
            }
            append(b);
        }
        return true;
    }

    private void flush(Sink sink) {
        if (len > 0) {
            sink.line(new String(buf, 0, len, StandardCharsets.UTF_8));
        }
        len = 0;
    }

    private void append(byte b) {
        if (len == buf.length) {
            buf = Arrays.copyOf(buf, Math.min(maxBytes, buf.length * 2));
        }
        buf[len++] = b;
    }
}
