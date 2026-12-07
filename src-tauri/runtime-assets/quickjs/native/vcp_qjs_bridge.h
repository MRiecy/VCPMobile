#ifndef VCP_QJS_BRIDGE_H
#define VCP_QJS_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct VcpQjsBuffer {
    uint8_t *ptr;
    size_t len;
    size_t cap;
} VcpQjsBuffer;

typedef int32_t (*VcpQjsHostInvokeFn)(
    void *userdata,
    const uint8_t *op_ptr,
    size_t op_len,
    const uint8_t *payload_ptr,
    size_t payload_len,
    VcpQjsBuffer *out_buf
);

typedef int32_t (*VcpQjsCheckDeadlineFn)(void *userdata);

typedef void (*VcpQjsRustFreeFn)(VcpQjsBuffer buf);

typedef struct VcpQjsExecParams {
    const uint8_t *plugin_name_ptr;
    size_t plugin_name_len;
    const uint8_t *bootstrap_js_ptr;
    size_t bootstrap_js_len;
    const uint8_t *config_json_ptr;
    size_t config_json_len;
    const uint8_t *script_ptr;
    size_t script_len;
    const uint8_t *args_json_ptr;
    size_t args_json_len;
    const uint8_t *ctx_json_ptr;
    size_t ctx_json_len;
    uint32_t entry_mode;          /* 0 = execute(args, ctx), 1 = poll(ctx) */
    size_t memory_limit_bytes;    /* hard heap ceiling in bytes */
    size_t max_stack_bytes;       /* hard C stack ceiling in bytes */
    uint64_t max_interrupt_ticks; /* max QuickJS interrupt ticks (~10k ops/tick) */
    uint32_t max_job_rounds;      /* max Promise microtask rounds */
    uint32_t check_leaks;         /* non-zero enables JS_ABORT_ON_LEAKS in tests */
    void *userdata;
    VcpQjsHostInvokeFn host_invoke;
    VcpQjsCheckDeadlineFn check_deadline;
    VcpQjsRustFreeFn rust_free;
} VcpQjsExecParams;

int32_t vcp_qjs_execute(const VcpQjsExecParams *params, VcpQjsBuffer *out_json_or_err);

void vcp_qjs_free_c_buffer(VcpQjsBuffer buf);

const char *vcp_qjs_version(void);

#ifdef __cplusplus
}
#endif

#endif /* VCP_QJS_BRIDGE_H */
