package ipc.wire;

import ipc.wire.core.Marshal;
import ipc.wire.core.ProxyHandler;
import ipc.wire.core.Trees;

import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Shared handler for the msg, group and buddy kernel listener proxies. */
final class KernelEvents extends ProxyHandler {
    private static final int GROUP_LIST_FULL_TYPES = 2;

    private final Bridge bridge;

    KernelEvents(Bridge bridge) {
        this.bridge = bridge;
    }

    @Override
    protected void handle(String method, Object[] args) {
        switch (method) {
            case "onRecvMsg": emitEach("recv_msg", args[0]); break;
            case "onMsgInfoListUpdate": msgUpdates(args[0]); break;
            case "onMsgRecall": bridge.emitRaw("msg_recall", recall(args)); break;
            case "onRichMediaDownloadComplete": bridge.emitMediaDone(args[0]); break;
            case "onRecvSysMsg": bridge.emitRaw("sys_msg", bytes(args[0])); break;
            case "onGroupFileInfoAdd": bridge.emitRaw("group_file_upload", args[0]); break;
            case "onGroupFileInfoUpdate": bridge.fileLists.publish(Trees.object(Marshal.toTree(args[0]))); break;
            case "onLineDev": bridge.devices.publish(Trees.list(Marshal.toTree(args[0]))); break;
            case "onKickedOffLine": bridge.onKicked(kickTips(args[0])); break;
            case "onUserOnlineStatusChanged": bridge.onOnlineStatus((Boolean) args[0]); break;
            case "onInputStatusPush": bridge.emitRaw("input_status", args[0]); break;
            case "onGroupListUpdate": groupList(args[0], args[1]); break;
            case "onGroupNotifiesUpdated": groupNotify(args[0], null, args[1]); break;
            case "onGroupNotifiesUpdatedV2": groupNotify(args[0], null, args[2]); break;
            case "onGroupSingleScreenNotifies": groupNotify(args[0], args[1], args[2]); break;
            case "onGroupSingleScreenNotifiesV2": groupNotify(args[0], args[1], args[5]); break;
            case "onMemberInfoChange": memberChange(args); break;
            case "onGroupDetailInfoChange": groupDetail(args[0]); break;
            case "onGroupEssenceListChange": bridge.emitRaw("group_essence_change", field("groupCode", args[0])); break;
            case "onGetGroupBulletinListResult": bulletinList(args); break;
            case "onBuddyReqChange": bridge.emitRaw("buddy_req", args[0]); break;
            case "onDoubtBuddyReqChange": bridge.doubtBuddyReqs.publish(Trees.object(Marshal.toTree(args[0]))); break;
            default: break;
        }
    }

    private void emitEach(String event, Object records) {
        if (!(records instanceof List)) {
            return;
        }
        for (Object record : (List<?>) records) {
            bridge.emitRaw(event, record);
        }
    }

    private void msgUpdates(Object records) {
        if (!(records instanceof List)) {
            return;
        }
        for (Object record : (List<?>) records) {
            bridge.emitMsgUpdate(record);
        }
    }

    private static Map<String, Object> recall(Object[] args) {
        Map<String, Object> raw = new LinkedHashMap<>();
        raw.put("chatType", args[0]);
        raw.put("peerUid", args[1]);
        raw.put("msgId", args[2]);
        return raw;
    }

    private static byte[] bytes(Object list) {
        if (!(list instanceof List)) {
            return null;
        }
        List<?> items = (List<?>) list;
        byte[] out = new byte[items.size()];
        for (int i = 0; i < out.length; i++) {
            out[i] = (Byte) items.get(i);
        }
        return out;
    }

    private static String kickTips(Object info) {
        String desc = stringField(info, "tipsDesc");
        if (!desc.isEmpty()) {
            return desc;
        }
        return stringField(info, "tipsTitle");
    }

    private static String stringField(Object record, String name) {
        try {
            Object v = record == null ? null : record.getClass().getField(name).get(record);
            return v == null ? "" : v.toString();
        } catch (ReflectiveOperationException e) {
            return "";
        }
    }

    // Only REFRESHALL and GETALL carry the complete list; other update types are partial.
    private void groupList(Object updateType, Object groups) {
        if (updateType instanceof Enum && ((Enum<?>) updateType).ordinal() < GROUP_LIST_FULL_TYPES && groups != null) {
            bridge.groups.publish(groups);
        }
    }

    private void groupNotify(Object doubt, Object seq, Object notifies) {
        Map<String, Object> raw = new LinkedHashMap<>();
        raw.put("doubt", Boolean.TRUE.equals(doubt));
        if (seq != null) {
            raw.put("seq", seq);
        }
        raw.put("notifies", notifies == null ? new ArrayList<>() : notifies);
        Map<String, Object> tree = Trees.object(Marshal.toTree(raw));
        if (seq != null) {
            bridge.groupNotifies.publish(tree);
        }
        bridge.emitTree("group_notify", tree);
    }

    private void groupDetail(Object detail) {
        if (detail == null) {
            return;
        }
        Map<String, Object> tree = Trees.object(Marshal.toTree(detail));
        bridge.groupDetails.publish(tree);
        bridge.emitTree("group_detail_change", tree);
    }

    private void bulletinList(Object[] args) {
        Map<String, Object> raw = new LinkedHashMap<>();
        raw.put("groupCode", args[0]);
        raw.put("context", args[1] == null ? "" : args[1]);
        raw.put("result", args[2]);
        bridge.bulletinLists.publish(Trees.object(Marshal.toTree(raw)));
    }

    private void memberChange(Object[] args) {
        Map<String, Object> raw = new LinkedHashMap<>();
        raw.put("groupCode", args[0]);
        raw.put("changeType", args[1]);
        raw.put("members", args[2]);
        bridge.emitRaw("group_member_change", raw);
    }

    private static Map<String, Object> field(String name, Object value) {
        Map<String, Object> raw = new LinkedHashMap<>();
        raw.put(name, value);
        return raw;
    }
}
