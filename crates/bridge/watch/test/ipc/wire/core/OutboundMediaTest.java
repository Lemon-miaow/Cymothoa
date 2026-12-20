package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

final class OutboundMediaTest {
    private static final long NOW = 1_700_000_000_000L;

    private OutboundMediaTest() {}

    static void run() throws Exception {
        File root = Files.createTempDirectory("outbound").toFile();
        try {
            picturesLandInOriginAndThumbPaths(root);
            voiceGetsTheWatchRecordingShape(root);
            videoThumbFollowsTheVideoKey(root);
            filesUploadFromTheRelayedCopy(root);
            refusesUnplaceableMedia(root);
            reusesPlacedCopies(root);
            passesOtherElementsThrough(root);
            readsLocalPathsByType();
        } finally {
            delete(root);
        }
    }

    private static void picturesLandInOriginAndThumbPaths(File root) throws Exception {
        Fixture f = new Fixture(root, "pic");
        String src = f.upload("jpg", "pixels");
        Map<String, Object> pic = new LinkedHashMap<>();
        pic.put("sourcePath", src);
        pic.put("fileName", "cat.jpg");
        pic.put("picSubType", 1);
        pic.put("picWidth", 4);
        Map<String, Object> out = inner(f.media.prepare(element(2, "picElement", pic)), "picElement");
        String origin = (String) out.get("sourcePath");
        equal("2/1/" + md5("pixels") + "/cat.jpg/1/0", f.kernel.requests.get(0), "origin request");
        equal("2/1/" + md5("pixels") + "/cat.jpg/2/720", f.kernel.requests.get(1), "thumb request");
        equal("pixels", read(origin), "origin copied");
        equal("pixels", read(f.kernel.path(f.kernel.requests.get(1))), "thumb copied");
        equal(md5("pixels"), out.get("md5HexStr"), "md5");
        equal(6L, out.get("fileSize"), "size");
        equal(true, out.get("original"), "original flag");
        equal(4, out.get("picWidth"), "engine fields kept");
        check(!new File(src).exists(), "upload discarded");
    }

    private static void voiceGetsTheWatchRecordingShape(File root) throws Exception {
        Fixture f = new Fixture(root, "ptt");
        String src = f.upload("silk", "\u0002#!SILK_V3");
        Map<String, Object> out = inner(f.media.prepare(element(4, "pttElement",
                Collections.<String, Object>singletonMap("filePath", src))), "pttElement");
        String placed = (String) out.get("filePath");
        equal("4/3/" + md5("\u0002#!SILK_V3") + "/" + new File(src).getName() + "/1/0", f.kernel.requests.get(0),
                "voice request");
        equal(new File(placed).getName(), out.get("fileName"), "name follows the placed file");
        equal(1L, out.get("duration"), "duration at least one second");
        equal(1, out.get("formatType"), "silk");
        equal(2, out.get("voiceType"), "voice type");
        check(!((List<?>) out.get("waveAmplitudes")).isEmpty(), "waveform present");
        check(!new File(src).exists(), "upload discarded");
        String amr = f.upload("amr", "#!AMR\n0000");
        Map<String, Object> amrOut = inner(f.media.prepare(element(4, "pttElement",
                Collections.<String, Object>singletonMap("filePath", amr))), "pttElement");
        equal(0, amrOut.get("formatType"), "amr");
    }

    private static void videoThumbFollowsTheVideoKey(File root) throws Exception {
        Fixture f = new Fixture(root, "video");
        String src = f.upload("mp4", "frames");
        String thumbSrc = f.upload("jpg", "poster");
        Map<String, Object> video = new LinkedHashMap<>();
        video.put("filePath", src);
        video.put("fileName", "clip.mp4");
        video.put("fileTime", 3);
        video.put("thumbPath", thumbSrc);
        Map<String, Object> out = inner(f.media.prepare(element(5, "videoElement", video)), "videoElement");
        String placed = (String) out.get("filePath");
        String placedName = new File(placed).getName();
        equal("5/0/" + md5("frames") + "/" + placedName + "/2/0", f.kernel.requests.get(1),
                "thumb keyed by the video md5 and placed name");
        Map<?, ?> thumbs = (Map<?, ?>) out.get("thumbPath");
        equal("poster", read((String) thumbs.get("0")), "thumb copied under key 0");
        equal(md5("poster"), out.get("thumbMd5"), "thumb md5");
        equal(6L, out.get("thumbSize"), "thumb size");
        equal(md5("frames"), out.get("videoMd5"), "video md5");
        equal(2, out.get("fileFormat"), "mp4 format");
        equal(3, out.get("fileTime"), "duration kept");
        check(!new File(src).exists() && !new File(thumbSrc).exists(), "uploads discarded");
    }

    private static void filesUploadFromTheRelayedCopy(File root) throws Exception {
        Fixture f = new Fixture(root, "file");
        String src = f.upload("pdf", "paper");
        Map<String, Object> file = new LinkedHashMap<>();
        file.put("filePath", src);
        file.put("fileName", "notes.pdf");
        file.put("folderId", "/root");
        Map<String, Object> out = inner(f.media.prepare(element(3, "fileElement", file)), "fileElement");
        equal(src, out.get("filePath"), "uploads from the relayed path");
        equal("notes.pdf", out.get("fileName"), "name kept");
        equal("/root", out.get("folderId"), "folder kept");
        equal(md5("paper"), out.get("fileMd5"), "md5");
        equal(5L, out.get("fileSize"), "size");
        check(f.kernel.requests.isEmpty(), "no send path needed");
        check(new File(src).exists(), "relayed copy kept for the upload");
    }

