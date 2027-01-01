package ipc.wire;

import ipc.wire.core.Generation;
import ipc.wire.core.HostCall;
import ipc.wire.core.HostException;
import ipc.wire.core.Reflect;
import ipc.wire.core.Trees;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/** Routes RpcCall bodies by method name; names and result shapes follow the desktop bridge. */
final class Rpc {
    // These return once the transfer is offered, and the host reads the file after that.
    private static final Set<String> READS_UPLOADS_LATER = new HashSet<>(Arrays.asList(
            "helper.sendOnlineFile", "flash.createFlashTransferUploadTask"));

    private final Bridge bridge;
    private final Services services;
    private final MediaRpc media;
    private final MessageRpc messages;
    private final ContactRpc contacts;
    private final HelperRpc helpers;

    Rpc(Bridge bridge) {
        this.bridge = bridge;
        this.services = new Services(bridge);
        this.media = new MediaRpc(bridge, services);
        this.messages = new MessageRpc(bridge, services, media);
        this.contacts = new ContactRpc(bridge, services);
        this.helpers = new HelperRpc(bridge, services, contacts, media);
    }

    Object dispatch(Map<String, Object> call) throws Exception {
        String method = Trees.string(call, "method");
        switch (method) {
            case "get_login_state": return bridge.state.snapshot();
            case "get_login_list": return loginList();
            case "refresh_qr": return Collections.singletonMap("result", bridge.refreshQr());
            case "quick_login": return quickLogin(Trees.string(call, "uin"));
            case "send_msg": return messages.sendMsg(call);
            case "recall_msg": return recallMsg(call);
            case "get_multi_msg": return multiMsg(call);
            case "multi_forward": return messages.multiForward(call);
            case "download_rich_media": return media.download(Trees.object(call, "params"));
            case "read_file": return media.read(call);
            case "write_file": return media.write(call);
            case "uid_to_uin": return contacts.uidToUin(Trees.list(call, "uids"));
            case "uin_to_uid": return contacts.uinToUid(Trees.list(call, "uins"));
            case "get_self_info": return contacts.selfInfo();
            case "get_friends": return contacts.friends();
            case "get_groups": return contacts.groups(Trees.flag(call, "force"));
            case "get_group_members": return contacts.groupMembers(call);
            case "group_admin": return contacts.groupAdmin(Trees.string(call, "action"), Trees.object(call, "params"));
            case "service_call": return serviceCall(call);
            default: throw new HostException("unimplemented: " + method);
        }
    }

    private Object loginList() throws Exception {
        List<Object> accounts = new ArrayList<>();
        for (Object saved : bridge.host.savedAccounts()) {
            String uin = (String) Reflect.call(saved, "getUin");
            if (uin == null || uin.isEmpty()) {
                continue;
            }
            Map<String, Object> entry = new LinkedHashMap<>();
            entry.put("uin", uin);
            entry.put("nickName", "");
            entry.put("isQuickLogin", Boolean.TRUE.equals(Reflect.call(saved, "isLogined")));
            accounts.add(entry);
        }
        return Collections.singletonMap("LocalLoginInfoList", accounts);
    }

    // Same path as the app's own "log in as" button, offered only while signed out with a live saved session.
    private Object quickLogin(String uin) throws Exception {
        Generation.markLoginTried();
        Object runtime = bridge.host.runtime();
        if (runtime == null) {
            throw new HostException("app runtime not ready");
        }
        if (bridge.host.isLogin(runtime)) {
            String current = bridge.host.account(runtime);
            if (uin.equals(current)) {
                return Collections.singletonMap("result", 0);
            }
            throw new HostException("already signed in as " + current + " on the watch; log out before switching accounts");
        }
        for (Object saved : bridge.host.savedAccounts()) {
            if (uin.equals(Reflect.call(saved, "getUin")) && Boolean.TRUE.equals(Reflect.call(saved, "isLogined"))) {
                bridge.host.login(runtime, saved);
                return Collections.singletonMap("result", 0);
            }
        }
        throw new HostException("no live saved session for " + uin + " on the watch; sign in by QR code");
    }

    private Object recallMsg(Map<String, Object> call) throws Exception {
        Map<String, Object> peer = Services.contact(Trees.object(call, "peer"));
        return services.callTree("msg", "recallMsg", peer, Trees.list(call, "msg_ids"));
    }

    private Object multiMsg(Map<String, Object> call) throws Exception {
        Map<String, Object> peer = Services.contact(Trees.object(call, "peer"));
        return services.callTree("msg", "getMultiMsg", peer,
                Trees.string(call, "root_msg_id"), Trees.string(call, "parent_msg_id"));
    }

    private Object serviceCall(Map<String, Object> call) throws Exception {
        String service = Trees.string(call, "service");
        String fn = Trees.string(call, "fn_name");
        List<Object> args = Trees.list(call, "args");
        Object result;
        try {
            result = invoke(service, fn, args);
        } catch (Exception e) {
            media.discardUploads(args);
            throw e;
        }
        if (!READS_UPLOADS_LATER.contains(service + "." + fn)) {
            media.discardUploads(args);
        }
        return result;
    }

    private Object invoke(String service, String fn, List<Object> args) throws Exception {
        if ("helper".equals(service)) {
            return helpers.helper(fn, args);
        }
        Object substitute = helpers.substitute(service, fn, args);
        if (substitute != null) {
            return substitute;
        }
        Object target = services.get(service);
        if (target == null) {
            throw HostException.unavailable(service + "." + fn);
        }
        return HostCall.start(target, service + "." + fn, fn, args).resultTree(HostCall.CALLBACK_TIMEOUT_MS);
    }
}
