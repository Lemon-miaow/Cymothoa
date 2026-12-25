package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.Arrays;
import java.util.Base64;
import java.util.Collections;
import java.util.Map;

final class FileRelayTest {
    private static final long NOW = 1_700_000_000_000L;
    private static final long HOUR_MS = 60 * 60 * 1000L;

    private FileRelayTest() {}

    static void run() throws Exception {
        File root = Files.createTempDirectory("relay").toFile();
        try {
            appendsChunksToOneUpload(root);
            rejectsOutOfOrderChunks(root);
            capsTheStoredTotal(root);
            refusesPathsOutsideUploads(root);
            readsInBoundedChunks(root);
            refusesSymlinkedReads(root);
            purgesStaleUploadsOnNewOnes(root);
            discardsOnlyUploads(root);
            sanitizesExtensions();
        } finally {
            delete(root);
        }
    }

    private static FileRelay relay(File root, String name) {
        return new FileRelay(new File(root, name));
    }

    private static void appendsChunksToOneUpload(File root) throws Exception {
        FileRelay relay = relay(root, "append");
        String path = path(relay.write("", "PNG", 0, bytes("ab"), NOW));
        equal(path, path(relay.write(path, "png", 2, bytes("cd"), NOW)), "later chunks keep the path");
        equal("abcd", new String(Files.readAllBytes(new File(path).toPath()), StandardCharsets.UTF_8), "chunks joined");
        check(path.endsWith(".png"), "lowercased extension: " + path);
        check(relay.owns(path), "upload owned");
    }

    private static void rejectsOutOfOrderChunks(File root) throws Exception {
        FileRelay relay = relay(root, "order");
        String overlapped = path(relay.write("", "bin", 0, bytes("abc"), NOW));
        raises(HostException.class, "offset", () -> relay.write(overlapped, "bin", 2, bytes("x"), NOW), "overlapping chunk");
        String gapped = path(relay.write("", "bin", 0, bytes("abc"), NOW));
        raises(HostException.class, "offset", () -> relay.write(gapped, "bin", 4, bytes("x"), NOW), "gap");
        raises(HostException.class, "upload", () -> relay.write("", "bin", 1, bytes("x"), NOW), "new upload past zero");
        equal(0, new File(root, "order").list().length, "broken uploads dropped");
    }

    private static void capsTheStoredTotal(File root) throws Exception {
        File dir = new File(root, "cap");
        FileRelay relay = new FileRelay(dir, 5);
        String first = path(relay.write("", "bin", 0, bytes("abc"), NOW));
        raises(HostException.class, "exceed", () -> relay.write("", "bin", 0, bytes("def"), NOW), "second upload over the cap");
        equal(1, dir.list().length, "refused upload leaves no file");
        raises(HostException.class, "exceed", () -> relay.write(first, "bin", 3, bytes("def"), NOW), "chunk over the cap");
        equal(0, dir.list().length, "partial upload dropped");
        String full = path(relay.write("", "bin", 0, bytes("abcde"), NOW));
        equal(5L, new File(full).length(), "freed space is usable up to the cap");
    }

    private static void refusesPathsOutsideUploads(File root) throws Exception {
        FileRelay relay = relay(root, "confine");
        File outside = new File(root, "outside.bin");
        Files.write(outside.toPath(), bytes("x"));
        raises(HostException.class, "upload", () -> relay.write(outside.getPath(), "bin", 1, bytes("y"), NOW),
                "foreign file");
        String path = path(relay.write("", "bin", 0, bytes("x"), NOW));
        String escape = new File(path).getParent() + "/../outside.bin";
        raises(HostException.class, "upload", () -> relay.write(escape, "bin", 1, bytes("y"), NOW), "dot-dot escape");
        equal(1L, outside.length(), "foreign file untouched");
    }

