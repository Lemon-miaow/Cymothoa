#include <stdint.h>

typedef int32_t jint;
typedef int8_t jbyte;
typedef void *jobject;
typedef void *jmethodID;
typedef void *jfieldID;
typedef const struct JNINativeInterface *JNIEnv;
typedef const struct JNIInvokeInterface *JavaVM;

// Padding arrays keep each entry at its jni.h vtable index.
struct JNINativeInterface {
  void *r0[6];
  jobject (*FindClass)(JNIEnv *, const char *);
  void *r7[10];
  void (*ExceptionClear)(JNIEnv *);
  void *r18[10];
  jobject (*NewObject)(JNIEnv *, jobject, jmethodID, ...);
  void *r29[4];
  jmethodID (*GetMethodID)(JNIEnv *, jobject, const char *, const char *);
  jobject (*CallObjectMethod)(JNIEnv *, jobject, jmethodID, ...);
  void *r35[26];
  void (*CallVoidMethod)(JNIEnv *, jobject, jmethodID, ...);
  void *r62[51];
  jmethodID (*GetStaticMethodID)(JNIEnv *, jobject, const char *, const char *);
  jobject (*CallStaticObjectMethod)(JNIEnv *, jobject, jmethodID, ...);
  void *r115[26];
  void (*CallStaticVoidMethod)(JNIEnv *, jobject, jmethodID, ...);
  void *r142[2];
  jfieldID (*GetStaticFieldID)(JNIEnv *, jobject, const char *, const char *);
  jobject (*GetStaticObjectField)(JNIEnv *, jobject, jfieldID);
  void *r146[21];
  jobject (*NewStringUTF)(JNIEnv *, const char *);
  void *r168[8];
  jobject (*NewByteArray)(JNIEnv *, jint);
  void *r177[23];
  void (*GetByteArrayRegion)(JNIEnv *, jobject, jint, jint, jbyte *);
  void *r201[27];
  uint8_t (*ExceptionCheck)(JNIEnv *);
};

struct JNIInvokeInterface {
  void *r0[6];
  jint (*GetEnv)(JavaVM *, void **, jint);
};

#define JNI_VERSION_1_6 0x00010006
#define MAX_PAYLOAD_BYTES (256u * 1024u)
#define READ_TIMEOUT_MS 5000
#define ENTRY_CLASS "ipc.wire.Entry"
#define NS_SIG "Landroid/net/LocalSocketAddress$Namespace;"

static int pending(JNIEnv *env) {
  if (!(*env)->ExceptionCheck(env)) return 0;
  (*env)->ExceptionClear(env);
  return 1;
}

static int failed(JNIEnv *env, const void *ref) {
  return pending(env) || ref == 0;
}

static jobject host_class_loader(JNIEnv *env) {
  jobject at = (*env)->FindClass(env, "android/app/ActivityThread");
  if (failed(env, at)) return 0;
  jmethodID current = (*env)->GetStaticMethodID(env, at, "currentApplication", "()Landroid/app/Application;");
  if (failed(env, current)) return 0;
  jobject app = (*env)->CallStaticObjectMethod(env, at, current);
  if (failed(env, app)) return 0;
  jobject ctx = (*env)->FindClass(env, "android/content/Context");
  if (failed(env, ctx)) return 0;
  jmethodID get = (*env)->GetMethodID(env, ctx, "getClassLoader", "()Ljava/lang/ClassLoader;");
  if (failed(env, get)) return 0;
  jobject loader = (*env)->CallObjectMethod(env, app, get);
  return failed(env, loader) ? 0 : loader;
}

// Each JNI call below runs only after the previous one returned non-null without throwing.
static int connect_socket(JNIEnv *env, jobject sock_cls, jobject sock, const char *path) {
  jobject ns_cls = (*env)->FindClass(env, "android/net/LocalSocketAddress$Namespace");
  jobject addr_cls = failed(env, ns_cls) ? 0 : (*env)->FindClass(env, "android/net/LocalSocketAddress");
  jfieldID fs = failed(env, addr_cls) ? 0 : (*env)->GetStaticFieldID(env, ns_cls, "FILESYSTEM", NS_SIG);
  jmethodID addr_ctor =
      failed(env, fs) ? 0 : (*env)->GetMethodID(env, addr_cls, "<init>", "(Ljava/lang/String;" NS_SIG ")V");
  jmethodID connect = failed(env, addr_ctor)
                          ? 0
                          : (*env)->GetMethodID(env, sock_cls, "connect", "(Landroid/net/LocalSocketAddress;)V");
  jmethodID timeout = failed(env, connect) ? 0 : (*env)->GetMethodID(env, sock_cls, "setSoTimeout", "(I)V");
  jobject ns = failed(env, timeout) ? 0 : (*env)->GetStaticObjectField(env, ns_cls, fs);
  jobject jpath = failed(env, ns) ? 0 : (*env)->NewStringUTF(env, path);
  jobject addr = failed(env, jpath) ? 0 : (*env)->NewObject(env, addr_cls, addr_ctor, jpath, ns);
  if (failed(env, addr)) return 0;
  (*env)->CallVoidMethod(env, sock, connect, addr);
  if (pending(env)) return 0;
  (*env)->CallVoidMethod(env, sock, timeout, (jint)READ_TIMEOUT_MS);
  return !pending(env);
}

