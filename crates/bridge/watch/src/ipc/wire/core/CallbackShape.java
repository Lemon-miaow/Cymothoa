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
        NAMES.put("IGetAioFirstViewLatestMsgCallback", new String[] {"result", "errMsg", "msgList", "needContinue"});
        NAMES.put("IGetMsgEmojiLikesListCallback",
                new String[] {"result", "errMsg", "emojiLikesList", "cookie", "isLastPage", "isFirstPage"});
        NAMES.put("IForwardOperateCallback", new String[] {"result", "errMsg", "forwardResult"});
        NAMES.put("IGetGroupRemainAtAllTimesOperateCallback", third("atInfo"));
        NAMES.put("IFetchGroupEssenceListCallback", third("essenceList"));
        NAMES.put("IDigestCallback", new String[] {"errCode", "errMsg", "result"});
        NAMES.put("IGroupItemCallback", third("resultWithGroupItem"));
        NAMES.put("IGroupFileCommonResultCallback", third("groupFileCommonResult"));
        NAMES.put("IDeleteGroupFileCallback", third("deleteGroupFileResult"));
        NAMES.put("IMoveGroupFileCallback", third("moveGroupFileResult"));
        NAMES.put("IRenameGroupFileCallback", third("renameGroupFileResult"));
        NAMES.put("ITransGroupFileCallback", third("transGroupFileResult"));
        NAMES.put("IGroupSpaceCallback", third("groupSpaceResult"));
        NAMES.put("IWindowsOcrCallback", third("ocrResult"));
        NAMES.put("IBatchGroupFileCountCallback", new String[] {"result", "errMsg", "groupCodes", "groupFileCounts"});
    }

    private static String[] third(String name) {
        return new String[] {"result", "errMsg", name};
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
