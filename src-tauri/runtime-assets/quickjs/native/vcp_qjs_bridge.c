#include "vcp_qjs_bridge.h"
#include "quickjs.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct VcpQjsBridgeState {
    const VcpQjsExecParams *params;
    uint64_t interrupt_ticks;
    int interrupted_reason; /* 0 = none, 1 = deadline_timeout, 2 = step_limit */
} VcpQjsBridgeState;

static const char *RESOLVE_EXECUTE_FN_JS =
    "(function() {\n"
    "  if (typeof execute === 'function') return execute;\n"
    "  if (typeof globalThis.execute === 'function') return globalThis.execute;\n"
    "  if (globalThis.module && globalThis.module.exports) {\n"
    "    if (typeof globalThis.module.exports.execute === 'function') return globalThis.module.exports.execute;\n"
    "    if (typeof globalThis.module.exports === 'function') return globalThis.module.exports;\n"
    "  }\n"
    "  if (globalThis.exports && typeof globalThis.exports.execute === 'function') return globalThis.exports.execute;\n"
    "  return undefined;\n"
    "})()";

static const char *RESOLVE_POLL_FN_JS =
    "(function() {\n"
    "  if (typeof poll === 'function') return poll;\n"
    "  if (typeof globalThis.poll === 'function') return globalThis.poll;\n"
    "  if (globalThis.module && globalThis.module.exports) {\n"
    "    if (typeof globalThis.module.exports.poll === 'function') return globalThis.module.exports.poll;\n"
    "    if (typeof globalThis.module.exports.execute === 'function') return globalThis.module.exports.execute;\n"
    "    if (typeof globalThis.module.exports === 'function') return globalThis.module.exports;\n"
    "  }\n"
    "  if (globalThis.exports && typeof globalThis.exports.poll === 'function') return globalThis.exports.poll;\n"
    "  if (typeof execute === 'function') return execute;\n"
    "  if (typeof globalThis.execute === 'function') return globalThis.execute;\n"
    "  return undefined;\n"
    "})()";

static int vcp_qjs_set_output(VcpQjsBuffer *out, const char *data, size_t len) {
    uint8_t *buf;
    if (!out) {
        return -1;
    }
    buf = (uint8_t *)malloc(len + 1);
    if (!buf) {
        out->ptr = NULL;
        out->len = 0;
        out->cap = 0;
        return -1;
    }
    if (len > 0 && data) {
        memcpy(buf, data, len);
    }
    buf[len] = 0;
    out->ptr = buf;
    out->len = len;
    out->cap = len + 1;
    return 0;
}

static void vcp_qjs_set_formatted_error(
    VcpQjsBuffer *out,
    const uint8_t *plugin_name_ptr,
    size_t plugin_name_len,
    const char *prefix,
    const char *detail
) {
    const char *safe_prefix = prefix ? prefix : "执行失败";
    const char *safe_detail = detail ? detail : "未知错误";
    size_t p_len = strlen(safe_prefix);
    size_t d_len = strlen(safe_detail);
    /* "JS 插件 '" (11 bytes UTF-8) + name + "' " (2) + prefix + ": " (2) + detail */
    const char *head = "JS \xE6\x8F\x92\xE4\xBB\xB6 '";
    size_t head_len = strlen(head);
    size_t total = head_len + plugin_name_len + 2 + p_len + 2 + d_len;
    char *tmp = (char *)malloc(total + 1);
    size_t pos = 0;
    if (!tmp) {
        vcp_qjs_set_output(out, safe_detail, d_len);
        return;
    }
    memcpy(tmp + pos, head, head_len);
    pos += head_len;
    if (plugin_name_len > 0 && plugin_name_ptr) {
        memcpy(tmp + pos, plugin_name_ptr, plugin_name_len);
        pos += plugin_name_len;
    }
    tmp[pos++] = '\'';
    tmp[pos++] = ' ';
    memcpy(tmp + pos, safe_prefix, p_len);
    pos += p_len;
    tmp[pos++] = ':';
    tmp[pos++] = ' ';
    memcpy(tmp + pos, safe_detail, d_len);
    pos += d_len;
    tmp[pos] = '\0';

    if (out) {
        out->ptr = (uint8_t *)tmp;
        out->len = pos;
        out->cap = total + 1;
    } else {
        free(tmp);
    }
}

