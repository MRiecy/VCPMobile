//! Safe Rust FFI wrapper over the hash-locked precompiled QuickJS-NG (`v0.18.0`) static archive.
//!
//! All `JSValue` ABI details and `static inline` helpers remain encapsulated inside
//! `vcp_qjs_bridge.c` compiled together with `quickjs-amalgam.c` (`-O3` / `/O2`).
//! Across the Rust <-> C boundary only ABI-trivial opaque pointers, byte slices,
//! and scalar integers are exchanged — zero `bindgen` and zero unwinding across FFI.

use std::ffi::{c_char, c_void, CStr};
use std::mem::ManuallyDrop;
use std::panic::{catch_unwind, AssertUnwindSafe};

use serde_json::Value;

#[repr(C)]
#[derive(Clone, Copy)]
struct VcpQjsBuffer {
    ptr: *mut u8,
    len: usize,
    cap: usize,
}

type VcpQjsHostInvokeFn = unsafe extern "C" fn(
    userdata: *mut c_void,
    op_ptr: *const u8,
    op_len: usize,
    payload_ptr: *const u8,
    payload_len: usize,
    out_buf: *mut VcpQjsBuffer,
) -> i32;

type VcpQjsCheckDeadlineFn = unsafe extern "C" fn(userdata: *mut c_void) -> i32;

type VcpQjsRustFreeFn = unsafe extern "C" fn(buf: VcpQjsBuffer);

#[repr(C)]
struct VcpQjsExecParams {
    plugin_name_ptr: *const u8,
    plugin_name_len: usize,
    bootstrap_js_ptr: *const u8,
    bootstrap_js_len: usize,
    config_json_ptr: *const u8,
    config_json_len: usize,
    script_ptr: *const u8,
    script_len: usize,
    args_json_ptr: *const u8,
    args_json_len: usize,
    ctx_json_ptr: *const u8,
    ctx_json_len: usize,
    entry_mode: u32,
    memory_limit_bytes: usize,
    max_stack_bytes: usize,
    max_interrupt_ticks: u64,
    max_job_rounds: u32,
    check_leaks: u32,
    userdata: *mut c_void,
    host_invoke: VcpQjsHostInvokeFn,
    check_deadline: VcpQjsCheckDeadlineFn,
    rust_free: VcpQjsRustFreeFn,
}

extern "C" {
    fn vcp_qjs_execute(params: *const VcpQjsExecParams, out_json_or_err: *mut VcpQjsBuffer) -> i32;
    fn vcp_qjs_free_c_buffer(buf: VcpQjsBuffer);
    fn vcp_qjs_version() -> *const c_char;
}

struct CBufferGuard(VcpQjsBuffer);

impl Drop for CBufferGuard {
    fn drop(&mut self) {
        if !self.0.ptr.is_null() {
            // SAFETY: `self.0` was allocated by `malloc` inside `vcp_qjs_bridge.c`.
            unsafe {
                vcp_qjs_free_c_buffer(self.0);
            }
            self.0.ptr = std::ptr::null_mut();
            self.0.len = 0;
            self.0.cap = 0;
        }
    }
}

/// Entry function resolution mode for a VCP JS plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickJsEntryMode {
    /// Invoke `execute(args, ctx)`
    Execute = 0,
    /// Invoke `poll(ctx)` (for `static` placeholder plugins)
    Poll = 1,
}

/// Resource & execution ceilings enforced by QuickJS-NG at the VM level.
#[derive(Debug, Clone, Copy)]
pub struct QuickJsSandboxLimits {
    /// Hard QuickJS heap memory ceiling in bytes (`JS_SetMemoryLimit`).
    pub memory_limit_bytes: usize,
    /// Hard native C stack ceiling in bytes (`JS_SetMaxStackSize`).
    pub max_stack_bytes: usize,
    /// Max VM interrupt ticks (~10,000 bytecode/regex steps per tick).
    pub max_interrupt_ticks: u64,
    /// Max Promise microtask job queue rounds.
    pub max_job_rounds: u32,
}

