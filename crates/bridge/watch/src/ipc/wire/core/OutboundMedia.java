package ipc.wire.core;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Rewrites engine media elements the way the watch app builds them, placing files where the kernel sends from. */
public final class OutboundMedia {
    /** Host-side helpers the watch app itself uses for sends. */
    public interface Kernel {
        String fileMd5(String path) throws Exception;

        String sendPath(int elementType, int subType, String md5, String fileName, int downloadType, int thumbSize)
                throws Exception;
    }

    public static final int ELEMENT_PIC = 2;
    public static final int ELEMENT_FILE = 3;
    public static final int ELEMENT_PTT = 4;
    public static final int ELEMENT_VIDEO = 5;
    private static final int ORIGIN = 1;
    private static final int THUMB = 2;
    private static final int PIC_THUMB_SIZE = 720;
    private static final int PTT_SUB_TYPE = 3;
    private static final int PTT_FORMAT_AMR = 0;
    private static final int PTT_FORMAT_SILK = 1;
    private static final byte[] AMR_MAGIC = "#!AMR".getBytes(StandardCharsets.US_ASCII);
    private static final int PTT_VOICE_TYPE = 2;
    private static final int VIDEO_FORMAT_MP4 = 2;
    private static final List<Integer> WAVE = Arrays.asList(0, 18, 9, 23, 16, 17, 16, 15, 44, 17, 24, 20, 14, 15, 17);

    private final Kernel kernel;
    private final FileRelay uploads;

    public OutboundMedia(Kernel kernel, FileRelay uploads) {
        this.kernel = kernel;
        this.uploads = uploads;
    }

    public static boolean handles(long elementType) {
        return elementType >= ELEMENT_PIC && elementType <= ELEMENT_VIDEO;
    }

    public Map<String, Object> prepare(Map<String, Object> element) throws Exception {
        switch ((int) Trees.number(element, "elementType", -1)) {
            case ELEMENT_PIC: return with(element, "picElement", pic(Trees.object(element, "picElement")));
            case ELEMENT_FILE: return with(element, "fileElement", file(Trees.object(element, "fileElement")));
            case ELEMENT_PTT: return with(element, "pttElement", ptt(Trees.object(element, "pttElement")));
            case ELEMENT_VIDEO: return with(element, "videoElement", video(Trees.object(element, "videoElement")));
            default: return element;
        }
    }

    /** Returns the host path a received or sent element keeps its file at. */
    public static String localPath(Map<String, Object> element) {
        switch ((int) Trees.number(element, "elementType", -1)) {
            case ELEMENT_PIC: return Trees.string(Trees.object(element, "picElement"), "sourcePath");
            case ELEMENT_FILE: return Trees.string(Trees.object(element, "fileElement"), "filePath");
            case ELEMENT_PTT: return Trees.string(Trees.object(element, "pttElement"), "filePath");
            case ELEMENT_VIDEO: return Trees.string(Trees.object(element, "videoElement"), "filePath");
            default: return "";
        }
    }

    private Map<String, Object> pic(Map<String, Object> in) throws Exception {
        String src = required(in, "sourcePath");
        String md5 = kernel.fileMd5(src);
        String name = name(in, src);
        int sub = (int) Trees.number(in, "picSubType", 0);
        String origin = place(src, kernel.sendPath(ELEMENT_PIC, sub, md5, name, ORIGIN, 0));
        place(src, kernel.sendPath(ELEMENT_PIC, sub, md5, name, THUMB, PIC_THUMB_SIZE));
        uploads.discard(src);
        Map<String, Object> out = new LinkedHashMap<>(in);
        out.put("sourcePath", origin);
        out.put("fileName", name);
        out.put("md5HexStr", md5);
        out.put("fileSize", new File(origin).length());
        out.put("original", true);
        return out;
    }

