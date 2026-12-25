package ipc.wire.core;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.nio.file.Files;
import java.nio.file.LinkOption;
import java.util.Base64;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.UUID;

/** Moves file bytes across the bridge in chunks, keeping uploads inside one directory. */
public final class FileRelay {
    public static final int MAX_CHUNK_BYTES = 1024 * 1024;
    private static final long STALE_UPLOAD_MS = 60 * 60 * 1000L;
    private static final long MAX_STORED_BYTES = 1024L * 1024 * 1024;
    private static final int MAX_EXT_CHARS = 8;

    private final File uploads;
    private final long maxStoredBytes;

    public FileRelay(File uploads) {
        this(uploads, MAX_STORED_BYTES);
    }

    FileRelay(File uploads, long maxStoredBytes) {
        this.uploads = uploads;
        this.maxStoredBytes = maxStoredBytes;
    }

    public Map<String, Object> read(String path, long offset, long length) throws IOException, HostException {
        File file = new File(path);
        if (!Files.isRegularFile(file.toPath(), LinkOption.NOFOLLOW_LINKS)) {
            throw new HostException("not a regular file: " + path);
        }
        try (RandomAccessFile in = new RandomAccessFile(file, "r")) {
            long size = in.length();
            if (offset < 0 || offset > size) {
                throw new HostException("read offset " + offset + " outside " + size + " bytes");
            }
            byte[] chunk = new byte[(int) Math.max(0, Math.min(Math.min(length, MAX_CHUNK_BYTES), size - offset))];
            in.seek(offset);
            in.readFully(chunk);
            Map<String, Object> out = new LinkedHashMap<>();
            out.put("data", Base64.getEncoder().encodeToString(chunk));
            out.put("size", size);
            return out;
        }
    }

    /** Appends to an upload, starting a new one when the path is empty and dropping it when a chunk fails. */
    public synchronized Map<String, Object> write(String path, String ext, long offset, byte[] data, long nowMs)
            throws IOException, HostException {
        File file = path.isEmpty() && offset == 0 ? create(ext, nowMs) : owned(path);
        try {
            append(file, offset, data);
        } catch (IOException | HostException e) {
            file.delete();
            throw e;
        }
        return Collections.singletonMap("path", file.getPath());
    }

    private void append(File file, long offset, byte[] data) throws IOException, HostException {
        if (file.length() != offset) {
            throw new HostException("upload offset " + offset + " does not match " + file.length() + " bytes");
        }
        if (storedBytes() + data.length > maxStoredBytes) {
            throw new HostException("uploads held for the host would exceed " + maxStoredBytes + " bytes");
        }
        try (FileOutputStream out = new FileOutputStream(file, true)) {
            out.write(data);
        }
    }

    private long storedBytes() {
        File[] files = uploads.listFiles();
        long total = 0;
        for (File f : files == null ? new File[0] : files) {
            total += f.length();
        }
        return total;
    }

    public boolean owns(String path) {
        try {
            owned(path);
            return true;
        } catch (IOException | HostException e) {
            return false;
        }
    }

    /** Discards every upload whose path appears anywhere in a JSON tree. */
    public void discard(Object tree) {
        if (tree instanceof Map) {
            ((Map<?, ?>) tree).values().forEach(this::discard);
        } else if (tree instanceof List) {
            ((List<?>) tree).forEach(this::discard);
        } else if (tree instanceof String && ((String) tree).contains(uploads.getName())) {
            delete((String) tree);
        }
    }

    private void delete(String path) {
        try {
            owned(path).delete();
        } catch (IOException | HostException ignored) {
        }
    }

    private File create(String ext, long nowMs) throws IOException {
        Files.createDirectories(uploads.toPath());
        purge(nowMs);
        File file = new File(uploads.getCanonicalFile(), UUID.randomUUID() + "." + safeExt(ext));
        if (!file.createNewFile()) {
            throw new IOException("upload name taken: " + file);
        }
        return file;
    }

    private void purge(long nowMs) {
        File[] files = uploads.listFiles();
        if (files == null) {
            return;
        }
        for (File f : files) {
            if (nowMs - f.lastModified() > STALE_UPLOAD_MS) {
                f.delete();
            }
        }
    }

    private File owned(String path) throws IOException, HostException {
        File file = new File(path).getCanonicalFile();
        if (!uploads.getCanonicalFile().equals(file.getParentFile()) || !file.isFile()) {
            throw new HostException("not a bridge upload: " + path);
        }
        return file;
    }

    static String safeExt(String ext) {
        boolean ok = !ext.isEmpty() && ext.length() <= MAX_EXT_CHARS;
        for (int i = 0; ok && i < ext.length(); i++) {
            char c = ext.charAt(i);
            ok = c < 128 && Character.isLetterOrDigit(c);
        }
        return ok ? ext.toLowerCase(Locale.ROOT) : "bin";
    }
}