impl Default for QuickJsSandboxLimits {
    fn default() -> Self {
        Self {
            memory_limit_bytes: 32 * 1024 * 1024, // 32 MiB hard heap cap
            max_stack_bytes: 512 * 1024,          // 512 KiB native stack cap
            max_interrupt_ticks: 50_000,          // ~500M VM ops ceiling
            max_job_rounds: 1024,
        }
    }
}

/// Parameters for a single isolated QuickJS-NG plugin invocation.
pub struct QuickJsRunSpec<'a> {
    pub plugin_name: &'a str,
    pub bootstrap_js: &'a str,
    pub config_json: &'a str,
    pub script_source: &'a str,
    pub args_json: &'a str,
    pub ctx_json: &'a str,
    pub entry_mode: QuickJsEntryMode,
    pub limits: QuickJsSandboxLimits,
}

type HostInvokeClosure<'a> = dyn FnMut(&str, &str) -> Result<Vec<u8>, String> + 'a;

struct CallbackContext<'a> {
    host_invoke: &'a mut HostInvokeClosure<'a>,
    check_deadline: &'a mut dyn FnMut() -> bool,
}

fn vec_into_qjs_buffer(v: Vec<u8>) -> VcpQjsBuffer {
    if v.capacity() == 0 {
        return VcpQjsBuffer {
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        };
    }
    let mut manual = ManuallyDrop::new(v);
    VcpQjsBuffer {
        ptr: manual.as_mut_ptr(),
        len: manual.len(),
        cap: manual.capacity(),
    }
}

unsafe extern "C" fn rust_free_trampoline(buf: VcpQjsBuffer) {
    if !buf.ptr.is_null() && buf.cap > 0 {
        // SAFETY: `buf` came from `vec_into_qjs_buffer` in the same process allocator.
        drop(unsafe { Vec::from_raw_parts(buf.ptr, buf.len, buf.cap) });
    }
}

unsafe extern "C" fn host_invoke_trampoline(
    userdata: *mut c_void,
    op_ptr: *const u8,
    op_len: usize,
    payload_ptr: *const u8,
    payload_len: usize,
    out_buf: *mut VcpQjsBuffer,
) -> i32 {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() || out_buf.is_null() {
            return Err("Null FFI pointer in QuickJS host bridge".to_string());
        }
        // SAFETY: `userdata` points to `CallbackContext` alive on the calling stack frame;
        // `op_ptr` and `payload_ptr` are valid UTF-8 C strings from `JS_ToCStringLen`.
        let cb_ctx = unsafe { &mut *(userdata as *mut CallbackContext<'_>) };
        let op_bytes = if op_ptr.is_null() || op_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(op_ptr, op_len) }
        };
        let payload_bytes = if payload_ptr.is_null() || payload_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(payload_ptr, payload_len) }
        };
        let op_str = std::str::from_utf8(op_bytes)
            .map_err(|e| format!("Invalid UTF-8 op name from JS: {e}"))?;
        let payload_str = std::str::from_utf8(payload_bytes)
            .map_err(|e| format!("Invalid UTF-8 payload from JS: {e}"))?;

        (cb_ctx.host_invoke)(op_str, payload_str)
    }));

    match outcome {
        Ok(Ok(json_bytes)) => {
            if !out_buf.is_null() {
                unsafe {
                    *out_buf = vec_into_qjs_buffer(json_bytes);
                }
            }
            0
        }
        Ok(Err(err_msg)) => {
            if !out_buf.is_null() {
                unsafe {
                    *out_buf = vec_into_qjs_buffer(err_msg.into_bytes());
                }
            }
            1
        }
        Err(_) => {
            if !out_buf.is_null() {
                unsafe {
                    *out_buf =
                        vec_into_qjs_buffer(b"Internal panic inside VCP Host bridge".to_vec());
                }
            }
            2
        }
    }
}

