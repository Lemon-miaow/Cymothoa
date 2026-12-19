package ipc.wire.core;

import java.util.ArrayList;
import java.util.HashMap;

/** Shapes mirroring kernel records: public fields, boxed optionals, enums by ordinal. */
final class Fixtures {
    private Fixtures() {}

    public enum Role { UNSPECIFIED, STRANGER, MEMBER, ADMIN, OWNER }

    public static final class Text {
        public String content = "";
        public int atType;
        public long atUid;
        public String atNtUid;
    }

    public static final class Reply {
        public long replayMsgId;
        public Long replayMsgSeq;
    }

    public static final class Element {
        public int elementType;
        public long elementId;
        public Text textElement;
        public Reply replyElement;
        public long serialVersionUID = 1;
    }

    public static final class Member {
        public static int sharedCounter = 7;
        public long uin;
        public String uid = "";
        public Role role = Role.values()[0];
        public byte[] honor = new byte[0];
        public boolean isRobot;
        public double score;
    }

    public static final class Holder {
        public ArrayList<Element> elements;
        public HashMap<Integer, String> attrs;
        public HashMap<String, Member> infos;
        public ArrayList<Long> ids;
        public Role[] roles;
    }

    public static final class Node {
        public String name = "";
        public Node next;
    }

    public static final class Contact {
        public int chatType;
        public String peerUid = "";
        public String guildId = "";
    }

    public interface Callback {
        void onResult(int code, String message, ArrayList<Element> elements);
    }

    public interface Service {
        void fetch(long id, ArrayList<Long> ids, Callback callback);

        HashMap<Long, String> lookup(String caller, ArrayList<Long> uins);

        void send(long msgId, Contact contact, ArrayList<Element> elements, HashMap<Integer, String> attrs, Callback cb);

        void silent(Callback callback);
    }

    interface Defaulted {
        int count();

        boolean ready();

        long id();

        String name();

        void fire(String what);
    }

    static final class ServiceImpl implements Service {
        long fetchedId;
        ArrayList<Long> fetchedIds;
        Contact sentContact;
        ArrayList<Element> sentElements;

        @Override
        public void fetch(long id, ArrayList<Long> ids, Callback callback) {
            fetchedId = id;
            fetchedIds = ids;
            ArrayList<Element> out = new ArrayList<>();
            out.add(new Element());
            callback.onResult(0, "", out);
        }

        @Override
        public HashMap<Long, String> lookup(String caller, ArrayList<Long> uins) {
            HashMap<Long, String> out = new HashMap<>();
            for (Long uin : uins) {
                out.put(uin, "u" + uin);
            }
            return out;
        }

        @Override
        public void send(long msgId, Contact contact, ArrayList<Element> elements, HashMap<Integer, String> attrs,
                Callback cb) {
            sentContact = contact;
            sentElements = elements;
            new Thread(() -> cb.onResult(5, "rejected", null)).start();
        }

        @Override
        public void silent(Callback callback) {
        }
    }
}
