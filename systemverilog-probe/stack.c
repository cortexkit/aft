#define _GNU_SOURCE
#include <ucontext.h>
#include <dlfcn.h>
#include <execinfo.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define PATTERN 0xA5A5A5A5A5A5A5A5ULL
#define MAX_THREADS 1024

static int aft_path(char *executable, size_t size) {
    ssize_t len = readlink("/proc/self/exe", executable, size - 1);
    if (len < 4 || memcmp(executable + len - 4, "/aft", 4)) return 0;
    executable[len] = '\0';
    return 1;
}

static int log_fd(void) {
    static int fd = -2;
    if (fd == -2) {
        const char *path = getenv("AFT_PROBE_LOG");
        fd = path ? open(path, O_WRONLY | O_CREAT | O_APPEND, 0644) : 2;
        if (fd < 0) fd = 2;
    }
    return fd;
}

struct slot {
    int used;
    pthread_t thread;
    uintptr_t low, high;
    size_t peak;
    long tid;
    char name[16];
};
static struct slot slots[MAX_THREADS];
static pthread_mutex_t slots_lock = PTHREAD_MUTEX_INITIALIZER;

static size_t measure(struct slot *s) {
    uint64_t *word = (uint64_t *)s->low;
    while ((uintptr_t)word < s->high && *word == PATTERN) ++word;
    return s->high - (uintptr_t)word;
}

static void report(struct slot *s, const char *why) {
    size_t used = measure(s);
    if (used > s->peak) s->peak = used;
    char name[16] = "";
    if (pthread_getname_np(s->thread, name, sizeof(name)) == 0 && name[0]) memcpy(s->name, name, 16);
    dprintf(log_fd(), "PROBE USAGE %s tid=%ld thread=%s peak_kib=%zu size_kib=%zu\n", why, s->tid,
            s->name, s->peak / 1024, (s->high - s->low) / 1024);
}

static __thread uintptr_t sampled_high, sampled_deepest;
static void sample(int signal, siginfo_t *info, void *raw) {
    (void)signal; (void)info;
    ucontext_t *ctx = raw;
    uintptr_t sp = (uintptr_t)ctx->uc_mcontext.gregs[REG_RSP];
    if (!sampled_high || sp >= sampled_high) return;
    uintptr_t depth = sampled_high - sp;
    if (depth < sampled_deepest + 24 * 1024 || depth < 200 * 1024) return;
    sampled_deepest = depth;
    void *stack[400];
    int count = backtrace(stack, 400);
    char line[16384];
    int at = snprintf(line, sizeof(line), "PROBE DEEP tid=%ld depth_kib=%zu frames=", syscall(SYS_gettid), (size_t)(depth / 1024));
    for (int i = 0; i < count && at < (int)sizeof(line) - 40; ++i) {
        Dl_info d;
        if (dladdr(stack[i], &d) && strstr(d.dli_fname, "/aft"))
            at += snprintf(line + at, sizeof(line) - at, "%p,", (char *)stack[i] - (char *)d.dli_fbase);
    }
    dprintf(log_fd(), "%s\n", line);
}

static void *monitor(void *unused) {
    (void)unused;
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = sample;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    int (*apply)(int, const struct sigaction *, struct sigaction *) = dlsym(RTLD_NEXT, "sigaction");
    apply(SIGRTMIN + 7, &sa, NULL);
    for (unsigned round = 0;; ++round) {
        struct timespec delay = {0, 1000 * 1000};
        nanosleep(&delay, NULL);
        pthread_mutex_lock(&slots_lock);
        for (int i = 0; i < MAX_THREADS; ++i)
            if (slots[i].used) pthread_kill(slots[i].thread, SIGRTMIN + 7);
        if (round % 20) {
            pthread_mutex_unlock(&slots_lock);
            continue;
        }
        for (int i = 0; i < MAX_THREADS; ++i) {
            struct slot *s = &slots[i];
            if (!s->used) continue;
            char name[16] = "";
            if (pthread_getname_np(s->thread, name, sizeof(name)) == 0 && name[0]) memcpy(s->name, name, 16);
            size_t used = measure(s);
            if (used >= s->peak + 32 * 1024) {
                s->peak = used;
                dprintf(log_fd(), "PROBE USAGE grow tid=%ld thread=%s peak_kib=%zu size_kib=%zu\n", s->tid,
                        s->name, s->peak / 1024, (s->high - s->low) / 1024);
            }
        }
        pthread_mutex_unlock(&slots_lock);
    }
    return NULL;
}

struct trampoline_arg {
    void *(*start)(void *);
    void *arg;
    int frames;
    void *stack[32];
};

