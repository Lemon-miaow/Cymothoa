package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import ipc.wire.core.Fixtures.Element;
import ipc.wire.core.Fixtures.Holder;
import ipc.wire.core.Fixtures.Member;
import ipc.wire.core.Fixtures.Node;
import ipc.wire.core.Fixtures.Role;
import ipc.wire.core.Fixtures.Text;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;

final class MarshalTest {
    private static final String HOLDER_JSON = "{"
            + "\"elements\":[{\"elementType\":1,\"elementId\":\"\",\"textElement\":{\"content\":\"hi\",\"atType\":2,"
            + "\"atUid\":\"10001\",\"atNtUid\":\"u_a\"}},{\"elementType\":7,\"replyElement\":{\"replayMsgId\":"
            + "\"7300000000000000001\",\"replayMsgSeq\":\"0\"},\"unknownKey\":{\"x\":1}}],"
            + "\"attrs\":{\"1\":\"one\",\"20\":\"twenty\"},"
            + "\"infos\":{\"u_a\":{\"uin\":\"123\",\"uid\":\"u_a\",\"role\":3,\"honor\":\"AQI=\"}},"
            + "\"ids\":[\"1\",2,\"-3\"],"
            + "\"roles\":[4,\"MEMBER\"]}";

    private MarshalTest() {}

    static void run() {
        writesLongsAsStrings();
        writesRecordsWithoutStaticsOrNulls();
        readsNestedRecordsListsAndMaps();
        roundTripsThroughText();
        convertsEnumsAndScalars();
        rejectsMalformedFields();
        guardsRecursion();
        namesCallbackArguments();
        passesHostRecordsThrough();
    }

    private static void passesHostRecordsThrough() {
        Member own = new Member();
        own.uid = "u_self";
        check(Marshal.fromTree(own, Member.class) == own, "a host record goes back as the same object");
        Map<String, Object> ocr = CallbackShape.toTree("IWindowsOcrCallback", new Object[] {0, "", new ArrayList<>()});
        equal(Arrays.asList("result", "errMsg", "ocrResult"), new ArrayList<>(ocr.keySet()), "ocr callback names");
    }

    private static void writesLongsAsStrings() {
        equal("9007199254740993", Marshal.toTree(9007199254740993L), "long above 2^53 stays exact");
        equal(42, Marshal.toTree(42), "int stays a number");
        equal(Arrays.asList("1", "2"), Marshal.toTree(new long[] {1, 2}), "long[] elements become strings");
        equal(Collections.singletonMap("5", "u5"), Marshal.toTree(Collections.singletonMap(5L, "u5")), "long keys");
        equal("AQI=", Marshal.toTree(new byte[] {1, 2}), "bytes become base64");
    }

    private static void writesRecordsWithoutStaticsOrNulls() {
        Member m = new Member();
        m.uin = 3_000_000_000L;
        m.uid = "u_x";
        m.role = Role.OWNER;
        Map<String, Object> tree = Trees.object(Marshal.toTree(m));
        equal("3000000000", tree.get("uin"), "record long field");
        equal(4, tree.get("role"), "enum ordinal");
        equal("", tree.get("honor"), "empty bytes");
        equal(false, tree.get("isRobot"), "boolean field");
        check(!tree.containsKey("sharedCounter"), "static field skipped");
        Element el = new Element();
        el.textElement = new Text();
        Map<String, Object> elTree = Trees.object(Marshal.toTree(el));
        check(!elTree.containsKey("serialVersionUID"), "serialVersionUID skipped");
        check(!elTree.containsKey("replyElement"), "null record field omitted");
        check(!Trees.object(elTree, "textElement").containsKey("atNtUid"), "null string omitted");
    }

    private static void readsNestedRecordsListsAndMaps() {
        Holder h = (Holder) Marshal.fromTree(Json.parse(HOLDER_JSON), Holder.class);
        Element text = h.elements.get(0);
        equal(1, text.elementType, "element type");
        equal(0L, text.elementId, "empty string id keeps default");
        equal("hi", text.textElement.content, "nested text content");
        equal(10001L, text.textElement.atUid, "numeric string to long");
        equal(Long.valueOf(0), h.elements.get(1).replyElement.replayMsgSeq, "boxed long from string");
        equal(7300000000000000001L, h.elements.get(1).replyElement.replayMsgId, "large msg id");
        equal("twenty", h.attrs.get(20), "integer map keys");
        Member member = h.infos.get("u_a");
        equal(Role.ADMIN, member.role, "enum from ordinal");
        equal(123L, member.uin, "nested map value record");
        check(Arrays.equals(new byte[] {1, 2}, member.honor), "base64 to bytes");
        equal(Arrays.asList(1L, 2L, -3L), h.ids, "ArrayList<Long> from mixed input");
        check(Arrays.equals(new Role[] {Role.OWNER, Role.MEMBER}, h.roles), "enum array by ordinal and name");
    }

    private static void roundTripsThroughText() {
        Object first = Marshal.toTree(Marshal.fromTree(Json.parse(HOLDER_JSON), Holder.class));
        String text = Json.write(first);
        Object second = Marshal.toTree(Marshal.fromTree(Json.parse(text), Holder.class));
        equal(first, second, "record survives JSON text round trip");
        Map<String, Object> tree = Trees.object(first);
        equal("7300000000000000001",
                Trees.object(Trees.object(Trees.list(tree, "elements").get(1)), "replyElement").get("replayMsgId"),
                "long written back as string");
    }

