// LD_PRELOAD heap tracker: live bytes per allocation call stack.
// Build: cc -O2 -shared -fPIC -o memtrack.so memtrack.c -ldl
// Run:   MEMTRACK_OUT=/path/report.txt LD_PRELOAD=./memtrack.so program...
// Dump:  kill -USR2 <pid>   (writes live-bytes-per-stack table + /proc/self/maps)
#define _GNU_SOURCE
#include <dlfcn.h>
#include <execinfo.h>
#include <malloc.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define DEPTH 10
#define SITES (1 << 16)
#define PTRS (1 << 24) // open-addressing table; must exceed live allocation count

typedef struct { void *pc[DEPTH]; int n; size_t live, count; } Site;
typedef struct { void *p; uint32_t site; size_t size; } Slot;

static Site *sites;
static Slot *ptrs;
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static __thread int busy;
static void *(*real_malloc)(size_t), *(*real_calloc)(size_t, size_t), *(*real_realloc)(void *, size_t);
static void (*real_free)(void *);
static int (*real_memalign)(void **, size_t, size_t);
static void *(*real_aligned_alloc)(size_t, size_t);
static char boot[1 << 16];
static size_t boot_used;
static volatile sig_atomic_t dump_req;

static int initializing;
static void init(void) {
    if (real_malloc || initializing) return;
    initializing = 1; // allocations made by dlsym itself come from the boot buffer
    sites = mmap(0, sizeof(Site) * SITES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    ptrs = mmap(0, sizeof(Slot) * PTRS, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    void *m = dlsym(RTLD_NEXT, "malloc");
    real_calloc = dlsym(RTLD_NEXT, "calloc");
    real_realloc = dlsym(RTLD_NEXT, "realloc");
    real_free = dlsym(RTLD_NEXT, "free");
    real_memalign = dlsym(RTLD_NEXT, "posix_memalign");
    real_aligned_alloc = dlsym(RTLD_NEXT, "aligned_alloc");
    real_malloc = m; // published last: non-null means every pointer is ready
    initializing = 0;
}
static void *boot_alloc(size_t n) { void *p = boot + boot_used; boot_used += (n + 15) & ~15; return memset(p, 0, n); }

static uint64_t h64(uint64_t x) { x ^= x >> 33; x *= 0xff51afd7ed558ccdULL; x ^= x >> 33; return x; }

static uint32_t site_for(void **pc, int n) {
    uint64_t h = 0;
    for (int i = 0; i < n; i++) h = h64(h ^ (uint64_t)pc[i]);
    for (uint32_t i = h & (SITES - 1);; i = (i + 1) & (SITES - 1)) {
        Site *s = &sites[i];
        if (s->n == 0) { memcpy(s->pc, pc, sizeof(void *) * n); s->n = n; return i; }
        if (s->n == n && !memcmp(s->pc, pc, sizeof(void *) * n)) return i;
    }
}

static void dump(void);

static void record(void *p, size_t size) {
    if (!p || busy) return;
    busy = 1;
    void *pc[DEPTH + 2];
    int n = backtrace(pc, DEPTH + 2) - 2;
    if (n < 1) n = 1;
    pthread_mutex_lock(&mu);
    uint32_t s = site_for(pc + 2, n > DEPTH ? DEPTH : n);
    sites[s].live += size; sites[s].count++;
    for (uint64_t i = h64((uint64_t)p) & (PTRS - 1);; i = (i + 1) & (PTRS - 1))
        if (ptrs[i].p == 0 || ptrs[i].p == (void *)1) { ptrs[i] = (Slot){p, s, size}; break; }
    pthread_mutex_unlock(&mu);
    if (dump_req) { dump_req = 0; dump(); }
    busy = 0;
}

static void forget(void *p) {
    if (!p) return;
    pthread_mutex_lock(&mu);
    for (uint64_t i = h64((uint64_t)p) & (PTRS - 1); ptrs[i].p; i = (i + 1) & (PTRS - 1))
        if (ptrs[i].p == p) {
            sites[ptrs[i].site].live -= ptrs[i].size; sites[ptrs[i].site].count--;
            ptrs[i].p = (void *)1; // tombstone
            break;
        }
    pthread_mutex_unlock(&mu);
}

static void dump(void) {
    const char *path = getenv("MEMTRACK_OUT");
    FILE *f = fopen(path ? path : "/tmp/memtrack.txt", "w");
    if (!f) return;
    pthread_mutex_lock(&mu);
    for (int i = 0; i < SITES; i++) {
        Site *s = &sites[i];
        if (s->n == 0 || s->live < 65536) continue;
        fprintf(f, "SITE %zu %zu", s->live, s->count);
        for (int j = 0; j < s->n; j++) fprintf(f, " %p", s->pc[j]);
        fputc('\n', f);
    }
    pthread_mutex_unlock(&mu);
    FILE *m = fopen("/proc/self/maps", "r");
    char line[4096];
    while (m && fgets(line, sizeof line, m)) fprintf(f, "MAP %s", line);
    if (m) fclose(m);
    fclose(f);
}

static void on_usr2(int sig) { (void)sig; dump_req = 1; }
__attribute__((constructor)) static void ctor(void) { init(); signal(SIGUSR2, on_usr2); }

#define IS_BOOT(p) ((char *)(p) >= boot && (char *)(p) < boot + sizeof boot)
#define READY() (real_malloc || (init(), real_malloc))
void *malloc(size_t n) {
    if (!READY()) return boot_alloc(n);
    void *p = real_malloc(n); record(p, n); return p;
}
void *calloc(size_t a, size_t b) {
    if (!READY()) return boot_alloc(a * b);
    void *p = real_calloc(a, b); record(p, a * b); return p;
}
void *realloc(void *o, size_t n) {
    if (!READY() || IS_BOOT(o)) { void *p = malloc(n); if (o) memcpy(p, o, n); return p; } // shortcut: may over-read a small boot block, boot is static so safe
    forget(o); void *p = real_realloc(o, n); record(p, n); return p;
}
void free(void *p) {
    if (!p || IS_BOOT(p) || !READY()) return;
    forget(p); real_free(p);
}
int posix_memalign(void **r, size_t a, size_t n) {
    if (!READY()) { *r = boot_alloc(n + a); *r = (void *)(((uintptr_t)*r + a - 1) & ~(uintptr_t)(a - 1)); return 0; }
    int e = real_memalign(r, a, n); if (!e) record(*r, n); return e;
}
void *aligned_alloc(size_t a, size_t n) { void *p; return posix_memalign(&p, a, n) ? 0 : p; }
void *memalign(size_t a, size_t n) { void *p; return posix_memalign(&p, a, n) ? 0 : p; }