static int vcp_qjs_interrupt_cb(JSContext *ctx, void *opaque) {
    VcpQjsBridgeState *state = (VcpQjsBridgeState *)opaque;
    (void)ctx;
    if (!state || !state->params) {
        return 0;
    }
    state->interrupt_ticks++;
    if (state->params->max_interrupt_ticks > 0 &&
        state->interrupt_ticks > state->params->max_interrupt_ticks) {
        state->interrupted_reason = 2;
        return 1;
    }
    if (state->params->check_deadline &&
        state->params->check_deadline(state->params->userdata) != 0) {
        state->interrupted_reason = 1;
        return 1;
    }
    return 0;
}

static JSValue vcp_qjs_parse_json_bytes(
    JSContext *ctx,
    const uint8_t *ptr,
    size_t len,
    const char *filename
) {
    char *copy;
    JSValue val;
    if (!ptr || len == 0) {
        return JS_NULL;
    }
    /* JS_ParseJSON requires buf[buf_len] == '\0' */
    copy = (char *)malloc(len + 1);
    if (!copy) {
        return JS_ThrowOutOfMemory(ctx);
    }
    memcpy(copy, ptr, len);
    copy[len] = '\0';
    val = JS_ParseJSON(ctx, copy, len, filename);
    free(copy);
    return val;
}

static JSValue vcp_qjs_eval_bytes(
    JSContext *ctx,
    const uint8_t *ptr,
    size_t len,
    const char *filename,
    int eval_flags
) {
    char *copy;
    JSValue val;
    static const char empty_src[] = "";
    if (!ptr || len == 0) {
        return JS_Eval(ctx, empty_src, 0, filename, eval_flags);
    }
    /* JS_Eval requires input[input_len] == '\0' */
    copy = (char *)malloc(len + 1);
    if (!copy) {
        return JS_ThrowOutOfMemory(ctx);
    }
    memcpy(copy, ptr, len);
    copy[len] = '\0';
    val = JS_Eval(ctx, copy, len, filename, eval_flags);
    free(copy);
    return val;
}

static JSValue vcp_qjs_raw_invoke(
    JSContext *ctx,
    JSValueConst this_val,
    int argc,
    JSValueConst *argv
) {
    VcpQjsBridgeState *state = (VcpQjsBridgeState *)JS_GetContextOpaque(ctx);
    const char *op_str = NULL;
    const char *payload_str = NULL;
    size_t op_len = 0;
    size_t payload_len = 0;
    VcpQjsBuffer out_buf;
    int32_t rc;

    (void)this_val;
    if (!state || !state->params || !state->params->host_invoke) {
        return JS_ThrowPlainError(ctx, "VCP Host bridge is not attached");
    }

    op_str = JS_ToCStringLen(ctx, &op_len, argc > 0 ? argv[0] : JS_UNDEFINED);
    if (!op_str) {
        return JS_EXCEPTION;
    }
    payload_str = JS_ToCStringLen(ctx, &payload_len, argc > 1 ? argv[1] : JS_UNDEFINED);
    if (!payload_str) {
        JS_FreeCString(ctx, op_str);
        return JS_EXCEPTION;
    }

    out_buf.ptr = NULL;
    out_buf.len = 0;
    out_buf.cap = 0;

    rc = state->params->host_invoke(
        state->params->userdata,
        (const uint8_t *)op_str,
        op_len,
        (const uint8_t *)payload_str,
        payload_len,
        &out_buf
    );

    JS_FreeCString(ctx, op_str);
    JS_FreeCString(ctx, payload_str);

    if (rc == 0) {
        JSValue parsed = vcp_qjs_parse_json_bytes(ctx, out_buf.ptr, out_buf.len, "<vcp_host>");
        if (out_buf.ptr && state->params->rust_free) {
            state->params->rust_free(out_buf);
        }
        return parsed;
    } else {
        JSValue err_obj = JS_NewError(ctx);
        if (!JS_IsException(err_obj)) {
            const char *msg_ptr = (out_buf.ptr && out_buf.len > 0)
                ? (const char *)out_buf.ptr
                : "Host API invocation failed";
            size_t msg_len = (out_buf.ptr && out_buf.len > 0)
                ? out_buf.len
                : strlen(msg_ptr);
            JSValue msg_val = JS_NewStringLen(ctx, msg_ptr, msg_len);
            if (!JS_IsException(msg_val)) {
                JS_DefinePropertyValueStr(
                    ctx,
                    err_obj,
                    "message",
                    msg_val,
                    JS_PROP_WRITABLE | JS_PROP_CONFIGURABLE
                );
            }
        }
        if (out_buf.ptr && state->params->rust_free) {
            state->params->rust_free(out_buf);
        }
        return JS_Throw(ctx, err_obj);
    }
}