static jobject read_frame(JNIEnv *env, jobject sock_cls, jobject sock) {
  jmethodID get_out = (*env)->GetMethodID(env, sock_cls, "getOutputStream", "()Ljava/io/OutputStream;");
  jmethodID get_in =
      failed(env, get_out) ? 0 : (*env)->GetMethodID(env, sock_cls, "getInputStream", "()Ljava/io/InputStream;");
  jobject out_cls = failed(env, get_in) ? 0 : (*env)->FindClass(env, "java/io/OutputStream");
  jobject din_cls = failed(env, out_cls) ? 0 : (*env)->FindClass(env, "java/io/DataInputStream");
  jmethodID write = failed(env, din_cls) ? 0 : (*env)->GetMethodID(env, out_cls, "write", "(I)V");
  jmethodID din_ctor =
      failed(env, write) ? 0 : (*env)->GetMethodID(env, din_cls, "<init>", "(Ljava/io/InputStream;)V");
  jmethodID read_fully = failed(env, din_ctor) ? 0 : (*env)->GetMethodID(env, din_cls, "readFully", "([B)V");
  jobject out = failed(env, read_fully) ? 0 : (*env)->CallObjectMethod(env, sock, get_out);
  if (failed(env, out)) return 0;
  (*env)->CallVoidMethod(env, out, write, (jint)'B');
  if (pending(env)) return 0;
  jobject in = (*env)->CallObjectMethod(env, sock, get_in);
  jobject din = failed(env, in) ? 0 : (*env)->NewObject(env, din_cls, din_ctor, in);
  jobject header = failed(env, din) ? 0 : (*env)->NewByteArray(env, 4);
  if (failed(env, header)) return 0;
  (*env)->CallVoidMethod(env, din, read_fully, header);
  if (pending(env)) return 0;
  jbyte b[4];
  (*env)->GetByteArrayRegion(env, header, 0, 4, b);
  uint32_t len = (uint32_t)(uint8_t)b[0] | (uint32_t)(uint8_t)b[1] << 8 |
                 (uint32_t)(uint8_t)b[2] << 16 | (uint32_t)(uint8_t)b[3] << 24;
  if (pending(env) || len == 0 || len > MAX_PAYLOAD_BYTES) return 0;
  jobject body = (*env)->NewByteArray(env, (jint)len);
  if (failed(env, body)) return 0;
  (*env)->CallVoidMethod(env, din, read_fully, body);
  return pending(env) ? 0 : body;
}

static jobject fetch_payload(JNIEnv *env, const char *path) {
  jobject sock_cls = (*env)->FindClass(env, "android/net/LocalSocket");
  jmethodID ctor = failed(env, sock_cls) ? 0 : (*env)->GetMethodID(env, sock_cls, "<init>", "()V");
  jmethodID close = failed(env, ctor) ? 0 : (*env)->GetMethodID(env, sock_cls, "close", "()V");
  jobject sock = failed(env, close) ? 0 : (*env)->NewObject(env, sock_cls, ctor);
  if (failed(env, sock)) return 0;
  jobject body = connect_socket(env, sock_cls, sock, path) ? read_frame(env, sock_cls, sock) : 0;
  (*env)->CallVoidMethod(env, sock, close);
  (void)pending(env);
  return body;
}

static int start_entry(JNIEnv *env, jobject loader, jobject payload, const char *path) {
  jobject buf_cls = (*env)->FindClass(env, "java/nio/ByteBuffer");
  jobject imc_cls = failed(env, buf_cls) ? 0 : (*env)->FindClass(env, "dalvik/system/InMemoryDexClassLoader");
  jobject cl_cls = failed(env, imc_cls) ? 0 : (*env)->FindClass(env, "java/lang/ClassLoader");
  jmethodID wrap =
      failed(env, cl_cls) ? 0 : (*env)->GetStaticMethodID(env, buf_cls, "wrap", "([B)Ljava/nio/ByteBuffer;");
  jmethodID imc_ctor = failed(env, wrap) ? 0
                                         : (*env)->GetMethodID(env, imc_cls, "<init>",
                                                               "(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V");
  jmethodID load = failed(env, imc_ctor)
                       ? 0
                       : (*env)->GetMethodID(env, cl_cls, "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;");
  jobject buf = failed(env, load) ? 0 : (*env)->CallStaticObjectMethod(env, buf_cls, wrap, payload);
  jobject imc = failed(env, buf) ? 0 : (*env)->NewObject(env, imc_cls, imc_ctor, buf, loader);
  jobject name = failed(env, imc) ? 0 : (*env)->NewStringUTF(env, ENTRY_CLASS);
  jobject entry = failed(env, name) ? 0 : (*env)->CallObjectMethod(env, imc, load, name);
  if (failed(env, entry)) return -1;
  jmethodID start = (*env)->GetStaticMethodID(env, entry, "start", "(Ljava/lang/String;)V");
  jobject jpath = failed(env, start) ? 0 : (*env)->NewStringUTF(env, path);
  if (failed(env, jpath)) return -1;
  (*env)->CallStaticVoidMethod(env, entry, start, jpath);
  return pending(env) ? -1 : 0;
}

__attribute__((visibility("default"))) jint Agent_OnAttach(JavaVM *vm, char *options, void *reserved) {
  (void)reserved;
  JNIEnv *env = 0;
  if (!options || options[0] != '/' || (*vm)->GetEnv(vm, (void **)&env, JNI_VERSION_1_6) != 0) return -1;
  jobject loader = host_class_loader(env);
  jobject payload = loader ? fetch_payload(env, options) : 0;
  return payload ? start_entry(env, loader, payload, options) : -1;
}