    private static void readsInBoundedChunks(File root) throws Exception {
        FileRelay relay = relay(root, "read");
        File file = new File(root, "read.bin");
        byte[] content = new byte[FileRelay.MAX_CHUNK_BYTES + 10];
        Arrays.fill(content, (byte) 7);
        Files.write(file.toPath(), content);
        Map<String, Object> first = relay.read(file.getPath(), 0, Long.MAX_VALUE);
        equal((long) content.length, first.get("size"), "reports the whole size");
        equal(FileRelay.MAX_CHUNK_BYTES, data(first).length, "caps one chunk");
        equal(10, data(relay.read(file.getPath(), FileRelay.MAX_CHUNK_BYTES, 64)).length, "tail chunk");
        equal(0, data(relay.read(file.getPath(), content.length, 64)).length, "empty at the end");
        raises(HostException.class, "offset", () -> relay.read(file.getPath(), content.length + 1, 1), "past the end");
        raises(HostException.class, "regular", () -> relay.read(root.getPath(), 0, 1), "directory");
    }

    private static void refusesSymlinkedReads(File root) throws Exception {
        FileRelay relay = relay(root, "link");
        File target = new File(root, "target.bin");
        Files.write(target.toPath(), bytes("secret"));
        File link = new File(root, "link.bin");
        Files.createSymbolicLink(link.toPath(), target.toPath());
        raises(HostException.class, "regular", () -> relay.read(link.getPath(), 0, 6), "symlink");
    }

    private static void purgesStaleUploadsOnNewOnes(File root) throws Exception {
        FileRelay relay = relay(root, "purge");
        File stale = new File(path(relay.write("", "bin", 0, bytes("old"), NOW)));
        File fresh = new File(path(relay.write("", "bin", 0, bytes("new"), NOW)));
        check(stale.setLastModified(NOW - 2 * HOUR_MS), "backdate stale upload");
        check(fresh.setLastModified(NOW - HOUR_MS / 2), "backdate fresh upload");
        relay.write("", "bin", 0, bytes("next"), NOW);
        check(!stale.exists(), "stale upload purged");
        check(fresh.exists(), "recent upload kept");
    }

    private static void discardsOnlyUploads(File root) throws Exception {
        FileRelay relay = relay(root, "discard");
        File named = new File(path(relay.write("", "bin", 0, bytes("x"), NOW)));
        File unnamed = new File(path(relay.write("", "bin", 0, bytes("x"), NOW)));
        File other = new File(root, "discard-keep.bin");
        Files.write(other.toPath(), bytes("x"));
        relay.discard(Arrays.asList("10001",
                Collections.singletonMap("fileElement", Collections.singletonMap("filePath", named.getPath())),
                Collections.singletonMap("picElement", Collections.singletonMap("sourcePath", other.getPath()))));
        check(!named.exists(), "upload named by the call discarded");
        check(unnamed.exists(), "upload of another call kept");
        check(other.exists(), "foreign file kept");
        check(!relay.owns(other.getPath()), "foreign file not owned");
    }

    private static void sanitizesExtensions() {
        equal("jpg", FileRelay.safeExt("JPG"), "lowercase");
        equal("bin", FileRelay.safeExt(""), "empty");
        equal("bin", FileRelay.safeExt("../x"), "separator");
        equal("bin", FileRelay.safeExt("verylongext"), "too long");
        equal("bin", FileRelay.safeExt("jpé"), "non-ascii");
    }

    private static String path(Map<String, Object> reply) {
        return (String) reply.get("path");
    }

    private static byte[] data(Map<String, Object> reply) {
        return Base64.getDecoder().decode((String) reply.get("data"));
    }

    private static byte[] bytes(String s) {
        return s.getBytes(StandardCharsets.UTF_8);
    }

    private static void delete(File f) throws IOException {
        File[] children = f.listFiles();
        if (children != null) {
            for (File c : children) {
                delete(c);
            }
        }
        Files.deleteIfExists(f.toPath());
    }
}