static void *trampoline(void *raw) {
    struct trampoline_arg t = *(struct trampoline_arg *)raw;
    free(raw);
    pthread_attr_t attr;
    void *addr;
    size_t size, guard;
    int index = -1;
    if (pthread_getattr_np(pthread_self(), &attr) == 0) {
        pthread_attr_getstack(&attr, &addr, &size);
        pthread_attr_getguardsize(&attr, &guard);
        pthread_attr_destroy(&attr);
        uintptr_t low = ((uintptr_t)addr + guard + 4096 + 7) & ~(uintptr_t)7;
        uintptr_t high = (uintptr_t)addr + size;
        volatile char here;
        uintptr_t paint_end = ((uintptr_t)&here - 16 * 1024) & ~(uintptr_t)7;
        for (uint64_t *w = (uint64_t *)low; (uintptr_t)w < paint_end; ++w) *(volatile uint64_t *)w = PATTERN;
        pthread_mutex_lock(&slots_lock);
        for (int i = 0; i < MAX_THREADS; ++i) {
            if (!slots[i].used) {
                slots[i] = (struct slot){1, pthread_self(), low, high, 0, syscall(SYS_gettid), ""};
                index = i;
                sampled_high = high;
                break;
            }
        }
        pthread_mutex_unlock(&slots_lock);
        char line[2048], image[4096] = "";
        aft_path(image, sizeof(image));
        int at = snprintf(line, sizeof(line), "PROBE SPAWN tid=%ld size_kib=%zu image=%s frames=", syscall(SYS_gettid),
                          (high - low) / 1024, image);
        for (int i = 0; i < t.frames && at < (int)sizeof(line) - 40; ++i) {
            Dl_info d;
            if (dladdr(t.stack[i], &d) && strstr(d.dli_fname, "/aft"))
                at += snprintf(line + at, sizeof(line) - at, "%p,", (char *)t.stack[i] - (char *)d.dli_fbase);
        }
        dprintf(log_fd(), "%s\n", line);
    }
    void *result = t.start(t.arg);
    if (index >= 0) {
        pthread_mutex_lock(&slots_lock);
        report(&slots[index], "exit");
        slots[index].used = 0;
        pthread_mutex_unlock(&slots_lock);
    }
    return result;
}

static void (*rust_segv)(int, siginfo_t *, void *);
static void trace_segv(int signal, siginfo_t *info, void *ctx) {
    void *stack[256];
    char name[16], executable[4096];
    aft_path(executable, sizeof(executable));
    pthread_getname_np(pthread_self(), name, sizeof(name));
    dprintf(log_fd(), "PROBE CRASH tid=%ld thread=%s image=%s\n", syscall(SYS_gettid), name, executable);
    int count = backtrace(stack, 256);
    for (int i = 0; i < count; ++i) {
        Dl_info d;
        if (dladdr(stack[i], &d) && strstr(d.dli_fname, "/aft")) {
            dprintf(log_fd(), "PROBE FRAME %p\n", stack[i] - d.dli_fbase);
        }
    }
    rust_segv(signal, info, ctx);
}

int sigaction(int signal, const struct sigaction *action, struct sigaction *old) {
    int (*apply)(int, const struct sigaction *, struct sigaction *) = dlsym(RTLD_NEXT, "sigaction");
    char executable[4096];
    struct sigaction wrapped;
    if ((signal == SIGSEGV || signal == SIGBUS) && action && action->sa_flags & SA_SIGINFO &&
        action->sa_sigaction != trace_segv && getenv("AFT_PROBE_SIGSEGV") && aft_path(executable, sizeof(executable))) {
        void *warm[4];
        backtrace(warm, 4);
        rust_segv = action->sa_sigaction;
        wrapped = *action;
        wrapped.sa_sigaction = trace_segv;
        action = &wrapped;
    }
    return apply(signal, action, old);
}

int pthread_create(pthread_t *thread, const pthread_attr_t *attr,
                   void *(*start)(void *), void *arg) {
    int (*create)(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *) =
        dlsym(RTLD_NEXT, "pthread_create");
    char executable[4096];
    if (!aft_path(executable, sizeof(executable))) {
        return create(thread, attr, start, arg);
    }
    static int monitor_started = 0;
    if (!__atomic_exchange_n(&monitor_started, 1, __ATOMIC_RELAXED)) {
        pthread_t m;
        create(&m, NULL, monitor, NULL);
    }
    pthread_attr_t fallback;
    if (!attr) {
        pthread_attr_init(&fallback);
        attr = &fallback;
    }
    size_t requested = 0;
    pthread_attr_getstacksize(attr, &requested);
    static int initial = 1;
    const char *limit = NULL;
    if (__atomic_exchange_n(&initial, 0, __ATOMIC_RELAXED)) {
        limit = getenv("AFT_PROBE_ENTRY_KIB");
    } else if (requested <= 2 * 1024 * 1024) {
        limit = getenv("AFT_PROBE_DEFAULT_KIB");
    }
    if (limit) {
        size_t bytes = strtoul(limit, NULL, 10) * 1024;
        if (pthread_attr_setstacksize((pthread_attr_t *)attr, bytes)) abort();
        dprintf(log_fd(), "probe changed pthread request %zu -> %zu bytes\n", requested, bytes);
    }
    struct trampoline_arg *t = malloc(sizeof(*t));
    t->start = start;
    t->arg = arg;
    t->frames = backtrace(t->stack, 32);
    int result = create(thread, attr, trampoline, t);
    if (attr == &fallback) pthread_attr_destroy(&fallback);
    return result;
}
