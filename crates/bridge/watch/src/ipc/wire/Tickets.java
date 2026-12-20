package ipc.wire;

import ipc.wire.core.HostException;
import ipc.wire.core.PromiseCall;
import ipc.wire.core.Reflect;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** Web cookies (skey, pskey) from the host's own wtlogin ticket store, pskey refreshed by the host when it expires. */
final class Tickets {
    static final String DEFAULT_DOMAIN = "qun.qq.com";
    private static final long QQ_APP_ID = 16L;
    private static final int SKEY_TICKET = 4096;
    private static final long WAIT_MS = 10_000;

    private final Bridge bridge;

    Tickets(Bridge bridge) {
        this.bridge = bridge;
    }

    /** Answers in the desktop shape {domainPskeyMap: {domain: pskey}, uin}. */
    Map<String, Object> pskeys(List<Object> requested) throws Exception {
        List<String> domains = new ArrayList<>();
        for (Object domain : requested) {
            String name = domain == null ? "" : String.valueOf(domain).trim();
            if (!name.isEmpty()) {
                domains.add(name);
            }
        }
        if (domains.isEmpty()) {
            domains.add(DEFAULT_DOMAIN);
        }
        String account = account();
        Object ticket = fetch(bridge.host.tickets(bridge.host.runtime()), account, domains);
        Map<String, Object> keys = new LinkedHashMap<>();
        for (String domain : domains) {
            keys.put(domain, pskey(ticket, domain));
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("domainPskeyMap", keys);
        out.put("uin", account);
        return out;
    }

    String pskey(String domain) throws Exception {
        Map<?, ?> keys = (Map<?, ?>) pskeys(Collections.<Object>singletonList(domain)).get("domainPskeyMap");
        return (String) keys.get(domain);
    }

    /** Reads skey through the runtime service, which skips the manager's fake-skey substitution. */
    Map<String, Object> skey() throws Exception {
        String account = account();
        Object ticket = Reflect.call(bridge.host.tickets(bridge.host.runtime()), "getLocalTicket", account, SKEY_TICKET);
        Object sig = ticket == null ? null : Reflect.field(ticket, "_sig");
        if (!(sig instanceof byte[]) || ((byte[]) sig).length == 0) {
            throw new HostException("host returned no skey");
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("uin", account);
        out.put("skey", new String((byte[]) sig, StandardCharsets.UTF_8));
        return out;
    }

    private String account() throws Exception {
        Object runtime = bridge.host.runtime();
        String account = runtime == null ? null : bridge.host.account(runtime);
        if (account == null || account.isEmpty() || "0".equals(account)) {
            throw new HostException("not logged in");
        }
        return account;
    }

    // The host rewrites the domain array while checking expiry, so every call gets a fresh one.
    private Object fetch(Object service, String account, List<String> domains) throws Exception {
        PromiseCall call = new PromiseCall("pskey fetch");
        Object promise = call.promise(bridge.host.type(Host.TICKET_PROMISE));
        Object returned = Reflect.call(service, "getPskey", account, QQ_APP_ID, domains.toArray(new String[0]), promise);
        return call.await(returned, WAIT_MS);
    }

    private static String pskey(Object ticket, String domain) throws Exception {
        Object keys = ticket == null ? null : Reflect.field(ticket, "_pskey_map");
        Object raw = keys instanceof Map ? ((Map<?, ?>) keys).get(domain) : null;
        if (raw instanceof byte[] && ((byte[]) raw).length > 0) {
            return new String((byte[]) raw, StandardCharsets.UTF_8);
        }
        throw new HostException("host returned no pskey for " + domain);
    }
}