static char *vcp_qjs_value_to_detail_cstr(JSContext *ctx, JSValueConst val) {
    const char *main_str = NULL;
    size_t main_len = 0;
    const char *stack_str = NULL;
    size_t stack_len = 0;
    JSValue stack_val = JS_UNDEFINED;
    char *result = NULL;

    if (JS_IsObject(val)) {
        JSValue msg_val = JS_GetPropertyStr(ctx, val, "message");
        if (!JS_IsException(msg_val) && !JS_IsUndefined(msg_val)) {
            /* Keep standard Error.prototype.toString() ("TypeError: ...") via JS_ToCStringLen on val,
               unless val is a plain object with .message */
            JS_FreeValue(ctx, msg_val);
        } else if (JS_IsException(msg_val)) {
            JS_FreeValue(ctx, JS_GetException(ctx));
        }
        if (JS_IsError(val)) {
            stack_val = JS_GetPropertyStr(ctx, val, "stack");
            if (JS_IsException(stack_val)) {
                JS_FreeValue(ctx, JS_GetException(ctx));
                stack_val = JS_UNDEFINED;
            } else if (!JS_IsUndefined(stack_val) && !JS_IsNull(stack_val)) {
                stack_str = JS_ToCStringLen(ctx, &stack_len, stack_val);
            }
        }
    }

    main_str = JS_ToCStringLen(ctx, &main_len, val);
    if (!main_str) {
        /* Uncatchable OOM or conversion exception */
        if (JS_HasException(ctx)) {
            JS_FreeValue(ctx, JS_GetException(ctx));
        }
        main_str = "[unavailable JS error detail]";
        main_len = strlen(main_str);
        if (stack_str) {
            JS_FreeCString(ctx, stack_str);
        }
        if (!JS_IsUndefined(stack_val)) {
            JS_FreeValue(ctx, stack_val);
        }
        result = (char *)malloc(main_len + 1);
        if (result) {
            memcpy(result, main_str, main_len + 1);
        }
        return result;
    }

    if (stack_str && stack_len > 0) {
        size_t total = main_len + 1 + stack_len;
        result = (char *)malloc(total + 1);
        if (result) {
            memcpy(result, main_str, main_len);
            result[main_len] = '\n';
            memcpy(result + main_len + 1, stack_str, stack_len);
            result[total] = '\0';
        }
    } else {
        result = (char *)malloc(main_len + 1);
        if (result) {
            memcpy(result, main_str, main_len);
            result[main_len] = '\0';
        }
    }

    JS_FreeCString(ctx, main_str);
    if (stack_str) {
        JS_FreeCString(ctx, stack_str);
    }
    if (!JS_IsUndefined(stack_val)) {
        JS_FreeValue(ctx, stack_val);
    }
    return result;
}

static void vcp_qjs_capture_exception(
    JSContext *ctx,
    const VcpQjsBridgeState *state,
    const char *stage_prefix,
    const char *extra_hint,
    VcpQjsBuffer *out
) {
    JSValue exc = JS_GetException(ctx);
    char *detail = NULL;

    if (state && state->interrupted_reason == 1) {
        JS_FreeValue(ctx, exc);
        vcp_qjs_set_formatted_error(
            out,
            state->params->plugin_name_ptr,
            state->params->plugin_name_len,
            stage_prefix,
            "\xE6\x89\xA7\xE8\xA1\x8C\xE8\xB6\x85\xE6\x97\xB6" /* 执行超时 */
        );
        return;
    }
    if (state && state->interrupted_reason == 2) {
        JS_FreeValue(ctx, exc);
        vcp_qjs_set_formatted_error(
            out,
            state->params->plugin_name_ptr,
            state->params->plugin_name_len,
            stage_prefix,
            "\xE8\xA7\xA6\xE5\x8F\x91\xE6\x8C\x87\xE4\xBB\xA4\xE6\xAD\xA5\xE6\x95\xB0\xE5\xAE\x89\xE5\x85\xA8\xE4\xB8\x8A\xE9\x99\x90 (\xE7\x96\x91\xE4\xBC\xBC\xE6\xAD\xBB\xE5\xBE\xAA\xE7\x8E\xAF)" /* 触发指令步数安全上限 (疑似死循环) */
        );
        return;
    }

    detail = vcp_qjs_value_to_detail_cstr(ctx, exc);
    JS_FreeValue(ctx, exc);

    if (detail && extra_hint && strstr(detail, "SyntaxError") != NULL) {
        size_t d_len = strlen(detail);
        size_t h_len = strlen(extra_hint);
        char *combined = (char *)malloc(d_len + h_len + 1);
        if (combined) {
            memcpy(combined, detail, d_len);
            memcpy(combined + d_len, extra_hint, h_len + 1);
            free(detail);
            detail = combined;
        }
    }

    vcp_qjs_set_formatted_error(
        out,
        state->params->plugin_name_ptr,
        state->params->plugin_name_len,
        stage_prefix,
        detail ? detail : "JavaScript exception"
    );
    free(detail);
}

