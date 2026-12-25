package ipc.wire;

import ipc.wire.core.CallbackShape;
import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Marshal;
import ipc.wire.core.PushWatch;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.io.File;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Predicate;

/** Watch-side versions of the desktop bridge's composite helper calls and of host calls the watch kernel lacks. */
final class HelperRpc {
    private static final long PUSH_WAIT_MS = 8000;
    private static final int NOTIFY_PAGE = 20;
    private static final int INFO_SOURCE_DATACARD = 2;
    private static final String ROOT_FOLDER = "/";
    private static final int NOTICE_PAGE = 20;
    private static final int DOUBT_PAGE = 50;
    private static final int MAX_SEX = 2;

    private final Bridge bridge;
    private final Services services;
    private final ContactRpc contacts;
    private final MediaRpc media;
    private final Tickets tickets;
    private final OnlineFiles onlineFiles;

    HelperRpc(Bridge bridge, Services services, ContactRpc contacts, MediaRpc media) {
        this.bridge = bridge;
        this.services = services;
        this.contacts = contacts;
        this.media = media;
        this.tickets = new Tickets(bridge);
        this.onlineFiles = new OnlineFiles(bridge, services);
    }

    Object helper(String fn, List<Object> args) throws Exception {
        switch (fn) {
            case "getFriendsWithCategory": return contacts.friendsWithCategory();
            case "getUserDetail": return userDetail(text(args, 0), text(args, 1));
            case "getGroupDetail": return groupDetail(text(args, 0));
            case "getGroupShutList": return groupShutList(text(args, 0));
            case "getSystemMsg": return systemMsg(Boolean.TRUE.equals(arg(args, 0)));
            case "getGroupFsInfo": return groupFsInfo(text(args, 0));
            case "getGroupFileList": return groupFileList(text(args, 0), Trees.object(arg(args, 1)));
            case "forwardSingle": return forwardSingle(args);
            case "getPskey": return tickets.pskeys(Trees.list(arg(args, 0)));
            case "getSkey": return tickets.skey();
            case "getGroupBulletins": return groupBulletins(text(args, 0));
            case "publishGroupBulletin":
                return publishBulletin(text(args, 0), text(args, 1), text(args, 2), intArg(args, 3, 0));
            case "deleteGroupBulletin": return deleteBulletin(text(args, 0), text(args, 1));
            case "ocrImage": return services.callTree("rich_media", "getScreenOCR", text(args, 0));
            case "getDoubtBuddyReq": return doubtBuddyReqs(intArg(args, 0, DOUBT_PAGE));
            case "addFavEmoji": return addFavEmoji(Trees.object(arg(args, 0)));
            case "downloadGroupFile": return media.downloadGroupFile(text(args, 0), text(args, 1));
            case "sendOnlineFile": return onlineFiles.send(Trees.object(arg(args, 0)), text(args, 1), text(args, 2));
            case "sendPoke":
                throw HostException.unsupported("poke",
                        "the watch kernel has no nudge call; only a raw OIDB 0xed3 packet could send one");
            default: throw new HostException("unimplemented helper: " + fn);
        }
    }

    /** Returns the substitute result for a host call the watch kernel lacks, or null to call the host as-is. */
    Object substitute(String service, String fn, List<Object> args) throws Exception {
        switch (service + "." + fn) {
            case "msg.getOnLineDev": return onlineDevices();
            case "profile.modifySelfProfile": return editProfile(Trees.object(arg(args, 0)));
            default: break;
        }
        if ("profile_like".equals(service)) {
            throw HostException.unsupported("profile likes",
                    "the watch kernel has no profile-like service; only a raw OIDB 0x7e5 packet could send one");
        }
        return null;
    }

