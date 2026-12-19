package ipc.wire.core;

import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.Map;

/** Names host callback arguments the way the desktop host resolves its promises. */
public final class CallbackShape {
    private static final String[] DEFAULT_NAMES = {"result", "errMsg"};
    private static final String[] MSG_LIST = {"result", "errMsg", "msgList"};
    private static final Map<String, String[]> NAMES = new HashMap<>();

    static {
        NAMES.put("IMsgOperateCallback", MSG_LIST);
        NAMES.put("IGetMultiMsgCallback", MSG_LIST);
        NAMES.put("IGroupMemberListCallback", new String[] {"errCode", "errMsg", "result"});
        NAMES.put("IBuddyListCallback", new String[] {"result", "errMsg", "data"});
    }

    private CallbackShape() {}

    public static Map<String, Object> toTree(String callbackName, Object[] args) {
        String[] names = NAMES.containsKey(callbackName) ? NAMES.get(callbackName) : DEFAULT_NAMES;
        Map<String, Object> out = new LinkedHashMap<>();
        for (int i = 0; i < args.length; i++) {
            out.put(i < names.length ? names[i] : "arg" + i, Marshal.toTree(args[i]));
        }
        return out;
    }
}