static int vcp_qjs_drain_microtasks(
    JSRuntime *rt,
    JSContext *fallback_ctx,
    const VcpQjsBridgeState *state,
    const char *stage_prefix,
    uint32_t max_rounds,
    VcpQjsBuffer *out
) {
    uint32_t round;
    for (round = 0; round < max_rounds; round++) {
        JSContext *job_ctx = NULL;
        int rc;
        if (!JS_IsJobPending(rt)) {
            return 0;
        }
        rc = JS_ExecutePendingJob(rt, &job_ctx);
        if (rc < 0) {
            vcp_qjs_capture_exception(
                job_ctx ? job_ctx : fallback_ctx,
                state,
                stage_prefix,
                NULL,
                out
            );
            return -1;
        }
        if (rc == 0) {
            return 0;
        }
    }
    return 0;
}

static int vcp_qjs_stringify_result(
    JSContext *ctx,
    const VcpQjsBridgeState *state,
    JSValueConst val,
    VcpQjsBuffer *out
) {
    JSValue json_str_val;
    const char *cstr;
    size_t clen = 0;

    if (JS_IsUndefined(val) || JS_IsNull(val) || JS_IsSymbol(val) || JS_IsFunction(ctx, val)) {
        return vcp_qjs_set_output(out, "null", 4);
    }

    json_str_val = JS_JSONStringify(ctx, val, JS_UNDEFINED, JS_UNDEFINED);
    if (JS_IsException(json_str_val)) {
        vcp_qjs_capture_exception(
            ctx,
            state,
            "\xE5\xBA\x8F\xE5\x88\x97\xE5\x8C\x96\xE8\xBF\x94\xE5\x9B\x9E\xE5\x80\xBC\xE5\xA4\xB1\xE8\xB4\xA5", /* 序列化返回值失败 */
            NULL,
            out
        );
        return -1;
    }
    if (JS_IsUndefined(json_str_val)) {
        JS_FreeValue(ctx, json_str_val);
        return vcp_qjs_set_output(out, "null", 4);
    }

    cstr = JS_ToCStringLen(ctx, &clen, json_str_val);
    if (!cstr) {
        JS_FreeValue(ctx, json_str_val);
        vcp_qjs_capture_exception(
            ctx,
            state,
            "序列化返回值失败",
            NULL,
            out
        );
        return -1;
    }

    vcp_qjs_set_output(out, cstr, clen);
    JS_FreeCString(ctx, cstr);
    JS_FreeValue(ctx, json_str_val);
    return 0;
}

static int vcp_qjs_contains_export_keyword(const uint8_t *ptr, size_t len) {
    size_t i;
    if (!ptr || len < 7) {
        return 0;
    }
    for (i = 0; i + 7 <= len; i++) {
        if (memcmp(ptr + i, "export ", 7) == 0) {
            return 1;
        }
    }
    return 0;
}