    private Object groupBulletins(String groupCode) throws Exception {
        String pskey = tickets.pskey(Tickets.DEFAULT_DOMAIN);
        Map<String, Object> req = new LinkedHashMap<>();
        req.put("startIndex", -1);
        req.put("num", NOTICE_PAGE);
        req.put("needInstructionsForJoinGroup", 0);
        req.put("needPublisherInfo", 1);
        try (PushWatch<Map<String, Object>>.Subscription pushes = bridge.bulletinLists.subscribe()) {
            failIfRejected(services.callArgs("group", "getGroupBulletinList", groupCode, pskey, "", req),
                    "getGroupBulletinList");
            return require(pushes.await(field("groupCode", groupCode), PUSH_WAIT_MS), "group notices");
        }
    }

    // The watch publish request has no confirmRequired field, so args[4] is ignored here.
    private Object publishBulletin(String groupCode, String text, String imagePath, int pinned) throws Exception {
        String pskey = tickets.pskey(Tickets.DEFAULT_DOMAIN);
        Map<String, Object> req = new LinkedHashMap<>();
        req.put("text", text);
        req.put("oldFeedsId", "");
        req.put("pinned", pinned);
        if (!imagePath.isEmpty()) {
            Object[] uploaded = services.callArgs("group", "uploadGroupBulletinPic", groupCode, pskey, imagePath);
            failIfRejected(uploaded, "uploadGroupBulletinPic");
            req.put("picInfo", Marshal.toTree(uploaded.length > 2 ? uploaded[2] : null));
        }
        return services.callTree("group", "publishGroupBulletin", groupCode, pskey, req);
    }

    private Object deleteBulletin(String groupCode, String noticeId) throws Exception {
        String pskey = tickets.pskey(Tickets.DEFAULT_DOMAIN);
        return services.callTree("group", "deleteGroupBulletin", groupCode, pskey, noticeId);
    }

    // OneBot sends an empty string for every field the caller left out, so empty means unchanged.
    private Object editProfile(Map<String, Object> profile) throws Exception {
        for (String field : new String[] {"company", "college"}) {
            if (!Trees.string(profile, field).isEmpty()) {
                throw HostException.unsupported("setting the profile " + field, "the watch kernel has no setter for it");
            }
        }
        Map<String, Object> baseInfo = baseInfoChanges(profile);
        List<String> applied = new ArrayList<>();
        try {
            // Goes first: it writes back a cached copy of the whole record, which could undo the setters below.
            if (!baseInfo.isEmpty()) {
                writeBaseInfo(baseInfo);
                applied.addAll(baseInfo.keySet());
            }
            String nick = Trees.string(profile, "nick");
            if (!nick.isEmpty()) {
                failIfRejected(services.callArgs("profile", "setNickName", nick), "setNickName");
                applied.add("nick");
            }
            String longNick = Trees.string(profile, "longNick");
            if (!longNick.isEmpty()) {
                failIfRejected(services.callArgs("profile", "setLongNick", longNick), "setLongNick");
            }
        } catch (Exception e) {
            if (applied.isEmpty()) {
                throw e;
            }
            throw new HostException(e.getMessage() + "; already applied: " + String.join(", ", applied));
        }
        return Collections.singletonMap("result", 0);
    }

    private static Map<String, Object> baseInfoChanges(Map<String, Object> profile) throws HostException {
        Map<String, Object> changes = new LinkedHashMap<>();
        if (profile.get("sex") != null) {
            int sex = (int) Trees.number(profile, "sex", -1);
            if (sex < 0 || sex > MAX_SEX) {
                throw new HostException("bad profile sex: " + profile.get("sex"));
            }
            changes.put("sex", sex);
        }
        String email = Trees.string(profile, "email");
        if (!email.isEmpty()) {
            changes.put("eMail", email);
        }
        return changes;
    }

    // modifySelfProfile writes the whole record, so the host's own copy goes back with only these fields changed.
    private void writeBaseInfo(Map<String, Object> changes) throws Exception {
        String uid = bridge.state.uid();
        Object own = uid == null ? null : contacts.hostProfile(uid);
        if (own == null) {
            throw new HostException("own profile not available from the host");
        }
        Object baseInfo = Reflect.field(own, "baseInfo");
        for (Map.Entry<String, Object> change : changes.entrySet()) {
            try {
                Reflect.setField(baseInfo, change.getKey(), change.getValue());
            } catch (NoSuchFieldException e) {
                throw HostException.unsupported("setting the profile " + change.getKey(), "its profile record has no such field");
            }
        }
        failIfRejected(services.callArgs("profile", "modifySelfProfile", own), "modifySelfProfile");
    }