    private static void refusesUnplaceableMedia(File root) throws Exception {
        Fixture f = new Fixture(root, "refuse");
        raises(HostException.class, "sourcePath", () -> f.media.prepare(element(2, "picElement",
                Collections.<String, Object>emptyMap())), "missing source");
        f.kernel.blank = true;
        String src = f.upload("jpg", "x");
        raises(HostException.class, "send path", () -> f.media.prepare(element(2, "picElement",
                Collections.<String, Object>singletonMap("sourcePath", src))), "kernel without a path");
        check(new File(src).exists(), "upload kept when the send cannot be prepared");
    }

    private static void reusesPlacedCopies(File root) throws Exception {
        File src = new File(root, "reuse-src.bin");
        File dst = new File(root, "reuse/deep/dst.bin");
        Files.write(src.toPath(), bytes("same"));
        equal(dst.getPath(), OutboundMedia.place(src.getPath(), dst.getPath()), "first copy");
        check(dst.setLastModified(NOW), "stamp copy");
        OutboundMedia.place(src.getPath(), dst.getPath());
        equal(NOW, dst.lastModified(), "same-sized copy left alone");
        Files.write(src.toPath(), bytes("longer"));
        OutboundMedia.place(src.getPath(), dst.getPath());
        equal("longer", read(dst.getPath()), "different size replaced");
        equal(1, dst.getParentFile().list().length, "no partial files left");
    }

    private static void passesOtherElementsThrough(File root) throws Exception {
        Fixture f = new Fixture(root, "text");
        Map<String, Object> text = element(1, "textElement", Collections.<String, Object>singletonMap("content", "hi"));
        check(f.media.prepare(text) == text, "text untouched");
        check(!OutboundMedia.handles(1) && OutboundMedia.handles(2) && OutboundMedia.handles(5)
                && !OutboundMedia.handles(6), "media range");
    }

    private static void readsLocalPathsByType() {
        equal("/p", OutboundMedia.localPath(element(2, "picElement", Collections.<String, Object>singletonMap("sourcePath", "/p"))), "pic");
        equal("/f", OutboundMedia.localPath(element(3, "fileElement", Collections.<String, Object>singletonMap("filePath", "/f"))), "file");
        equal("/v", OutboundMedia.localPath(element(4, "pttElement", Collections.<String, Object>singletonMap("filePath", "/v"))), "ptt");
        equal("/m", OutboundMedia.localPath(element(5, "videoElement", Collections.<String, Object>singletonMap("filePath", "/m"))), "video");
        equal("", OutboundMedia.localPath(element(1, "textElement", Collections.<String, Object>emptyMap())), "text");
    }

    private static final class Fixture {
        final FileRelay relay;
        final FakeKernel kernel;
        final OutboundMedia media;

        Fixture(File root, String name) {
            relay = new FileRelay(new File(root, name + "-uploads"));
            kernel = new FakeKernel(new File(root, name + "-kernel"));
            media = new OutboundMedia(kernel, relay);
        }

        String upload(String ext, String content) throws Exception {
            return (String) relay.write("", ext, 0, bytes(content), NOW).get("path");
        }
    }

    private static final class FakeKernel implements OutboundMedia.Kernel {
        final File root;
        final List<String> requests = new ArrayList<>();
        boolean blank;

        FakeKernel(File root) {
            this.root = root;
        }

        @Override
        public String fileMd5(String path) throws Exception {
            return md5(read(path));
        }

        @Override
        public String sendPath(int elementType, int subType, String md5, String fileName, int downloadType,
                int thumbSize) {
            String key = elementType + "/" + subType + "/" + md5 + "/" + fileName + "/" + downloadType + "/" + thumbSize;
            requests.add(key);
            return blank ? "" : path(key);
        }

        String path(String key) {
            return new File(root, key.replace('/', '_')).getPath();
        }
    }

    private static Map<String, Object> element(int type, String key, Map<String, Object> inner) {
        Map<String, Object> el = new LinkedHashMap<>();
        el.put("elementType", type);
        el.put("elementId", "");
        el.put(key, inner);
        return el;
    }

    private static Map<String, Object> inner(Map<String, Object> element, String key) {
        return Trees.object(element, key);
    }

    private static String md5(String content) throws Exception {
        StringBuilder hex = new StringBuilder();
        for (byte b : MessageDigest.getInstance("MD5").digest(bytes(content))) {
            hex.append(String.format("%02x", b));
        }
        return hex.toString();
    }

    private static String read(String path) throws IOException {
        return new String(Files.readAllBytes(new File(path).toPath()), StandardCharsets.UTF_8);
    }

    private static byte[] bytes(String s) {
        return s.getBytes(StandardCharsets.UTF_8);
    }

    private static void delete(File f) {
        File[] children = f.listFiles();
        if (children != null) {
            for (File c : children) {
                delete(c);
            }
        }
        f.delete();
    }
}
