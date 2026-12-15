/* Narrow shim over QuickJS for mh-quickjs: one context per script, a single native `__host`
 * that calls back into Rust, module evaluation with top-level await, imports refused, an
 * interrupt flag. Keeps every inline/ABI detail of the engine on the C side. */
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
#include "quickjs.h"

/* Rust side: answer a host call. Returns 0 = undefined, 1 = string (*out, *out_len), 2 = number
 * (*num), 3 = throw the string (*out, *out_len). The buffer stays valid until the next call. */
extern int mhjs_host(void *opaque, int op, const char *a, size_t a_len, const char *b, size_t b_len,
                     const char **out, size_t *out_len, double *num);

typedef struct {
    JSRuntime *rt;
    JSContext *ctx;
    void *opaque;
    volatile int *interrupt;
    JSValue main; /* the module's evaluation promise */
} Mhjs;

static JSValue js_host(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv) {
    Mhjs *m = JS_GetContextOpaque(ctx);
    int32_t op = 0;
    const char *a = NULL, *b = NULL;
    size_t al = 0, bl = 0;
    if (argc > 0)
        JS_ToInt32(ctx, &op, argv[0]);
    if (argc > 1 && !JS_IsUndefined(argv[1]))
        a = JS_ToCStringLen(ctx, &al, argv[1]);
    if (argc > 2 && !JS_IsUndefined(argv[2]))
        b = JS_ToCStringLen(ctx, &bl, argv[2]);
    const char *out = NULL;
    size_t out_len = 0;
    double num = 0;
    int k = mhjs_host(m->opaque, op, a ? a : "", al, b ? b : "", bl, &out, &out_len, &num);
    if (a)
        JS_FreeCString(ctx, a);
    if (b)
        JS_FreeCString(ctx, b);
    switch (k) {
    case 1:
        return JS_NewStringLen(ctx, out, out_len);
    case 2:
        return JS_NewFloat64(ctx, num);
    case 3:
        return JS_Throw(ctx, JS_NewStringLen(ctx, out, out_len));
    default:
        return JS_UNDEFINED;
    }
}

static JSModuleDef *loader(JSContext *ctx, const char *name, void *opaque) {
    char buf[512];
    snprintf(buf, sizeof buf, "Unsupported import in exec: %s", name);
    JS_Throw(ctx, JS_NewString(ctx, buf));
    return NULL;
}

static int interrupt_handler(JSRuntime *rt, void *opaque) {
    Mhjs *m = opaque;
    return m->interrupt && *m->interrupt;
}

Mhjs *mhjs_new(void *opaque, volatile int *interrupt, const char *prelude, size_t prelude_len) {
    Mhjs *m = calloc(1, sizeof *m);
    m->opaque = opaque;
    m->interrupt = interrupt;
    m->main = JS_UNDEFINED;
    m->rt = JS_NewRuntime();
    JS_SetMaxStackSize(m->rt, 4 << 20);
    JS_SetInterruptHandler(m->rt, interrupt_handler, m);
    JS_SetModuleLoaderFunc(m->rt, NULL, loader, NULL);
    JSContext *c = JS_NewContextRaw(m->rt);
    m->ctx = c;
    JS_SetContextOpaque(c, m);
    JS_AddIntrinsicBaseObjects(c);
    JS_AddIntrinsicEval(c);
    JS_AddIntrinsicJSON(c);
    JS_AddIntrinsicPromise(c);
    JS_AddIntrinsicDate(c);
    JS_AddIntrinsicRegExpCompiler(c);
    JS_AddIntrinsicRegExp(c);
    JS_AddIntrinsicMapSet(c);
    JSValue g = JS_GetGlobalObject(c);
    JS_SetPropertyStr(c, g, "__host", JS_NewCFunction(c, js_host, "__host", 3));
    JS_FreeValue(c, g);
    /* prelude: a classic script, NUL-terminated copy */
    char *src = malloc(prelude_len + 1);
    memcpy(src, prelude, prelude_len);
    src[prelude_len] = 0;
    JSValue r = JS_Eval(c, src, prelude_len, "prelude.js", JS_EVAL_TYPE_GLOBAL);
    free(src);
    if (JS_IsException(r)) {
        JS_FreeValue(c, JS_GetException(c));
        JS_FreeContext(c);
        JS_FreeRuntime(m->rt);
        free(m);
        return NULL;
    }
    JS_FreeValue(c, r);
    return m;
}

void mhjs_free(Mhjs *m) {
    JS_FreeValue(m->ctx, m->main);
    JS_FreeContext(m->ctx);
    JS_FreeRuntime(m->rt);
    free(m);
}

/* Call global function `fn` with (a, b): exceptions are swallowed (the prelude catches its own).
 * Returns 0, or -1 when the function threw. */
static int call2(Mhjs *m, const char *fn, JSValue a, JSValue b) {
    JSContext *c = m->ctx;
    JSValue g = JS_GetGlobalObject(c);
    JSValue f = JS_GetPropertyStr(c, g, fn);
    JSValue args[2] = {a, b};
    JSValue r = JS_Call(c, f, g, 2, args);
    int rc = 0;
    if (JS_IsException(r)) {
        JS_FreeValue(c, JS_GetException(c));
        rc = -1;
    }
    JS_FreeValue(c, r);
    JS_FreeValue(c, f);
    JS_FreeValue(c, g);
    JS_FreeValue(c, a);
    JS_FreeValue(c, b);
    return rc;
}

/* Evaluate the module; `src` must be NUL-terminated at src[len]. On a compile/link error the
 * exception goes to `__fail` (the prelude records it). */
void mhjs_eval_module(Mhjs *m, const char *name, const char *src, size_t len) {
    JSContext *c = m->ctx;
    JSValue r = JS_Eval(c, src, len, name, JS_EVAL_TYPE_MODULE);
    if (JS_IsException(r)) {
        JSValue e = JS_GetException(c);
        call2(m, "__fail", e, JS_UNDEFINED);
        return;
    }
    m->main = r;
}

/* Call global `fn(n, s)`. */
int mhjs_call(Mhjs *m, const char *fn, double n, const char *s, size_t s_len, int has_s) {
    JSContext *c = m->ctx;
    return call2(m, fn, JS_NewFloat64(c, n), has_s ? JS_NewStringLen(c, s, s_len) : JS_UNDEFINED);
}

/* Run queued jobs. Returns the number run; -1 when a job raised (interrupt). */
int mhjs_run_jobs(Mhjs *m) {
    JSContext *pc;
    int n = 0;
    for (;;) {
        int r = JS_ExecutePendingJob(m->rt, &pc);
        if (r == 0)
            return n;
        if (r < 0) {
            JS_FreeValue(pc, JS_GetException(pc));
            return -1;
        }
        n++;
    }
}

/* State of the module promise: 0 pending (or no module), 1 fulfilled, 2 rejected. On 2 the
 * reason is passed to `__fail` once. */
int mhjs_main_state(Mhjs *m) {
    if (JS_IsUndefined(m->main))
        return 0;
    switch (JS_PromiseState(m->ctx, m->main)) {
    case JS_PROMISE_FULFILLED:
        return 1;
    case JS_PROMISE_REJECTED: {
        JSValue e = JS_PromiseResult(m->ctx, m->main);
        call2(m, "__fail", e, JS_UNDEFINED);
        return 2;
    }
    default:
        return 0;
    }
}