int32_t vcp_qjs_execute(const VcpQjsExecParams *params, VcpQjsBuffer *out_json_or_err) {
    JSRuntime *rt = NULL;
    JSContext *ctx = NULL;
    VcpQjsBridgeState state;
    char filename[160];
    size_t name_copy_len;
    JSValue boot_fn = JS_UNDEFINED;
    JSValue raw_fn = JS_UNDEFINED;
    JSValue js_config = JS_UNDEFINED;
    JSValue boot_ret = JS_UNDEFINED;
    JSValue script_ret = JS_UNDEFINED;
    JSValue entry_fn = JS_UNDEFINED;
    JSValue js_ctx = JS_UNDEFINED;
    JSValue js_args = JS_UNDEFINED;
    JSValue call_ret = JS_UNDEFINED;
    int32_t status = 1;

    if (!params || !out_json_or_err) {
        return 1;
    }
    out_json_or_err->ptr = NULL;
    out_json_or_err->len = 0;
    out_json_or_err->cap = 0;

    state.params = params;
    state.interrupt_ticks = 0;
    state.interrupted_reason = 0;

    rt = JS_NewRuntime();
    if (!rt) {
        vcp_qjs_set_output(out_json_or_err, "Failed to allocate QuickJS runtime", 34);
        return 1;
    }

    if (params->memory_limit_bytes > 0) {
        JS_SetMemoryLimit(rt, params->memory_limit_bytes);
    }
    if (params->max_stack_bytes > 0) {
        JS_SetMaxStackSize(rt, params->max_stack_bytes);
    }
    JS_UpdateStackTop(rt);
    JS_SetCanBlock(rt, false);
    JS_SetInterruptHandler(rt, vcp_qjs_interrupt_cb, &state);
    if (params->check_leaks != 0) {
        JS_SetDumpFlags(rt, JS_ABORT_ON_LEAKS);
    }

    ctx = JS_NewContext(rt);
    if (!ctx) {
        JS_FreeRuntime(rt);
        vcp_qjs_set_output(out_json_or_err, "Failed to allocate QuickJS context", 34);
        return 1;
    }
    JS_SetContextOpaque(ctx, &state);

    /* 1. Bootstrap globalThis.vcp SDK with private lexical host bridge */
    boot_fn = vcp_qjs_eval_bytes(
        ctx,
        params->bootstrap_js_ptr,
        params->bootstrap_js_len,
        "<vcp_sdk_bootstrap>",
        JS_EVAL_TYPE_GLOBAL
    );
    if (JS_IsException(boot_fn)) {
        vcp_qjs_capture_exception(
            ctx,
            &state,
            "\xE5\x88\x9D\xE5\xA7\x8B\xE5\x8C\x96 VCP SDK \xE5\xA4\xB1\xE8\xB4\xA5", /* 初始化 VCP SDK 失败 */
            NULL,
            out_json_or_err
        );
        goto cleanup;
    }

    raw_fn = JS_NewCFunction(ctx, vcp_qjs_raw_invoke, "vcpHostInvoke", 2);
    if (JS_IsException(raw_fn)) {
        vcp_qjs_capture_exception(ctx, &state, "创建 Host 桥接函数失败", NULL, out_json_or_err);
        goto cleanup;
    }

    js_config = vcp_qjs_parse_json_bytes(
        ctx,
        params->config_json_ptr,
        params->config_json_len,
        "<vcp_config>"
    );
    if (JS_IsException(js_config)) {
        vcp_qjs_capture_exception(ctx, &state, "注入 config 失败", NULL, out_json_or_err);
        goto cleanup;
    }

    {
        JSValue boot_argv[2];
        boot_argv[0] = raw_fn;
        boot_argv[1] = js_config;
        boot_ret = JS_Call(ctx, boot_fn, JS_UNDEFINED, 2, boot_argv);
    }
    if (JS_IsException(boot_ret)) {
        vcp_qjs_capture_exception(ctx, &state, "挂载 globalThis.vcp 失败", NULL, out_json_or_err);
        goto cleanup;
    }
    JS_FreeValue(ctx, boot_ret);
    boot_ret = JS_UNDEFINED;
    JS_FreeValue(ctx, js_config);
    js_config = JS_UNDEFINED;
    JS_FreeValue(ctx, raw_fn);
    raw_fn = JS_UNDEFINED;
    JS_FreeValue(ctx, boot_fn);
    boot_fn = JS_UNDEFINED;

    /* 2. Evaluate plugin script */
    name_copy_len = params->plugin_name_len;
    if (name_copy_len > sizeof(filename) - 5) {
        name_copy_len = sizeof(filename) - 5;
    }
    if (name_copy_len > 0 && params->plugin_name_ptr) {
        memcpy(filename, params->plugin_name_ptr, name_copy_len);
    }
    memcpy(filename + name_copy_len, ".js", 4);

    script_ret = vcp_qjs_eval_bytes(
        ctx,
        params->script_ptr,
        params->script_len,
        filename,
        JS_EVAL_TYPE_GLOBAL
    );
    if (JS_IsException(script_ret)) {
        const char *export_hint = vcp_qjs_contains_export_keyword(params->script_ptr, params->script_len)
            ? "（提示：请直接定义 `async function execute(args, ctx)` 或使用 `module.exports = { execute }`，无需 ES Module `export` 关键字）"
            : NULL;
        vcp_qjs_capture_exception(ctx, &state, "脚本加载失败", export_hint, out_json_or_err);
        goto cleanup;
    }
    JS_FreeValue(ctx, script_ret);
    script_ret = JS_UNDEFINED;

    if (vcp_qjs_drain_microtasks(rt, ctx, &state, "初始化微任务失败", params->max_job_rounds, out_json_or_err) < 0) {
        goto cleanup;
    }

    /* 3. Resolve entry function (execute vs poll) */
    {
        const char *resolver_src = (params->entry_mode == 1)
            ? RESOLVE_POLL_FN_JS
            : RESOLVE_EXECUTE_FN_JS;
        entry_fn = JS_Eval(
            ctx,
            resolver_src,
            strlen(resolver_src),
            "<vcp_entry_resolver>",
            JS_EVAL_TYPE_GLOBAL
        );
    }
    if (JS_IsException(entry_fn)) {
        vcp_qjs_capture_exception(ctx, &state, "解析入口函数失败", NULL, out_json_or_err);
        goto cleanup;
    }
    if (!JS_IsFunction(ctx, entry_fn)) {
        if (params->entry_mode == 1) {
            vcp_qjs_set_formatted_error(
                out_json_or_err,
                params->plugin_name_ptr,
                params->plugin_name_len,
                "入口校验失败",
                "未导出可调用的 poll(ctx) 函数（支持顶层 `async function poll(ctx)` 或 `module.exports = { poll }`）"
            );
        } else {
            vcp_qjs_set_formatted_error(
                out_json_or_err,
                params->plugin_name_ptr,
                params->plugin_name_len,
                "入口校验失败",
                "未导出可调用的 execute(args, ctx) 函数（支持顶层 `async function execute(args, ctx)`、`globalThis.execute` 或 `module.exports = { execute }`）"
            );
        }
        goto cleanup;
    }

    /* 4. Parse arguments & invoke entry function */
    js_ctx = vcp_qjs_parse_json_bytes(ctx, params->ctx_json_ptr, params->ctx_json_len, "<vcp_ctx>");
    if (JS_IsException(js_ctx)) {
        vcp_qjs_capture_exception(ctx, &state, "构造上下文参数失败", NULL, out_json_or_err);
        goto cleanup;
    }

    if (params->entry_mode == 1) {
        JSValue poll_argv[1];
        poll_argv[0] = js_ctx;
        call_ret = JS_Call(ctx, entry_fn, JS_UNDEFINED, 1, poll_argv);
        if (JS_IsException(call_ret)) {
            vcp_qjs_capture_exception(ctx, &state, "执行 poll() 失败", NULL, out_json_or_err);
            goto cleanup;
        }
    } else {
        JSValue exec_argv[2];
        js_args = vcp_qjs_parse_json_bytes(ctx, params->args_json_ptr, params->args_json_len, "<vcp_args>");
        if (JS_IsException(js_args)) {
            vcp_qjs_capture_exception(ctx, &state, "构造调用参数失败", NULL, out_json_or_err);
            goto cleanup;
        }
        exec_argv[0] = js_args;
        exec_argv[1] = js_ctx;
        call_ret = JS_Call(ctx, entry_fn, JS_UNDEFINED, 2, exec_argv);
        if (JS_IsException(call_ret)) {
            vcp_qjs_capture_exception(ctx, &state, "执行 execute() 失败", NULL, out_json_or_err);
            goto cleanup;
        }
    }

    JS_FreeValue(ctx, js_args);
    js_args = JS_UNDEFINED;
    JS_FreeValue(ctx, js_ctx);
    js_ctx = JS_UNDEFINED;
    JS_FreeValue(ctx, entry_fn);
    entry_fn = JS_UNDEFINED;

    /* 5. Await Promise if returned, otherwise drain jobs and serialize */
    if (JS_IsPromise(call_ret)) {
        uint32_t round;
        JSPromiseStateEnum pstate;
        JS_PromiseMarkAsHandled(ctx, call_ret);

        for (round = 0; round < params->max_job_rounds; round++) {
            JSContext *job_ctx = NULL;
            int job_rc;
            pstate = JS_PromiseState(ctx, call_ret);
            if (pstate != JS_PROMISE_PENDING) {
                break;
            }
            if (params->check_deadline && params->check_deadline(params->userdata) != 0) {
                vcp_qjs_set_formatted_error(
                    out_json_or_err,
                    params->plugin_name_ptr,
                    params->plugin_name_len,
                    "异步等待失败",
                    "执行超时"
                );
                goto cleanup;
            }
            job_rc = JS_ExecutePendingJob(rt, &job_ctx);
            if (job_rc < 0) {
                vcp_qjs_capture_exception(
                    job_ctx ? job_ctx : ctx,
                    &state,
                    "异步微任务失败",
                    NULL,
                    out_json_or_err
                );
                goto cleanup;
            }
            if (job_rc == 0) {
                break;
            }
        }

        pstate = JS_PromiseState(ctx, call_ret);
        if (pstate == JS_PROMISE_FULFILLED) {
            JSValue resolved = JS_PromiseResult(ctx, call_ret);
            int s_rc = vcp_qjs_stringify_result(ctx, &state, resolved, out_json_or_err);
            JS_FreeValue(ctx, resolved);
            if (s_rc == 0) {
                status = 0;
            }
        } else if (pstate == JS_PROMISE_REJECTED) {
            JSValue reason = JS_PromiseResult(ctx, call_ret);
            char *detail = vcp_qjs_value_to_detail_cstr(ctx, reason);
            JS_FreeValue(ctx, reason);
            if (state.interrupted_reason == 1) {
                vcp_qjs_set_formatted_error(
                    out_json_or_err,
                    params->plugin_name_ptr,
                    params->plugin_name_len,
                    "执行异常",
                    "执行超时"
                );
            } else if (state.interrupted_reason == 2) {
                vcp_qjs_set_formatted_error(
                    out_json_or_err,
                    params->plugin_name_ptr,
                    params->plugin_name_len,
                    "执行异常",
                    "触发指令步数安全上限 (疑似死循环)"
                );
            } else {
                vcp_qjs_set_formatted_error(
                    out_json_or_err,
                    params->plugin_name_ptr,
                    params->plugin_name_len,
                    "执行异常",
                    detail ? detail : "Promise rejected"
                );
            }
            free(detail);
        } else {
            vcp_qjs_set_formatted_error(
                out_json_or_err,
                params->plugin_name_ptr,
                params->plugin_name_len,
                "异步返回失败",
                "返回的 Promise 未能完成 (存在未决的悬空 Promise)"
            );
        }
    } else {
        if (vcp_qjs_drain_microtasks(rt, ctx, &state, "收尾微任务失败", params->max_job_rounds, out_json_or_err) < 0) {
            goto cleanup;
        }
        if (vcp_qjs_stringify_result(ctx, &state, call_ret, out_json_or_err) == 0) {
            status = 0;
        }
    }

cleanup:
    JS_FreeValue(ctx, call_ret);
    JS_FreeValue(ctx, js_args);
    JS_FreeValue(ctx, js_ctx);
    JS_FreeValue(ctx, entry_fn);
    JS_FreeValue(ctx, script_ret);
    JS_FreeValue(ctx, boot_ret);
    JS_FreeValue(ctx, js_config);
    JS_FreeValue(ctx, raw_fn);
    JS_FreeValue(ctx, boot_fn);
    /* Clear any lingering exception on ctx before freeing runtime so JS_ABORT_ON_LEAKS sees clean heap */
    if (JS_HasException(ctx)) {
        JS_FreeValue(ctx, JS_GetException(ctx));
    }
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return status;
}

void vcp_qjs_free_c_buffer(VcpQjsBuffer buf) {
    if (buf.ptr) {
        free(buf.ptr);
    }
}

const char *vcp_qjs_version(void) {
    return JS_GetVersion();
}
