package ipc.wire;

import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Marshal;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

final class ContactRpc {
    private static final String PROFILE_CALLER = "FriendsServiceImpl";
    private static final String NODE_STORE = "nodeStore";
    private static final long GROUP_LIST_WAIT_MS = 5000;
    private static final int NOTIFY_AGREE = 1;
    private static final int NOTIFY_REFUSE = 2;
    private static final int RENAME_NEEDS_MEMBER_MODE = 1287;

    private final Bridge bridge;
    private final Services services;

    ContactRpc(Bridge bridge, Services services) {
        this.bridge = bridge;
        this.services = services;
    }

    Object uidToUin(List<Object> uids) throws Exception {
        ArrayList<String> wanted = new ArrayList<>();
        for (Object uid : uids) {
            wanted.add(String.valueOf(uid));
        }
        Map<String, Object> out = new LinkedHashMap<>();
        merge(out, Reflect.call(services.get("profile"), "getUinByUid", PROFILE_CALLER, wanted));
        ArrayList<String> missing = new ArrayList<>();
        for (String uid : wanted) {
            if (!out.containsKey(uid)) {
                missing.add(uid);
            }
        }
        if (!missing.isEmpty()) {
            merge(out, thirdArg(services.callArgs("group", "getUinByUids", missing)));
        }
        return out;
    }

    Object uinToUid(List<Object> uins) throws Exception {
        ArrayList<Long> wanted = new ArrayList<>();
        for (Object uin : uins) {
            Long parsed = parseUin(uin);
            if (parsed != null) {
                wanted.add(parsed);
            }
        }
        Map<String, Object> out = new LinkedHashMap<>();
        merge(out, Reflect.call(services.get("profile"), "getUidByUin", PROFILE_CALLER, wanted));
        ArrayList<Long> missing = new ArrayList<>();
        for (Long uin : wanted) {
            if (!out.containsKey(uin.toString())) {
                missing.add(uin);
            }
        }
        if (!missing.isEmpty()) {
            merge(out, thirdArg(services.callArgs("group", "getUidByUins", missing)));
        }
        for (Long uin : missing) {
            if (!out.containsKey(uin.toString())) {
                String uid = Trees.string(Trees.object(profileDetail(uin.toString())), "uid");
                merge(out, Collections.singletonMap(uin.toString(), uid));
            }
        }
        return out;
    }

    /** Returns the host's detail record, or null when it has none. */
    Object profileDetail(String uin) {
        try {
            Object[] args = services.callArgs("profile", "getUserDetailInfoByUin", uin);
            return HostCall.code(args) == 0 ? Marshal.toTree(thirdArg(args)) : null;
        } catch (Exception e) {
            return null;
        }
    }

    Object selfInfo() {
        Map<String, Object> out = new LinkedHashMap<>();
        String uid = bridge.state.uid();
        out.put("uin", bridge.state.uin());
        out.put("uid", uid);
        out.put("nickname", uid == null ? "" : nickOf(uid));
        return out;
    }

    Object friends() throws Exception {
        Object[] args = services.callArgs("buddy", "getBuddyListV2", "0", true, 0);
        failIfRejected(args, "getBuddyListV2");
        ArrayList<String> uids = new ArrayList<>();
        for (Object category : Trees.list(Marshal.toTree(thirdArg(args)))) {
            for (Object uid : Trees.list(Trees.object(category), "buddyUids")) {
                uids.add(String.valueOf(uid));
            }
        }
        if (uids.isEmpty()) {
            return Collections.emptyList();
        }
        List<Object> out = new ArrayList<>();
        for (Object info : coreAndBaseInfo(uids).values()) {
            out.add(friendEntry(Trees.object(info)));
        }
        return out;
    }

    Object friendsWithCategory() throws Exception {
        Object[] args = services.callArgs("buddy", "getBuddyListV2", "0", true, 0);
        failIfRejected(args, "getBuddyListV2");
        List<Map<String, Object>> categories = new ArrayList<>();
        ArrayList<String> uids = new ArrayList<>();
        for (Object item : Trees.list(Marshal.toTree(thirdArg(args)))) {
            Map<String, Object> category = Trees.object(item);
            categories.add(category);
            for (Object uid : Trees.list(category, "buddyUids")) {
                uids.add(String.valueOf(uid));
            }
        }
        Map<String, Object> infos = uids.isEmpty() ? Collections.<String, Object>emptyMap() : coreAndBaseInfo(uids);
        List<Object> out = new ArrayList<>();
        for (Map<String, Object> category : categories) {
            out.add(categoryEntry(category, infos));
        }
        return out;
    }

