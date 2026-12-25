package ipc.wire.core;

import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Set;

/** Names host callback arguments the way the desktop host resolves its promises. */
public final class CallbackShape {
    private static final String[] DEFAULT_NAMES = {"result", "errMsg"};
    private static final String[] MSG_LIST = {"result", "errMsg", "msgList"};
    private static final Map<String, String[]> NAMES = new HashMap<>();
    // The engine reads these payloads by name, so an unlisted callback would lose them silently.
    private static final Set<String> NAMED_PAYLOADS = new HashSet<>(Arrays.asList(
            "album.deleteMedias",
            "album.doQunComment",
            "album.doQunLike",
            "album.getAlbumList",
            "album.getMediaList",
            "album.getQunFeedDetail",
            "buddy.getBuddyRecommendContactArkJson",
            "collection.getCollectionItemList",
            "flash.createFlashTransferUploadTask",
            "flash.getFileList",
            "flash.getFileSet",
            "flash.getFileSetIdByCode",
            "flash.getShareLinkReq",
            "flash.sendFlashTransferMsg",
            "flash.startFileTransferUrl",
            "group.getGroupExt0xEF0Info",
            "group.getGroupRecommendContactArkJson",
            "group.getJoinGroupLink",
            "msg.fetchFavEmojiList",
            "msg.getOnlineFileMsgs",
            "msg.getTempChatInfo",
            "profile_like.getBuddyProfileLike",
            "recent_contact.getRecentContactListSnapShot",
            "rich_media.translateEnWordToZn",
            "robot.getRobotUinRange",
            "ticket.forceFetchClientKey"));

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

    /** Refuses a call whose payload the engine could not find under its name. */
    static void requireNames(String label, String callbackName) throws HostException {
        if (NAMED_PAYLOADS.contains(label) && !NAMES.containsKey(callbackName)) {
            throw HostException.unsupported(label, "the bridge has no field names for " + callbackName);
        }
    }

    public static Map<String, Object> toTree(String callbackName, Object[] args) {
        String[] names = NAMES.containsKey(callbackName) ? NAMES.get(callbackName) : DEFAULT_NAMES;
        Map<String, Object> out = new LinkedHashMap<>();
        for (int i = 0; i < args.length; i++) {
            out.put(i < names.length ? names[i] : "arg" + i, Marshal.toTree(args[i]));
        }
        return out;
    }
}