    private static void convertsEnumsAndScalars() {
        equal(Role.OWNER, Marshal.fromTree("OWNER", Role.class), "enum by name");
        equal(Role.MEMBER, Marshal.fromTree("2", Role.class), "enum by numeric string");
        raises(IllegalArgumentException.class, "ordinal", () -> Marshal.fromTree(9L, Role.class), "enum out of range");
        equal(0, Marshal.fromTree(null, int.class), "null primitive defaults");
        equal(-1L, Marshal.fromTree("18446744073709551615", long.class), "unsigned u64 string wraps");
        equal("12", Marshal.fromTree(12L, String.class), "number to string");
        equal(true, Marshal.fromTree("true", boolean.class), "boolean from text");
        raises(IllegalArgumentException.class, null, () -> Marshal.fromTree(1.5, long.class), "fraction to long");
        raises(IllegalArgumentException.class, null, () -> Marshal.fromTree("x", Member.class), "record from string");
    }

    private static void rejectsMalformedFields() {
        raises(IllegalArgumentException.class, "Text.atUid",
                () -> Marshal.fromTree(Json.parse("{\"atUid\":\"all\",\"atType\":1}"), Text.class),
                "unparsable long names its field");
        raises(IllegalArgumentException.class, "none of the fields",
                () -> Marshal.fromTree(Json.parse("{\"nick\":\"x\",\"eMail\":\"y\"}"), Text.class),
                "record without any known field");
        Text t = (Text) Marshal.fromTree(Json.parse("{\"atUid\":\"\",\"atType\":1,\"content\":null}"), Text.class);
        equal(0L, t.atUid, "empty long keeps default");
        equal(1, t.atType, "sibling field still set");
        equal("", t.content, "null keeps default");
        Text blank = (Text) Marshal.fromTree(Json.parse("{\"atNtUid\":\"\"}"), Text.class);
        equal("", blank.atNtUid, "empty string applied to string field");
        check(Marshal.fromTree(Collections.emptyMap(), Text.class) instanceof Text, "empty record allowed");
    }

    private static void guardsRecursion() {
        Node a = new Node();
        a.name = "a";
        a.next = a;
        Object tree = Marshal.toTree(a);
        check(tree instanceof Map, "cyclic record terminates");
        StringBuilder deep = new StringBuilder();
        for (int i = 0; i < 100; i++) {
            deep.append("{\"next\":");
        }
        deep.append("null");
        for (int i = 0; i < 100; i++) {
            deep.append('}');
        }
        Object parsed = Json.parse(deep.toString());
        raises(IllegalArgumentException.class, "Node.next: value nested too deep",
                () -> Marshal.fromTree(parsed, Node.class), "deep input refused by depth guard");
    }

    private static void namesCallbackArguments() {
        ArrayList<Element> list = new ArrayList<>();
        list.add(new Element());
        Map<String, Object> msgs = CallbackShape.toTree("IMsgOperateCallback", new Object[] {0, "ok", list});
        equal(Arrays.asList("result", "errMsg", "msgList"), new ArrayList<>(msgs.keySet()), "msg callback names");
        Map<String, Object> members = CallbackShape.toTree("IGroupMemberListCallback", new Object[] {0, "", new Holder()});
        equal(Arrays.asList("errCode", "errMsg", "result"), new ArrayList<>(members.keySet()), "member list names");
        Map<String, Object> digest = CallbackShape.toTree("IDigestCallback", new Object[] {0, "", null});
        equal(Arrays.asList("errCode", "errMsg", "result"), new ArrayList<>(digest.keySet()), "digest callback names");
        Map<String, Object> other = CallbackShape.toTree("IOtherCallback", new Object[] {5, "bad", 7L, true});
        equal(5, other.get("result"), "default result");
        equal("bad", other.get("errMsg"), "default errMsg");
        equal("7", other.get("arg2"), "positional long");
        equal(true, other.get("arg3"), "positional boolean");
        List<Object> listTree = Trees.list(msgs, "msgList");
        equal(1, listTree.size(), "callback list marshalled");
        Map<String, Object> latest = CallbackShape.toTree("IGetAioFirstViewLatestMsgCallback", new Object[] {0, "", list, true});
        equal(Arrays.asList("result", "errMsg", "msgList", "needContinue"), new ArrayList<>(latest.keySet()),
                "latest messages names");
        Map<String, Object> folder = CallbackShape.toTree("IGroupItemCallback", new Object[] {0, "", null});
        equal(Arrays.asList("result", "errMsg", "resultWithGroupItem"), new ArrayList<>(folder.keySet()),
                "group item names");
        Map<String, Object> counts = CallbackShape.toTree("IBatchGroupFileCountCallback",
                new Object[] {0, "", new ArrayList<>(Collections.singletonList(5L)), new ArrayList<>(Collections.singletonList(3))});
        equal(Collections.singletonList(3), counts.get("groupFileCounts"), "file count names");
    }
}