    private static Map<String, Object> categoryEntry(Map<String, Object> category, Map<String, Object> infos) {
        List<Object> buddies = new ArrayList<>();
        for (Object uid : Trees.list(category, "buddyUids")) {
            Object info = infos.get(String.valueOf(uid));
            if (info != null) {
                buddies.add(friendEntry(Trees.object(info)));
            }
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("categoryId", category.get("categoryId"));
        out.put("categoryName", Trees.string(category, "categroyName"));
        out.put("categoryMbCount", Trees.number(category, "categroyMbCount", buddies.size()));
        copyPresent(category, out, "categorySortId", "onlineCount");
        out.put("buddyList", buddies);
        return out;
    }

    private static void copyPresent(Map<String, Object> from, Map<String, Object> to, String... keys) {
        for (String key : keys) {
            Object value = from.get(key);
            if (value != null) {
                to.put(key, value);
            }
        }
    }

    Object groups(boolean force) throws Exception {
        CompletableFuture<Object> next = bridge.groups.next();
        try {
            services.start("group", "getGroupList", force);
            Object list = next.get(GROUP_LIST_WAIT_MS, TimeUnit.MILLISECONDS);
            return Marshal.toTree(list);
        } catch (TimeoutException e) {
            Object cached = bridge.groups.latest();
            if (cached == null) {
                throw new HostException("group list has not loaded from the host yet");
            }
            return Marshal.toTree(cached);
        } finally {
            bridge.groups.forget(next);
        }
    }

    Object groupMembers(Map<String, Object> call) throws Exception {
        return services.callTree("group", "getAllMemberList", Trees.string(call, "group_code"), Trees.flag(call, "force"));
    }

    Object groupAdmin(String action, Map<String, Object> p) throws Exception {
        Object group = p.get("group_id");
        switch (action) {
            case "ban":
                return services.callTree("group", "setMemberShutUp", group,
                        Collections.singletonList(jsonObject("uid", p.get("uid"), "timeStamp", p.get("duration_sec"))));
            case "kick":
                return services.callTree("group", "kickMember", group,
                        Collections.singletonList(p.get("uid")), Trees.flag(p, "reject_add_request"), "");
            case "set_card":
                return services.callTree("group", "modifyMemberCardName", group, p.get("uid"), Trees.string(p, "card"));
            case "set_name":
                return renameGroup(group, Trees.string(p, "group_name"));
            case "approve_group_add":
                return services.callTree("group", "operateSysNotify", Trees.flag(p, "doubt"), groupNotifyOperation(p));
            case "approve_friend_add":
                return services.callTree("buddy", "approvalFriendRequest", jsonObject(
                        "friendUid", Trees.string(p, "friend_uid"),
                        "reqTime", Trees.string(p, "req_time"),
                        "accept", Trees.flag(p, "approve"),
                        "refuseMsg", ""));
            default:
                throw new HostException("unsupported group_admin action: " + action);
        }
    }

    private Object renameGroup(Object group, String name) throws Exception {
        Object reply = services.callTree("group", "modifyGroupName", group, name, false);
        if (Trees.number(Trees.object(reply), "result", 0) != RENAME_NEEDS_MEMBER_MODE) {
            return reply;
        }
        return services.callTree("group", "modifyGroupName", group, name, true);
    }

    private static Map<String, Object> groupNotifyOperation(Map<String, Object> p) throws HostException {
        if (p.get("notify_type") == null || p.get("group_id") == null) {
            throw new HostException("group request flag lacks its type and group; take a fresh flag from the request event");
        }
        Map<String, Object> op = new LinkedHashMap<>();
        op.put("operateType", Trees.flag(p, "approve") ? NOTIFY_AGREE : NOTIFY_REFUSE);
        op.put("targetMsg", jsonObject(
                "seq", Trees.string(p, "flag"),
                "type", p.get("notify_type"),
                "groupCode", Trees.string(p, "group_id"),
                "postscript", Trees.string(p, "reason")));
        return op;
    }

    private String nickOf(String uid) {
        try {
            Map<String, Object> info = Trees.object(coreAndBaseInfo(Collections.singletonList(uid)).get(uid));
            return Trees.string(Trees.object(info, "coreInfo"), "nick");
        } catch (Exception e) {
            return "";
        }
    }

    /** Returns the host's profile record itself, for calls that take it back. */
    Object hostProfile(String uid) throws Exception {
        Object infos = Reflect.call(services.get("profile"), "getCoreAndBaseInfo", NODE_STORE,
                new ArrayList<>(Collections.singletonList(uid)));
        return infos instanceof Map ? ((Map<?, ?>) infos).get(uid) : null;
    }

    Map<String, Object> coreAndBaseInfo(List<String> uids) throws Exception {
        Object infos = Reflect.call(services.get("profile"), "getCoreAndBaseInfo", NODE_STORE, new ArrayList<>(uids));
        return Trees.object(Marshal.toTree(infos));
    }

    private static Map<String, Object> friendEntry(Map<String, Object> info) {
        Map<String, Object> core = Trees.object(info, "coreInfo");
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("uin", Trees.string(info, "uin"));
        out.put("uid", Trees.string(info, "uid"));
        out.put("nick", firstNonEmpty(Trees.string(core, "nick"), Trees.string(info, "nick")));
        out.put("remark", firstNonEmpty(Trees.string(core, "remark"), Trees.string(info, "remark")));
        copyPresent(Trees.object(info, "baseInfo"), out, "sex", "age", "qid");
        return out;
    }

    private static String firstNonEmpty(String a, String b) {
        return a.isEmpty() ? b : a;
    }

    // The host masks some uids with asterisks.
    private static void merge(Map<String, Object> out, Object hostMap) {
        for (Map.Entry<String, Object> e : Trees.object(Marshal.toTree(hostMap)).entrySet()) {
            String value = e.getValue() == null ? "" : String.valueOf(e.getValue());
            if (!value.isEmpty() && !"0".equals(value) && !value.contains("*")) {
                out.put(e.getKey(), value);
            }
        }
    }

    private static Object thirdArg(Object[] callbackArgs) {
        return callbackArgs.length > 2 ? callbackArgs[2] : null;
    }

    private static void failIfRejected(Object[] callbackArgs, String what) throws HostException {
        int code = HostCall.code(callbackArgs);
        if (code != 0) {
            throw new HostException(what + " failed: " + code + " " + HostCall.message(callbackArgs));
        }
    }

    private static Long parseUin(Object uin) {
        try {
            return Long.parseLong(String.valueOf(uin).trim());
        } catch (NumberFormatException e) {
            return null;
        }
    }

    private static Map<String, Object> jsonObject(Object... keyValues) {
        Map<String, Object> out = new LinkedHashMap<>();
        for (int i = 0; i + 1 < keyValues.length; i += 2) {
            out.put((String) keyValues[i], keyValues[i + 1]);
        }
        return out;
    }
}