unsafe extern "C" fn check_deadline_trampoline(userdata: *mut c_void) -> i32 {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() {
            return false;
        }
        // SAFETY: `userdata` points to `CallbackContext` alive on the calling stack frame.
        let cb_ctx = unsafe { &mut *(userdata as *mut CallbackContext<'_>) };
        (cb_ctx.check_deadline)()
    }));

    match outcome {
        Ok(expired) => i32::from(expired),
        Err(_) => 1,
    }
}

/// Returns the linked QuickJS-NG engine version string (e.g. `"0.18.0"`).
pub fn quickjs_version() -> &'static str {
    // SAFETY: `vcp_qjs_version` returns a static NUL-terminated ASCII literal.
    let ptr = unsafe { vcp_qjs_version() };
    if ptr.is_null() {
        return "unknown";
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or("unknown")
}

/// Executes a JavaScript plugin in a fresh, memory-capped QuickJS-NG sandbox.
pub fn execute_sandboxed<H, D>(
    spec: QuickJsRunSpec<'_>,
    mut host_invoke: H,
    mut check_deadline: D,
) -> Result<Value, String>
where
    H: FnMut(&str, &str) -> Result<Vec<u8>, String>,
    D: FnMut() -> bool,
{
    let mut cb_ctx = CallbackContext {
        host_invoke: &mut host_invoke,
        check_deadline: &mut check_deadline,
    };

    let params = VcpQjsExecParams {
        plugin_name_ptr: spec.plugin_name.as_ptr(),
        plugin_name_len: spec.plugin_name.len(),
        bootstrap_js_ptr: spec.bootstrap_js.as_ptr(),
        bootstrap_js_len: spec.bootstrap_js.len(),
        config_json_ptr: spec.config_json.as_ptr(),
        config_json_len: spec.config_json.len(),
        script_ptr: spec.script_source.as_ptr(),
        script_len: spec.script_source.len(),
        args_json_ptr: spec.args_json.as_ptr(),
        args_json_len: spec.args_json.len(),
        ctx_json_ptr: spec.ctx_json.as_ptr(),
        ctx_json_len: spec.ctx_json.len(),
        entry_mode: spec.entry_mode as u32,
        memory_limit_bytes: spec.limits.memory_limit_bytes,
        max_stack_bytes: spec.limits.max_stack_bytes,
        max_interrupt_ticks: spec.limits.max_interrupt_ticks,
        max_job_rounds: spec.limits.max_job_rounds,
        check_leaks: u32::from(cfg!(test)),
        userdata: (&mut cb_ctx as *mut CallbackContext<'_>).cast::<c_void>(),
        host_invoke: host_invoke_trampoline,
        check_deadline: check_deadline_trampoline,
        rust_free: rust_free_trampoline,
    };

    let mut raw_out = VcpQjsBuffer {
        ptr: std::ptr::null_mut(),
        len: 0,
        cap: 0,
    };

    // SAFETY: All byte pointers in `params` borrow from `spec` which outlives this call,
    // and `cb_ctx` lives on the current stack frame until `vcp_qjs_execute` returns.
    let rc = unsafe { vcp_qjs_execute(&params, &mut raw_out) };
    let guard = CBufferGuard(raw_out);

    let out_bytes: &[u8] = if guard.0.ptr.is_null() || guard.0.len == 0 {
        &[]
    } else {
        // SAFETY: `guard.0.ptr` is valid for `guard.0.len` bytes allocated by `malloc`.
        unsafe { std::slice::from_raw_parts(guard.0.ptr, guard.0.len) }
    };

    if rc == 0 {
        if out_bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice::<Value>(out_bytes)
            .map_err(|e| format!("解析 QuickJS 返回 JSON 失败: {e}"))
    } else {
        let msg = if out_bytes.is_empty() {
            format!("JS 插件 '{}' 执行失败", spec.plugin_name)
        } else {
            String::from_utf8_lossy(out_bytes).into_owned()
        };
        Err(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TEST_BOOTSTRAP: &str = r#"
    (function(rawInvoke, rawConfig) {
      globalThis.vcp = {
        config: Object.freeze(rawConfig || {}),
        call: (method, params) => Promise.resolve().then(() => rawInvoke("call", JSON.stringify({ method, params: params || {} }))),
      };
      globalThis.module = { exports: {} };
      globalThis.exports = globalThis.module.exports;
    })
    "#;

    #[test]
    fn reports_expected_quickjs_ng_version() {
        assert_eq!(quickjs_version(), "0.18.0");
    }

    #[test]
    fn executes_async_script_and_host_bridge_with_zero_leaks() {
        let val = execute_sandboxed(
            QuickJsRunSpec {
                plugin_name: "FastProbe",
                bootstrap_js: TEST_BOOTSTRAP,
                config_json: r#"{"tag":"qjs"}"#,
                script_source: r#"
                    async function execute(args, ctx) {
                        const res = await vcp.call("app.ping", { n: args.x + 1 });
                        return { tag: vcp.config.tag, pong: res.pong, who: ctx.pluginName };
                    }
                "#,
                args_json: r#"{"x":41}"#,
                ctx_json: r#"{"pluginName":"FastProbe"}"#,
                entry_mode: QuickJsEntryMode::Execute,
                limits: QuickJsSandboxLimits::default(),
            },
            |op, payload| {
                assert_eq!(op, "call");
                let parsed: Value = serde_json::from_str(payload).unwrap();
                assert_eq!(parsed["method"], "app.ping");
                assert_eq!(parsed["params"]["n"], 42);
                Ok(serde_json::to_vec(&json!({ "pong": 420 })).unwrap())
            },
            || false,
        )
        .expect("QuickJS execution succeeds");

        assert_eq!(val["tag"], "qjs");
        assert_eq!(val["pong"], 420);
        assert_eq!(val["who"], "FastProbe");
    }

    #[test]
    fn enforces_memory_limit_and_interrupt_limit_cleanly() {
        // 1. Hard OOM limit (uncatchable even with try/catch in QuickJS-NG v0.18.0!)
        let oom_err = execute_sandboxed(
            QuickJsRunSpec {
                plugin_name: "MemBomb",
                bootstrap_js: TEST_BOOTSTRAP,
                config_json: "{}",
                script_source: r#"
                    function execute() {
                        try {
                            const arr = [];
                            while (true) { arr.push("x".repeat(65536)); }
                        } catch (_) {
                            return "escaped";
                        }
                    }
                "#,
                args_json: "{}",
                ctx_json: "{}",
                entry_mode: QuickJsEntryMode::Execute,
                limits: QuickJsSandboxLimits {
                    memory_limit_bytes: 2 * 1024 * 1024,
                    ..QuickJsSandboxLimits::default()
                },
            },
            |_, _| Ok(b"null".to_vec()),
            || false,
        )
        .expect_err("OOM must terminate plugin and not be swallowable");
        assert!(oom_err.contains("MemBomb"));

        // 2. Infinite loop interrupt
        let loop_err = execute_sandboxed(
            QuickJsRunSpec {
                plugin_name: "SpinLock",
                bootstrap_js: TEST_BOOTSTRAP,
                config_json: "{}",
                script_source: "function execute() { while (true) {} }",
                args_json: "{}",
                ctx_json: "{}",
                entry_mode: QuickJsEntryMode::Execute,
                limits: QuickJsSandboxLimits {
                    max_interrupt_ticks: 50,
                    ..QuickJsSandboxLimits::default()
                },
            },
            |_, _| Ok(b"null".to_vec()),
            || false,
        )
        .expect_err("infinite loop must trigger interrupt limit");
        assert!(loop_err.contains("SpinLock"));
    }
}
