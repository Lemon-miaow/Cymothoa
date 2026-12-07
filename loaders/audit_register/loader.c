#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

typedef void *napi_env;
typedef void *napi_value;
typedef int napi_status;
typedef napi_value (*napi_register_fn)(napi_env, napi_value);

typedef struct {
  int nm_version;
  unsigned int nm_flags;
  const char *nm_filename;
  napi_register_fn nm_register_func;
  const char *nm_modname;
  void *nm_priv;
  void *reserved[4];
} napi_module;

typedef void (*register_fn)(napi_module *);
typedef napi_status (*create_str_fn)(napi_env, const char *, size_t, napi_value *);
typedef napi_status (*run_script_fn)(napi_env, napi_value, napi_value *);
typedef napi_status (*call_fn)(napi_env, napi_value, napi_value, size_t, const napi_value *, napi_value *);
typedef napi_status (*get_undef_fn)(napi_env, napi_value *);
typedef napi_status (*is_exc_fn)(napi_env, bool *);
typedef napi_status (*clear_exc_fn)(napi_env, napi_value *);
typedef napi_status (*typeof_fn)(napi_env, napi_value, int *);

#define MAX_SCRIPT_BYTES (256u * 1024u)
#define SOCK_ENV_KEY "APP_IPC_SOCK"
#define NAPI_TYPE_OBJECT 6
#define NAPI_TYPE_FUNCTION 7

static int g_is_main = 0;
static int g_registered = 0;
static register_fn g_orig_register = NULL;
static napi_register_fn g_orig_init = NULL;
static napi_module g_mod_copy;
static create_str_fn g_create_str = NULL;
static run_script_fn g_run_script = NULL;
static call_fn g_call_fn = NULL;
static get_undef_fn g_get_undef = NULL;
static is_exc_fn g_is_exc = NULL;
static clear_exc_fn g_clear_exc = NULL;
static typeof_fn g_typeof = NULL;

static inline uintptr_t dyn_ptr(const struct link_map *map, uintptr_t val) {
  return (map->l_addr && val < map->l_addr) ? (map->l_addr + val) : val;
}

static uint32_t gnu_hash(const char *s) {
  uint32_t h = 5381;
  for (const unsigned char *p = (const unsigned char *)s; *p; p++) h = (h << 5) + h + *p;
  return h;
}

static void *lookup_gnu(const struct link_map *map, const Elf64_Sym *symtab,
                        const char *strtab, const uint32_t *ghash, const char *name) {
  uint32_t nbuckets = ghash[0], symoffset = ghash[1], bloom_size = ghash[2];
  if (nbuckets == 0) return NULL;
  const uint32_t *buckets = (const uint32_t *)((const uint64_t *)(ghash + 4) + bloom_size);
  const uint32_t *chains = buckets + nbuckets;
  uint32_t h = gnu_hash(name), idx = buckets[h % nbuckets];
  if (idx < symoffset) return NULL;
  for (;; idx++) {
    const Elf64_Sym *s = &symtab[idx];
    uint32_t ch = chains[idx - symoffset];
    if ((h | 1u) == (ch | 1u) && strcmp(strtab + s->st_name, name) == 0) {
      return s->st_shndx != SHN_UNDEF ? (void *)(map->l_addr + s->st_value) : NULL;
    }
    if (ch & 1u) return NULL;
  }
}

static void *lookup_elf_sym(const struct link_map *map, const char *name) {
  const Elf64_Sym *symtab = NULL;
  const char *strtab = NULL;
  const uint32_t *ghash = NULL, *sysv = NULL;
  for (const Elf64_Dyn *d = map->l_ld; d && d->d_tag != DT_NULL; d++) {
    if (d->d_tag == DT_SYMTAB) symtab = (const Elf64_Sym *)dyn_ptr(map, d->d_un.d_ptr);
    else if (d->d_tag == DT_STRTAB) strtab = (const char *)dyn_ptr(map, d->d_un.d_ptr);
    else if (d->d_tag == DT_GNU_HASH) ghash = (const uint32_t *)dyn_ptr(map, d->d_un.d_ptr);
    else if (d->d_tag == DT_HASH) sysv = (const uint32_t *)dyn_ptr(map, d->d_un.d_ptr);
  }
  if (!symtab || !strtab) return NULL;
  if (ghash) return lookup_gnu(map, symtab, strtab, ghash, name);
  if (!sysv) return NULL;
  for (uint32_t i = 0; i < sysv[1]; i++) {
    if (symtab[i].st_shndx != SHN_UNDEF && strcmp(strtab + symtab[i].st_name, name) == 0) {
      return (void *)(map->l_addr + symtab[i].st_value);
    }
  }
  return NULL;
}