    // A stranger without a known uid still gets core.baseInfo through the uid the detail reply carries.
    private Object userDetail(String uid, String uin) throws Exception {
        Object detail = contacts.profileDetail(uin);
        String resolved = uid.isEmpty() ? Trees.string(Trees.object(detail), "uid") : uid;
        Object core = resolved.isEmpty() ? null : contacts.coreAndBaseInfo(Collections.singletonList(resolved)).get(resolved);
        if (core == null && detail == null) {
            throw new HostException("profile of " + uin + " not available from the host");
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("uin", uin);
        out.put("uid", resolved);
        out.put("core", core);
        out.put("detail", detail);
        return out;
    }

    private Object groupDetail(String groupCode) throws Exception {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("summary", cachedGroup(groupCode));
        try (PushWatch<Map<String, Object>>.Subscription pushes = bridge.groupDetails.subscribe()) {
            failIfRejected(services.callArgs("group", "getGroupDetailInfo", groupCode, INFO_SOURCE_DATACARD),
                    "getGroupDetailInfo");
            out.put("detail", pushes.await(field("groupCode", groupCode), PUSH_WAIT_MS));
        }
        if (out.get("summary") == null && out.get("detail") == null) {
            throw new HostException("group " + groupCode + " not found");
        }
        return out;
    }

    // A group list that never loaded only drops the summary, so the detail lookup still runs.
    private Object cachedGroup(String groupCode) {
        Object groups;
        try {
            Object cached = bridge.groups.latest();
            groups = cached != null ? Marshal.toTree(cached) : contacts.groups(false);
        } catch (Exception e) {
            return null;
        }
        for (Object group : Trees.list(groups)) {
            if (groupCode.equals(Trees.string(Trees.object(group), "groupCode"))) {
                return group;
            }
        }
        return null;
    }

    private Object groupShutList(String groupCode) throws Exception {
        Object[] args = services.callArgs("group", "getAllMemberList", groupCode, false);
        failIfRejected(args, "getAllMemberList");
        Map<String, Object> result = Trees.object(Marshal.toTree(args.length > 2 ? args[2] : null));
        long now = System.currentTimeMillis() / 1000;
        List<Object> muted = new ArrayList<>();
        for (Object member : Trees.object(result, "infos").values()) {
            if (Trees.number(Trees.object(member), "shutUpTime", 0) > now) {
                muted.add(member);
            }
        }
        return muted;
    }

    private Object systemMsg(boolean doubt) throws Exception {
        try (PushWatch<Map<String, Object>>.Subscription pushes = bridge.groupNotifies.subscribe()) {
            failIfRejected(services.callArgs("group", "getSingleScreenNotifies", doubt, 0, NOTIFY_PAGE),
                    "getSingleScreenNotifies");
            Predicate<Map<String, Object>> sameList = tree -> Boolean.valueOf(doubt).equals(tree.get("doubt"));
            return require(pushes.await(sameList, PUSH_WAIT_MS), "group system messages");
        }
    }

    private Object doubtBuddyReqs(int count) throws Exception {
        String reqId = String.valueOf(System.currentTimeMillis());
        try (PushWatch<Map<String, Object>>.Subscription pushes = bridge.doubtBuddyReqs.subscribe()) {
            failIfRejected(services.callArgs("buddy", "getDoubtBuddyReq", reqId, count, ""), "getDoubtBuddyReq");
            return require(pushes.await(field("reqId", reqId), PUSH_WAIT_MS), "doubtful friend requests");
        }
    }

    private Object addFavEmoji(Map<String, Object> req) throws Exception {
        String path = Trees.string(req, "emojiPath");
        if (path.isEmpty()) {
            throw new HostException("addFavEmoji needs a staged file");
        }
        File file = new File(path);
        String fileName = Trees.string(req, "fileName");
        Map<String, Object> emoji = new LinkedHashMap<>(req);
        emoji.put("fileSize", file.length());
        emoji.put("fileName", fileName.isEmpty() ? file.getName() : fileName);
        emoji.put("md5", bridge.host.fileMd5(path));
        return services.callTree("msg", "addFavEmoji", emoji);
    }

    private Object groupFsInfo(String groupCode) throws Exception {
        Object[] space = services.callArgs("rich_media", "getGroupSpace", groupCode);
        failIfRejected(space, "getGroupSpace");
        Map<String, Object> spaceTree = CallbackShape.toTree("IGroupSpaceCallback", space);
        failIfNested(Trees.object(spaceTree, "groupSpaceResult"), "getGroupSpace");
        Object[] counts = services.callArgs("rich_media", "batchGetGroupFileCount", Collections.singletonList(groupCode));
        failIfRejected(counts, "batchGetGroupFileCount");
        List<Object> perGroup = Trees.list(Marshal.toTree(counts.length > 3 ? counts[3] : null));
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("space", spaceTree);
        out.put("fileCount", perGroup.isEmpty() ? 0 : perGroup.get(0));
        return out;
    }

    private Object groupFileList(String groupCode, Map<String, Object> form) throws Exception {
        Map<String, Object> request = new LinkedHashMap<>(form);
        if (Trees.string(request, "folderId").isEmpty()) {
            request.put("folderId", ROOT_FOLDER);
        }
        try (PushWatch<Map<String, Object>>.Subscription pushes = bridge.fileLists.subscribe()) {
            Object reqId = services.callArgs("rich_media", "getGroupFileList", groupCode, request)[0];
            Map<String, Object> list = require(pushes.await(field("reqId", String.valueOf(reqId)), PUSH_WAIT_MS),
                    "group file list");
            failIfNested(list, "getGroupFileList");
            return list;
        }
    }

    private Object forwardSingle(List<Object> args) throws Exception {
        return services.callTree("msg", "forwardMsg", Collections.singletonList(arg(args, 0)), arg(args, 1),
                Collections.singletonList(arg(args, 2)), Collections.emptyMap());
    }

    private Object onlineDevices() throws Exception {
        try (PushWatch<List<Object>>.Subscription pushes = bridge.devices.subscribe()) {
            failIfRejected(services.callArgs("msg", "getOnLineDev"), "getOnLineDev");
            Map<String, Object> out = new LinkedHashMap<>();
            out.put("result", 0);
            out.put("onLineDev", require(pushes.await(any(), PUSH_WAIT_MS), "online device list"));
            return out;
        }
    }

    private static <T> Predicate<T> any() {
        return value -> true;
    }

    private static Predicate<Map<String, Object>> field(String key, String expected) {
        return tree -> expected.equals(Trees.string(tree, key));
    }

    private static <T> T require(T pushed, String what) throws HostException {
        if (pushed == null) {
            throw new HostException(what + " did not arrive from the host within " + PUSH_WAIT_MS + " ms");
        }
        return pushed;
    }

    private static void failIfRejected(Object[] callbackArgs, String what) throws HostException {
        int code = HostCall.code(callbackArgs);
        if (code != 0) {
            throw new HostException(what + " failed: " + code + " " + HostCall.message(callbackArgs));
        }
    }

    private static void failIfNested(Map<String, Object> result, String what) throws HostException {
        long code = Trees.number(result, "retCode", 0);
        if (code != 0) {
            String wording = Trees.string(result, "clientWording");
            throw new HostException(what + " failed: " + code + " " + (wording.isEmpty() ? Trees.string(result, "retMsg") : wording));
        }
    }

    private static Object arg(List<Object> args, int i) {
        return i < args.size() ? args.get(i) : null;
    }

    private static String text(List<Object> args, int i) {
        Object v = arg(args, i);
        return v == null ? "" : String.valueOf(v);
    }

    private static int intArg(List<Object> args, int i, int fallback) {
        Object v = arg(args, i);
        return v instanceof Number ? ((Number) v).intValue() : fallback;
    }
}
