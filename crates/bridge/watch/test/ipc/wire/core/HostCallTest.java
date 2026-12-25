package ipc.wire.core;

import static ipc.wire.core.CoreTest.check;
import static ipc.wire.core.CoreTest.equal;
import static ipc.wire.core.CoreTest.raises;

import ipc.wire.core.Fixtures.Defaulted;
import ipc.wire.core.Fixtures.ServiceImpl;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

final class HostCallTest {
    private HostCallTest() {}

    static void run() throws Exception {
        convertsArgumentsAndCollectsCallback();
        returnsDirectResults();
        surfacesAsyncCallbackErrors();
        reportsMissingMethodsAndBadArguments();
        timesOutSilentCallbacks();
        proxiesReturnTypeDefaults();
        refusesPayloadsItCannotName();
    }

    private static void convertsArgumentsAndCollectsCallback() throws Exception {
        ServiceImpl impl = new ServiceImpl();
        HostCall call = HostCall.start(impl, "fake.fetch", "fetch", Arrays.asList("42", Arrays.asList("1", 2L)));
        check(call.hasCallback(), "trailing callback detected");
        Map<String, Object> tree = Trees.object(call.resultTree(1000));
        equal(42L, impl.fetchedId, "string id converted to long");
        equal(Arrays.asList(1L, 2L), impl.fetchedIds, "list elements converted by generic type");
        equal(0, tree.get("result"), "callback code");
        equal(1, Trees.list(tree, "arg2").size(), "positional callback list");
    }

    private static void returnsDirectResults() throws Exception {
        HostCall call = HostCall.start(new ServiceImpl(), "fake.lookup", "lookup",
                Arrays.asList("caller", Collections.singletonList("5")));
        check(!call.hasCallback(), "direct call has no callback");
        equal(Collections.singletonMap("5", "u5"), call.resultTree(1000), "direct return marshalled");
        equal(Collections.singletonMap(9L, "u9"),
                Reflect.call(new ServiceImpl(), "lookup", "x", new ArrayList<>(Collections.singletonList(9L))),
                "Reflect.call on a package-private implementation");
    }

    private static void surfacesAsyncCallbackErrors() throws Exception {
        ServiceImpl impl = new ServiceImpl();
        Map<String, Object> contact = new LinkedHashMap<>();
        contact.put("chatType", 2);
        contact.put("peerUid", "12345");
        Map<String, Object> text = Collections.singletonMap("textElement", Collections.singletonMap("content", "hi"));
        HostCall call = HostCall.start(impl, "fake.send", "send",
                Arrays.asList(7L, contact, Collections.singletonList(text), Collections.emptyMap()));
        Object[] args = call.await(2000);
        equal(5, HostCall.code(args), "callback code from another thread");
        equal("rejected", HostCall.message(args), "callback message");
        equal("12345", impl.sentContact.peerUid, "record argument built");
        equal("hi", impl.sentElements.get(0).textElement.content, "record list argument built");
    }

    private static void reportsMissingMethodsAndBadArguments() {
        ServiceImpl impl = new ServiceImpl();
        raises(HostException.class, "host method unavailable: fake.nope",
                () -> HostCall.start(impl, "fake.nope", "nope", Collections.emptyList()), "missing method");
        check(unsupported(() -> HostCall.start(impl, "fake.nope", "nope", Collections.emptyList())),
                "missing method is unsupported");
        check(unsupported(() -> HostCall.start(null, "fake.fetch", "fetch", Collections.emptyList())),
                "missing service is unsupported");
        raises(HostException.class, "no fake.fetch overload takes 1 arguments",
                () -> HostCall.start(impl, "fake.fetch", "fetch", Collections.singletonList(1L)), "wrong arity");
        check(!unsupported(() -> HostCall.start(impl, "fake.fetch", "fetch", Collections.singletonList(1L))),
                "wrong arity is a plain failure");
        raises(HostException.class, "bad arguments for fake.fetch",
                () -> HostCall.start(impl, "fake.fetch", "fetch", Arrays.asList("x", Collections.emptyList())),
                "unconvertible argument");
        raises(HostException.class, "host method unavailable",
                () -> HostCall.start(null, "fake.fetch", "fetch", Collections.emptyList()), "null service");
    }

    private static boolean unsupported(CoreTest.Action action) {
        try {
            action.run();
            return false;
        } catch (Exception e) {
            return e instanceof HostException && ((HostException) e).isUnsupported();
        }
    }

    private static void timesOutSilentCallbacks() throws Exception {
        HostCall call = HostCall.start(new ServiceImpl(), "fake.silent", "silent", Collections.emptyList());
        raises(HostException.class, "timed out: fake.silent", () -> call.await(50), "callback timeout");
    }

    private static void proxiesReturnTypeDefaults() {
        List<String> seen = new ArrayList<>();
        Defaulted proxy = (Defaulted) ProxyHandler.create(Defaulted.class, new ProxyHandler() {
            @Override
            protected void handle(String method, Object[] args) {
                seen.add(method);
                throw new IllegalStateException("must not escape");
            }
        });
        equal(0, proxy.count(), "int default");
        equal(false, proxy.ready(), "boolean default");
        equal(0L, proxy.id(), "long default");
        equal(null, proxy.name(), "object default");
        proxy.fire("x");
        equal(Arrays.asList("count", "ready", "id", "name", "fire"), seen, "every method reaches the handler");
        check(proxy.equals(proxy) && !proxy.equals(new Object()), "identity equals");
        equal(System.identityHashCode(proxy), proxy.hashCode(), "identity hash");
        check(proxy.toString().startsWith("Proxy@"), "toString handled locally");
    }

    private static void refusesPayloadsItCannotName() {
        ServiceImpl impl = new ServiceImpl();
        check(unsupported(() -> HostCall.start(impl, "album.getAlbumList", "fetch",
                Arrays.asList("42", Collections.emptyList()))), "unnamed payload is unsupported");
        equal(0L, impl.fetchedId, "refused before the host was called");
    }
}