static int read_exact(int fd, void *buf, size_t len) {
  unsigned char *p = (unsigned char *)buf;
  while (len > 0) {
    ssize_t n = read(fd, p, len);
    if (n < 0 && errno == EINTR) continue;
    if (n <= 0) return -1;
    p += (size_t)n;
    len -= (size_t)n;
  }
  return 0;
}

static int write_exact(int fd, const void *buf, size_t len) {
  const unsigned char *p = (const unsigned char *)buf;
  while (len > 0) {
    ssize_t n = write(fd, p, len);
    if (n < 0 && errno == EINTR) continue;
    if (n <= 0) return -1;
    p += (size_t)n;
    len -= (size_t)n;
  }
  return 0;
}

static int connect_with_retry(int fd, const struct sockaddr_un *addr) {
  for (int attempt = 0; attempt < 10; attempt++) {
    int rc = connect(fd, (const struct sockaddr *)addr, sizeof(*addr));
    if (rc == 0) return 0;
    if (errno == EINTR) continue;
    if (errno != ENOENT && errno != ECONNREFUSED) return -1;
    usleep(100000);
  }
  return -1;
}

static char *fetch_bootstrap(const char *sock_path, size_t *out_len) {
  struct sockaddr_un addr;
  if (!sock_path || strlen(sock_path) >= sizeof(addr.sun_path)) return NULL;
  int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
  if (fd < 0) return NULL;

  struct timeval tv = {.tv_sec = 2, .tv_usec = 0};
  (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
  (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
  memset(&addr, 0, sizeof(addr));
  addr.sun_family = AF_UNIX;
  memcpy(addr.sun_path, sock_path, strlen(sock_path) + 1);

  unsigned char req = 'B';
  uint32_t len = 0;
  if (connect_with_retry(fd, &addr) != 0 || write_exact(fd, &req, 1) != 0 ||
      read_exact(fd, &len, sizeof(len)) != 0 || len == 0 || len > MAX_SCRIPT_BYTES) {
    close(fd);
    return NULL;
  }
  char *script = (char *)malloc(len + 1);
  if (!script || read_exact(fd, script, len) != 0) {
    free(script);
    close(fd);
    return NULL;
  }
  script[len] = '\0';
  close(fd);
  *out_len = len;
  return script;
}

static void clear_pending_exception(napi_env env) {
  bool pending = false;
  napi_value ignored = NULL;
  if (g_is_exc && g_clear_exc && g_is_exc(env, &pending) == 0 && pending) {
    (void)g_clear_exc(env, &ignored);
  }
}

static napi_value my_init(napi_env env, napi_value exports) {
  napi_value real_exports = g_orig_init(env, exports);
  bool host_exc = false;
  if (g_is_exc && g_is_exc(env, &host_exc) == 0 && host_exc) return real_exports;
  if (!g_create_str || !g_run_script || !g_call_fn || !g_get_undef) return real_exports;

  const char *sock_path = getenv(SOCK_ENV_KEY);
  size_t script_len = 0;
  char *script = fetch_bootstrap(sock_path, &script_len);
  if (!script) return real_exports;

  napi_value js_src = NULL, fn_val = NULL, undef = NULL, sock_val = NULL, proxied = NULL;
  napi_status st = g_create_str(env, script, script_len, &js_src);
  free(script);
  if (st == 0) st = g_run_script(env, js_src, &fn_val);
  if (st == 0) st = g_get_undef(env, &undef);
  if (st == 0) st = g_create_str(env, sock_path, strlen(sock_path), &sock_val);
  if (st == 0) {
    napi_value argv[2] = {real_exports, sock_val};
    st = g_call_fn(env, undef, fn_val, 2, argv, &proxied);
  }
  int vtype = -1;
  if (st == 0 && proxied && g_typeof && g_typeof(env, proxied, &vtype) == 0 &&
      (vtype == NAPI_TYPE_OBJECT || vtype == NAPI_TYPE_FUNCTION)) {
    return proxied;
  }
  clear_pending_exception(env);
  return real_exports;
}

static void my_register(napi_module *mod) {
  if (!mod || !mod->nm_register_func ||
      __atomic_exchange_n(&g_registered, 1, __ATOMIC_ACQ_REL) != 0) {
    g_orig_register(mod);
    return;
  }
  /* Copy module descriptor to avoid mutating wrapper.node data pages. */
  g_mod_copy = *mod;
  g_orig_init = mod->nm_register_func;
  g_mod_copy.nm_register_func = my_init;
  g_orig_register(&g_mod_copy);
}

static int is_main_host_process(void) {
  int fd = open("/proc/self/cmdline", O_RDONLY | O_CLOEXEC);
  if (fd < 0) return 0;
  size_t cap = 4096, len = 0;
  char *buf = (char *)malloc(cap);
  if (!buf) { close(fd); return 0; }
  for (;;) {
    if (len + 1 >= cap) {
      if (cap >= 65536) break;
      cap *= 2;
      char *next = (char *)realloc(buf, cap);
      if (!next) { free(buf); close(fd); return 0; }
      buf = next;
    }
    ssize_t n = read(fd, buf + len, cap - len - 1);
    if (n < 0 && errno == EINTR) continue;
    if (n <= 0) break;
    len += (size_t)n;
  }
  close(fd);
  buf[len] = '\0';

  int is_host = 0, is_child = 0;
  for (size_t i = 0; i < len;) {
    const char *arg = buf + i;
    if (i == 0 && strstr(arg, "/QQ/qq") != NULL) is_host = 1;
    if (strncmp(arg, "--type=", 7) == 0) is_child = 1;
    i += strlen(arg) + 1;
  }
  free(buf);
  return is_host && !is_child;
}

__attribute__((visibility("default")))
unsigned int la_version(unsigned int version) {
  (void)version;
  g_is_main = is_main_host_process();
  return LAV_CURRENT;
}

__attribute__((visibility("default")))
unsigned int la_objopen(struct link_map *map, Lmid_t lmid, uintptr_t *cookie) {
  (void)cookie;
  if (!g_is_main || lmid != LM_ID_BASE || !map || !map->l_name) return 0;
  if (map->l_name[0] == '\0') {
    g_create_str = (create_str_fn)lookup_elf_sym(map, "napi_create_string_utf8");
    g_run_script = (run_script_fn)lookup_elf_sym(map, "napi_run_script");
    g_call_fn = (call_fn)lookup_elf_sym(map, "napi_call_function");
    g_get_undef = (get_undef_fn)lookup_elf_sym(map, "napi_get_undefined");
    g_is_exc = (is_exc_fn)lookup_elf_sym(map, "napi_is_exception_pending");
    g_clear_exc = (clear_exc_fn)lookup_elf_sym(map, "napi_get_and_clear_last_exception");
    g_typeof = (typeof_fn)lookup_elf_sym(map, "napi_typeof");
    return LA_FLG_BINDTO;
  }
  return strstr(map->l_name, "wrapper.node") != NULL ? LA_FLG_BINDFROM : 0;
}

__attribute__((visibility("default")))
uintptr_t la_symbind64(Elf64_Sym *sym, unsigned int ndx, uintptr_t *refcook,
                       uintptr_t *defcook, unsigned int *flags, const char *symname) {
  (void)ndx; (void)refcook; (void)defcook; (void)flags;
  if (g_is_main && symname && strcmp(symname, "qq_magic_napi_register") == 0) {
    g_orig_register = (register_fn)sym->st_value;
    return (uintptr_t)&my_register;
  }
  return sym->st_value;
}
