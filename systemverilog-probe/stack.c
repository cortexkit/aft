#define _GNU_SOURCE
#include <dlfcn.h>
#include <execinfo.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

static int aft_path(char *executable, size_t size) {
    ssize_t len = readlink("/proc/self/exe", executable, size - 1);
    if (len < 4 || memcmp(executable + len - 4, "/aft", 4)) return 0;
    executable[len] = '\0';
    return 1;
}

static void (*rust_segv)(int, siginfo_t *, void *);
static void trace_segv(int signal, siginfo_t *info, void *ctx) {
    void *stack[256];
    char name[16], executable[4096];
    aft_path(executable, sizeof(executable));
    pthread_getname_np(pthread_self(), name, sizeof(name));
    dprintf(2, "PROBE CRASH tid=%ld thread=%s image=%s\n", syscall(SYS_gettid), name, executable);
    int count = backtrace(stack, 256);
    for (int i = 0; i < count; ++i) {
        Dl_info d;
        if (dladdr(stack[i], &d) && strstr(d.dli_fname, "/aft")) {
            dprintf(2, "PROBE FRAME %p\n", stack[i] - d.dli_fbase);
        }
    }
    rust_segv(signal, info, ctx);
}

int sigaction(int signal, const struct sigaction *action, struct sigaction *old) {
    int (*apply)(int, const struct sigaction *, struct sigaction *) = dlsym(RTLD_NEXT, "sigaction");
    char executable[4096];
    struct sigaction wrapped;
    if (signal == SIGSEGV && action && action->sa_flags & SA_SIGINFO && action->sa_flags & SA_ONSTACK &&
        !rust_segv && getenv("AFT_PROBE_SIGSEGV") && aft_path(executable, sizeof(executable))) {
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
        fprintf(stderr, "probe changed pthread request %zu -> %zu bytes\n", requested, bytes);
    }
    int result = create(thread, attr, start, arg);
    if (attr == &fallback) pthread_attr_destroy(&fallback);
    return result;
}