    private Map<String, Object> ptt(Map<String, Object> in) throws Exception {
        String src = required(in, "filePath");
        String md5 = kernel.fileMd5(src);
        String placed = place(src, kernel.sendPath(ELEMENT_PTT, PTT_SUB_TYPE, md5, new File(src).getName(), ORIGIN, 0));
        uploads.discard(src);
        Map<String, Object> out = new LinkedHashMap<>(in);
        out.put("fileName", new File(placed).getName());
        out.put("filePath", placed);
        out.put("md5HexStr", md5);
        out.put("fileSize", new File(placed).length());
        out.put("duration", Math.max(1, Trees.number(in, "duration", 0)));
        out.put("formatType", isAmr(placed) ? PTT_FORMAT_AMR : PTT_FORMAT_SILK);
        out.put("voiceType", PTT_VOICE_TYPE);
        out.put("voiceChangeType", 0);
        out.put("canConvert2Text", false);
        out.put("fileId", 0);
        out.put("fileUuid", "");
        out.put("text", "");
        out.put("waveAmplitudes", WAVE);
        return out;
    }

    private Map<String, Object> video(Map<String, Object> in) throws Exception {
        String src = required(in, "filePath");
        String md5 = kernel.fileMd5(src);
        String placed = place(src, kernel.sendPath(ELEMENT_VIDEO, 0, md5, name(in, src), ORIGIN, 0));
        String placedName = new File(placed).getName();
        uploads.discard(src);
        Map<String, Object> out = new LinkedHashMap<>(in);
        out.put("filePath", placed);
        out.put("fileName", placedName);
        out.put("videoMd5", md5);
        out.put("fileSize", new File(placed).length());
        out.put("fileFormat", VIDEO_FORMAT_MP4);
        out.remove("thumbPath");
        Object thumbSrc = in.get("thumbPath");
        if (thumbSrc instanceof String && !((String) thumbSrc).isEmpty()) {
            String thumbMd5 = kernel.fileMd5((String) thumbSrc);
            String thumb = place((String) thumbSrc, kernel.sendPath(ELEMENT_VIDEO, 0, md5, placedName, THUMB, 0));
            uploads.discard((String) thumbSrc);
            out.put("thumbPath", Collections.singletonMap("0", thumb));
            out.put("thumbMd5", thumbMd5);
            out.put("thumbSize", new File(thumb).length());
        }
        return out;
    }

    // Files upload from their own path, so the relayed copy stays until the upload directory ages it out.
    private Map<String, Object> file(Map<String, Object> in) throws Exception {
        String src = required(in, "filePath");
        Map<String, Object> out = new LinkedHashMap<>(in);
        out.put("fileName", name(in, src));
        out.put("fileMd5", kernel.fileMd5(src));
        out.put("fileSize", new File(src).length());
        out.put("picWidth", 0);
        out.put("picHeight", 0);
        out.put("videoDuration", 0);
        out.put("picThumbPath", Collections.emptyMap());
        out.put("expireTime", 0L);
        out.put("fileSha", "");
        out.put("fileSha3", "");
        out.put("file10MMd5", "");
        return out;
    }

    private static Map<String, Object> with(Map<String, Object> element, String key, Map<String, Object> inner) {
        Map<String, Object> out = new LinkedHashMap<>(element);
        out.put(key, inner);
        return out;
    }

    private static boolean isAmr(String path) throws IOException {
        byte[] head = new byte[AMR_MAGIC.length];
        try (InputStream in = Files.newInputStream(Paths.get(path))) {
            return in.read(head) == head.length && Arrays.equals(head, AMR_MAGIC);
        }
    }

    private static String required(Map<String, Object> in, String key) throws HostException {
        String path = Trees.string(in, key);
        if (path.isEmpty()) {
            throw new HostException("media element without " + key);
        }
        return path;
    }

    private static String name(Map<String, Object> in, String src) {
        String name = Trees.string(in, "fileName");
        return name.isEmpty() ? new File(src).getName() : name;
    }

    // Send paths are keyed by md5, so a same-sized file already there holds these bytes.
    static String place(String src, String dst) throws IOException, HostException {
        if (dst == null || dst.isEmpty()) {
            throw new HostException("kernel gave no send path for " + src);
        }
        Path from = Paths.get(src);
        Path to = Paths.get(dst);
        if (from.equals(to) || (Files.isRegularFile(to) && Files.size(to) == Files.size(from))) {
            return dst;
        }
        Files.createDirectories(to.getParent());
        Path part = Files.createTempFile(to.getParent(), ".", ".part");
        try {
            Files.copy(from, part, StandardCopyOption.REPLACE_EXISTING);
            Files.move(part, to, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
        } finally {
            Files.deleteIfExists(part);
        }
        return dst;
    }
}
