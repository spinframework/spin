//! Direct core-module WASI Preview 2 (`wasi:http`, `wasi:io`, `wasi:clocks`, `wasi:random`,
//! `wasi:cli`, `wasi:filesystem`), `wasi_snapshot_preview1`, and `lean:crypto/v1` host shims.
//!
//! Binds dynamically to whichever `@0.2.*` versions the core module imports so any
//! `leptos_wasi`, `laravel-wasi`, or Spin Rust SDK WASIp2 component runs natively.

use std::collections::BTreeSet;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::sync::Notify;
use wasmtime::{Caller, Linker, Memory, Result, StoreLimits, TypedFunc};

use crate::crypto;
use crate::extract::strip_wasi_p2_version;
use crate::guard::RunGuard;
use crate::rng::{MAX_RANDOM_BYTES, WorkerRng};

pub const INCOMING_REQUEST: u32 = 1;
const REQUEST_HEADERS: u32 = 2;
const REQUEST_BODY: u32 = 3;
const REQUEST_BODY_STREAM: u32 = 4;
const OUTGOING_RESPONSE: u32 = 6;
const RESPONSE_BODY: u32 = 7;
const RESPONSE_BODY_STREAM: u32 = 8;
const STDERR: u32 = 9;
pub const RESPONSE_OUTPARAM: u32 = 10;
const STDIN: u32 = 11;
const STDOUT: u32 = 12;
const OUTGOING_REQ_BODY_STREAM: u32 = 13;
const TABLE_BASE: u32 = 100;

const ERROR_HTTP_REQUEST_DENIED: u8 = 15;

/// Returns true for Spin-synthesized request headers that clients must not spoof.
#[inline]
pub(crate) fn is_spin_synthetic_header(name: &str) -> bool {
    name.starts_with("spin-path-match-")
        || matches!(
            name,
            "spin-full-url"
                | "spin-path-info"
                | "spin-matched-route"
                | "spin-component-route"
                | "spin-raw-component-route"
                | "spin-base-path"
                | "spin-client-addr"
        )
}

type HeaderPairs = Vec<(String, Vec<u8>)>;
type OutboundOutcome = std::result::Result<(u16, HeaderPairs, Bytes), u8>;

/// Convert a Wasm 32-bit address to `usize`.
#[inline]
pub fn addr(ptr: u32) -> usize {
    ptr as usize
}

/// `wasi:http/types.header-error.invalid-syntax`.
const HEADER_ERROR_INVALID_SYNTAX: u8 = 0;

/// Returns true if a guest-supplied field can be written to the wire as one header line.
///
/// `format_response_into` copies names and values verbatim, so a CR, LF or NUL here would
/// let a guest that echoes user input split the response.
fn is_valid_field(name: &str, value: &[u8]) -> bool {
    !name.is_empty()
        && name.bytes().all(crate::mailbox::is_token)
        && memchr::memchr3(b'\r', b'\n', 0, value).is_none()
}

/// HTTP/1.1 reason phrase for common status codes.
#[inline]
pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        417 => "Expectation Failed",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// Optional Spin route metadata for lazy `spin-*` header synthesis.
#[derive(Clone, Debug, Default)]
pub struct SpinRouteMeta {
    pub raw_route: Arc<str>,
    pub based_route: Arc<str>,
    pub component_route: Arc<str>,
    pub path_info: String,
    /// The route is the app's single `/...` route, so the trailing wildcard (and therefore
    /// `spin-path-info`) is the request path itself and `path_info` is left empty.
    pub path_info_from_target: bool,
    pub named_wildcards: Vec<(String, String)>,
    pub client_addr: Option<SocketAddr>,
    pub is_tls: bool,
}

#[derive(Default)]
struct PendingOutbound {
    outcome: Mutex<Option<OutboundOutcome>>,
    notify: Notify,
}

enum Resource {
    Fields(HeaderPairs),
    PollableTimer(Instant),
    PollableReady,
    PollableOutbound(Arc<PendingOutbound>),
    OutgoingRequest {
        method: String,
        scheme: Option<String>,
        authority: Option<String>,
        path_with_query: Option<String>,
        #[expect(dead_code)]
        headers: HeaderPairs,
        body: Vec<u8>,
    },
    RequestOptions,
    FutureIncomingResponse(Arc<PendingOutbound>),
    IncomingResponse {
        status: u16,
        headers: HeaderPairs,
        body: Bytes,
    },
    IncomingBody(Bytes),
    InputStream {
        data: Bytes,
        pos: usize,
    },
}

struct Table {
    slots: Vec<Option<Resource>>,
}

impl Table {
    fn new() -> Self {
        Self {
            slots: Vec::with_capacity(16),
        }
    }

    fn insert(&mut self, res: Resource) -> u32 {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(res);
                return TABLE_BASE + i as u32;
            }
        }
        let idx = self.slots.len() as u32;
        self.slots.push(Some(res));
        TABLE_BASE + idx
    }

    fn get(&self, handle: u32) -> Option<&Resource> {
        let idx = handle.checked_sub(TABLE_BASE)? as usize;
        self.slots.get(idx)?.as_ref()
    }

    fn get_mut(&mut self, handle: u32) -> Option<&mut Resource> {
        let idx = handle.checked_sub(TABLE_BASE)? as usize;
        self.slots.get_mut(idx)?.as_mut()
    }

    fn remove(&mut self, handle: u32) -> Option<Resource> {
        let idx = handle.checked_sub(TABLE_BASE)? as usize;
        self.slots.get_mut(idx)?.take()
    }

    fn clear(&mut self) {
        self.slots.clear();
    }
}

/// Per-instance host state stored inside `wasmtime::Store<Host>`.
pub struct Host {
    pub memory: Option<Memory>,
    pub realloc: Option<TypedFunc<(u32, u32, u32, u32), u32>>,
    pub limits: StoreLimits,
    pub env: Vec<(String, String)>,
    pub outbound_client: Option<reqwest::Client>,
    pub allowed_outbound_hosts: Arc<Vec<String>>,
    pub start_instant: Instant,

    // Per-request state (reset between requests without reallocating backing buffers)
    pub req_method: Vec<u8>,
    pub req_target: Vec<u8>,
    pub req_raw_headers: Vec<u8>,
    pub req_body: Vec<u8>,
    pub req_body_pos: usize,
    pub req_route_meta: SpinRouteMeta,
    pub parsed_req_headers: HeaderPairs,
    pub parsed_req_headers_ready: bool,

    // Per-response state (used on the non-mailbox `wasi:http` path)
    pub resp_status: u16,
    pub resp_headers: HeaderPairs,
    pub resp_body: Vec<u8>,
    pub resp_set: bool,
    pub resp_finished: bool,

    /// Limits on how long the guest may hold the worker thread.
    pub guard: RunGuard,
    /// Most bytes the guest may queue in one body. Bodies are held in host memory until the
    /// guest returns, so without a limit a guest could grow them past its own memory limit.
    max_body_bytes: usize,

    rng: WorkerRng,
    table: Table,
}

impl Host {
    pub fn new(
        limits: StoreLimits,
        env: Vec<(String, String)>,
        allowed_outbound_hosts: Arc<Vec<String>>,
        guard: RunGuard,
        max_body_bytes: usize,
    ) -> Self {
        Self {
            memory: None,
            realloc: None,
            limits,
            env,
            outbound_client: None,
            allowed_outbound_hosts,
            start_instant: Instant::now(),
            req_method: Vec::with_capacity(16),
            req_target: Vec::with_capacity(256),
            req_raw_headers: Vec::with_capacity(1024),
            req_body: Vec::with_capacity(1024),
            req_body_pos: 0,
            req_route_meta: SpinRouteMeta::default(),
            parsed_req_headers: Vec::with_capacity(16),
            parsed_req_headers_ready: false,
            resp_status: 200,
            resp_headers: Vec::with_capacity(16),
            resp_body: Vec::with_capacity(4096),
            resp_set: false,
            resp_finished: false,
            guard,
            max_body_bytes,
            rng: WorkerRng::new_unseeded(),
            table: Table::new(),
        }
    }

    /// Resets per-request state for instance reuse.
    #[inline]
    pub fn reset_for_request(
        &mut self,
        method: &[u8],
        target: &[u8],
        raw_headers: &[u8],
        body: &[u8],
        meta: SpinRouteMeta,
    ) {
        self.req_method.clear();
        self.req_method.extend_from_slice(method);
        self.req_target.clear();
        self.req_target.extend_from_slice(target);
        self.req_raw_headers.clear();
        self.req_raw_headers.extend_from_slice(raw_headers);
        self.req_body.clear();
        self.req_body.extend_from_slice(body);
        self.req_body_pos = 0;
        self.req_route_meta = meta;
        self.parsed_req_headers.clear();
        self.parsed_req_headers_ready = false;
        self.resp_status = 200;
        self.resp_headers.clear();
        self.resp_body.clear();
        self.resp_set = false;
        self.resp_finished = false;
        self.table.clear();
    }

    /// Clears per-request state when the whole request was placed in the guest's mailbox.
    ///
    /// The request is not copied (the guest reads it from the mailbox), but nothing from the
    /// previous request on this reused instance may survive: a guest that answers through
    /// `wasi:http` instead of the mailbox would otherwise read the earlier client's request
    /// or append to its response body.
    #[inline]
    pub fn reset_for_placed_request(&mut self) {
        self.req_method.clear();
        self.req_target.clear();
        self.req_raw_headers.clear();
        self.req_body.clear();
        self.req_body_pos = 0;
        if !self.req_route_meta.raw_route.is_empty() {
            self.req_route_meta = SpinRouteMeta::default();
        }
        self.parsed_req_headers.clear();
        self.parsed_req_headers_ready = false;
        self.resp_status = 200;
        self.resp_headers.clear();
        self.resp_body.clear();
        self.resp_set = false;
        self.resp_finished = false;
        self.table.clear();
    }

    /// Lazily parses raw HTTP/1.1 headers + synthesizes Spin's `spin-*` headers,
    /// reusing the `parsed_req_headers` `Vec` allocation across requests.
    fn ensure_req_headers(&mut self) -> &HeaderPairs {
        if !self.parsed_req_headers_ready {
            self.parsed_req_headers.clear();
            let mut host_val: Option<String> = None;
            let mut rest = self.req_raw_headers.as_slice();
            while !rest.is_empty() {
                let line_end = memchr::memchr(b'\n', rest).unwrap_or(rest.len());
                let line = if line_end > 0 && rest[line_end - 1] == b'\r' {
                    &rest[..line_end - 1]
                } else {
                    &rest[..line_end]
                };
                rest = if line_end < rest.len() {
                    &rest[line_end + 1..]
                } else {
                    &[]
                };
                if let Some(colon) = memchr::memchr(b':', line) {
                    let name = String::from_utf8_lossy(&line[..colon]).to_ascii_lowercase();
                    let val = line[colon + 1..].trim_ascii().to_vec();
                    if name == "host" && host_val.is_none() {
                        host_val = Some(String::from_utf8_lossy(&val).into_owned());
                    }
                    if name != "connection" && !is_spin_synthetic_header(&name) {
                        self.parsed_req_headers.push((name, val));
                    }
                }
            }
            // Synthesize Spin built-in headers if route metadata was populated.
            if !self.req_route_meta.raw_route.is_empty() {
                let scheme = if self.req_route_meta.is_tls {
                    "https"
                } else {
                    "http"
                };
                let host = host_val.as_deref().unwrap_or("localhost");
                let target = String::from_utf8_lossy(&self.req_target);
                self.parsed_req_headers.push((
                    "spin-full-url".into(),
                    format!("{scheme}://{host}{target}").into_bytes(),
                ));
                let path_info = if self.req_route_meta.path_info_from_target {
                    let target = self.req_target.as_slice();
                    target.split(|&b| b == b'?').next().unwrap_or(target)
                } else {
                    self.req_route_meta.path_info.as_bytes()
                };
                self.parsed_req_headers
                    .push(("spin-path-info".into(), path_info.to_vec()));
                self.parsed_req_headers.push((
                    "spin-matched-route".into(),
                    self.req_route_meta.based_route.as_bytes().to_vec(),
                ));
                self.parsed_req_headers.push((
                    "spin-component-route".into(),
                    self.req_route_meta.component_route.as_bytes().to_vec(),
                ));
                self.parsed_req_headers.push((
                    "spin-raw-component-route".into(),
                    self.req_route_meta.raw_route.as_bytes().to_vec(),
                ));
                self.parsed_req_headers
                    .push(("spin-base-path".into(), b"/".to_vec()));
                if let Some(addr) = self.req_route_meta.client_addr {
                    let mut buf = [0u8; 64];
                    let mut cursor = std::io::Cursor::new(&mut buf[..]);
                    let bytes = if write!(cursor, "{addr}").is_ok() {
                        let len = cursor.position() as usize;
                        buf[..len].to_vec()
                    } else {
                        addr.to_string().into_bytes()
                    };
                    self.parsed_req_headers
                        .push(("spin-client-addr".into(), bytes));
                }
                for (wild_name, wild_val) in &self.req_route_meta.named_wildcards {
                    let header_name = format!(
                        "spin-path-match-{}",
                        wild_name.to_ascii_lowercase().replace('_', "-")
                    );
                    self.parsed_req_headers
                        .push((header_name, wild_val.as_bytes().to_vec()));
                }
            }
            self.parsed_req_headers_ready = true;
        }
        &self.parsed_req_headers
    }

    /// Formats the buffered `wasi:http` response directly into `out`.
    pub fn format_response_into(&self, method: &[u8], out: &mut Vec<u8>) -> u16 {
        let status = self.resp_status;
        out.clear();
        let _ = write!(out, "HTTP/1.1 {status} {}\r\n", reason(status));
        let mut declared_len: Option<&[u8]> = None;
        for (name, val) in &self.resp_headers {
            if name.eq_ignore_ascii_case("content-length") {
                declared_len = Some(val);
                continue;
            }
            if name.eq_ignore_ascii_case("transfer-encoding") {
                continue;
            }
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(val);
            out.extend_from_slice(b"\r\n");
        }
        if method == b"HEAD" {
            if let Some(len) = declared_len {
                out.extend_from_slice(b"content-length: ");
                out.extend_from_slice(len);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"\r\n");
        } else {
            let _ = write!(out, "content-length: {}\r\n\r\n", self.resp_body.len());
            out.extend_from_slice(&self.resp_body);
        }
        status
    }
}

/// Allocates `size` bytes with `align` inside guest linear memory via `cabi_realloc` (sync).
fn guest_alloc_sync(caller: &mut Caller<'_, Host>, size: u32, align: u32) -> Result<u32> {
    if size == 0 {
        return Ok(align.max(1));
    }
    let realloc = caller
        .data()
        .realloc
        .clone()
        .ok_or_else(|| wasmtime::format_err!("guest missing cabi_realloc"))?;
    realloc.call(&mut *caller, (0, 0, align, size))
}

/// Allocates `size` bytes with `align` inside guest linear memory via `cabi_realloc` (async).
async fn guest_alloc_async(caller: &mut Caller<'_, Host>, size: u32, align: u32) -> Result<u32> {
    if size == 0 {
        return Ok(align.max(1));
    }
    let realloc = caller
        .data()
        .realloc
        .clone()
        .ok_or_else(|| wasmtime::format_err!("guest missing cabi_realloc"))?;
    realloc.call_async(&mut *caller, (0, 0, align, size)).await
}

fn mem_read_vec(caller: &Caller<'_, Host>, ptr: u32, len: u32) -> Result<Vec<u8>> {
    let mem = caller
        .data()
        .memory
        .ok_or_else(|| wasmtime::format_err!("guest memory not initialized"))?;
    let data = mem.data(caller);
    let start = addr(ptr);
    let end = start
        .checked_add(addr(len))
        .ok_or_else(|| wasmtime::format_err!("pointer overflow"))?;
    let slice = data
        .get(start..end)
        .ok_or_else(|| wasmtime::format_err!("guest read out of bounds"))?;
    Ok(slice.to_vec())
}

fn mem_write(caller: &mut Caller<'_, Host>, ptr: u32, bytes: &[u8]) -> Result<()> {
    let mem = caller
        .data()
        .memory
        .ok_or_else(|| wasmtime::format_err!("guest memory not initialized"))?;
    let data = mem.data_mut(caller);
    let start = addr(ptr);
    let end = start
        .checked_add(bytes.len())
        .ok_or_else(|| wasmtime::format_err!("pointer overflow"))?;
    let dst = data
        .get_mut(start..end)
        .ok_or_else(|| wasmtime::format_err!("guest write out of bounds"))?;
    dst.copy_from_slice(bytes);
    Ok(())
}

fn mem_write_u32(caller: &mut Caller<'_, Host>, ptr: u32, val: u32) -> Result<()> {
    mem_write(caller, ptr, &val.to_le_bytes())
}

fn mem_write_u64(caller: &mut Caller<'_, Host>, ptr: u32, val: u64) -> Result<()> {
    mem_write(caller, ptr, &val.to_le_bytes())
}

fn mem_write_u8(caller: &mut Caller<'_, Host>, ptr: u32, val: u8) -> Result<()> {
    mem_write(caller, ptr, &[val])
}

/// Registers all host imports required by `import_modules` into `linker`.
pub fn register_imports(
    linker: &mut Linker<Host>,
    wasm_module: &wasmtime::Module,
    import_modules: &BTreeSet<String>,
    needs_async: bool,
) -> Result<()> {
    for module in import_modules {
        if module == "wasi_snapshot_preview1" {
            register_wasip1(linker)?;
            continue;
        }
        if module == crypto::CRYPTO_MODULE {
            crypto::add_to_linker(linker)?;
            continue;
        }
        let Some(base) = strip_wasi_p2_version(module) else {
            continue;
        };
        match base {
            "wasi:http/types" => register_http_types(linker, module, needs_async)?,
            "wasi:http/outgoing-handler" => register_http_outgoing(linker, module)?,
            "wasi:io/streams" => register_io_streams(linker, module, needs_async)?,
            "wasi:io/poll" => register_io_poll(linker, module, needs_async)?,
            "wasi:io/error" => register_io_error(linker, module, needs_async)?,
            "wasi:clocks/monotonic-clock" => register_monotonic_clock(linker, module)?,
            "wasi:clocks/wall-clock" => register_wall_clock(linker, module)?,
            "wasi:random/random" => register_random(linker, module, needs_async)?,
            "wasi:random/insecure" => register_insecure_random(linker, module, needs_async)?,
            "wasi:random/insecure-seed" => register_insecure_seed(linker, module)?,
            "wasi:cli/environment" => register_cli_env(linker, module, needs_async)?,
            "wasi:cli/exit" => register_cli_exit(linker, module)?,
            "wasi:cli/stdin" => {
                linker.func_wrap(module, "get-stdin", || STDIN)?;
            }
            "wasi:cli/stdout" => {
                linker.func_wrap(module, "get-stdout", || STDOUT)?;
            }
            "wasi:cli/stderr" => {
                linker.func_wrap(module, "get-stderr", || STDERR)?;
            }
            "wasi:cli/terminal-input" => {
                linker.func_wrap(module, "[resource-drop]terminal-input", |_: u32| {})?;
            }
            "wasi:cli/terminal-output" => {
                linker.func_wrap(module, "[resource-drop]terminal-output", |_: u32| {})?;
            }
            "wasi:cli/terminal-stdin" => {
                linker.func_wrap(
                    module,
                    "get-terminal-stdin",
                    |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
                        mem_write_u8(&mut c, ret, 0)
                    },
                )?;
            }
            "wasi:cli/terminal-stdout" => {
                linker.func_wrap(
                    module,
                    "get-terminal-stdout",
                    |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
                        mem_write_u8(&mut c, ret, 0)
                    },
                )?;
            }
            "wasi:cli/terminal-stderr" => {
                linker.func_wrap(
                    module,
                    "get-terminal-stderr",
                    |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
                        mem_write_u8(&mut c, ret, 0)
                    },
                )?;
            }
            "wasi:filesystem/types" => register_fs_types(linker, module)?,
            "wasi:filesystem/preopens" => {
                linker.func_wrap(
                    module,
                    "get-directories",
                    |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
                        mem_write_u32(&mut c, ret, 0)?;
                        mem_write_u32(&mut c, ret + 4, 0)
                    },
                )?;
            }
            _ => {}
        }
    }
    register_sockets_denied(linker, wasm_module)?;
    register_fs_fallback_stubs(linker, wasm_module)?;
    Ok(())
}

/// Registers any remaining `wasi:filesystem/types` imports not explicitly bound by
/// `register_fs_types` when a component has no mounted `files`.
///
/// Because `preopens::get-directories` returns an empty list, no valid descriptor
/// handle can exist; stubbing the remaining methods keeps Rust `wasm32-wasip2`
/// binaries that link `std::fs` (e.g. `read-directory`, `unlink-file-at`) on
/// `spin-fast-http`.
fn register_fs_fallback_stubs(
    linker: &mut Linker<Host>,
    wasm_module: &wasmtime::Module,
) -> Result<()> {
    for import in wasm_module.imports() {
        let Some(base) = strip_wasi_p2_version(import.module()) else {
            continue;
        };
        if base != "wasi:filesystem/types" {
            continue;
        }
        let fn_name = import.name();
        if matches!(
            fn_name,
            "[resource-drop]descriptor"
                | "[resource-drop]directory-entry-stream"
                | "[method]descriptor.read-via-stream"
                | "[method]descriptor.write-via-stream"
                | "[method]descriptor.append-via-stream"
                | "[method]descriptor.get-type"
                | "[method]descriptor.stat"
                | "[method]descriptor.stat-at"
                | "[method]descriptor.open-at"
                | "[method]descriptor.read"
                | "[method]descriptor.write"
                | "[method]descriptor.get-flags"
                | "[method]descriptor.metadata-hash"
                | "[method]descriptor.metadata-hash-at"
                | "filesystem-error-code"
        ) {
            continue;
        }
        let wasmtime::ExternType::Func(func_ty) = import.ty() else {
            continue;
        };
        let mod_name = import.module().to_owned();
        let name_owned = fn_name.to_owned();
        if name_owned.starts_with("[resource-drop]") {
            linker.func_new(&mod_name, &name_owned, func_ty, |_, _, _| Ok(()))?;
        } else {
            linker.func_new(&mod_name, &name_owned, func_ty, |_, _, _| {
                Err(wasmtime::format_err!(
                    "wasi:filesystem descriptor unavailable (no mounted files)"
                ))
            })?;
        }
    }
    Ok(())
}

/// Registers `wasi:sockets/*` imports for components with no `allowed_outbound_hosts`.
///
/// Components that allow outbound networking fall back to Spin's `FactorsExecutor`
/// in `spin-trigger-http`. Stubbing `wasi:sockets/*` to return `error-code::access-denied`
/// (`1` at offset 4 of `result<own<...>, error-code>`) keeps standard Rust `wasm32-wasip2`
/// components (which transitively link `std::net` socket symbols) on `spin-fast-http`.
fn register_sockets_denied(
    linker: &mut Linker<Host>,
    wasm_module: &wasmtime::Module,
) -> Result<()> {
    for import in wasm_module.imports() {
        let Some(base) = strip_wasi_p2_version(import.module()) else {
            continue;
        };
        if !matches!(
            base,
            "wasi:sockets/network"
                | "wasi:sockets/instance-network"
                | "wasi:sockets/tcp"
                | "wasi:sockets/tcp-create-socket"
                | "wasi:sockets/udp"
                | "wasi:sockets/udp-create-socket"
                | "wasi:sockets/ip-name-lookup"
        ) {
            continue;
        }
        let wasmtime::ExternType::Func(func_ty) = import.ty() else {
            continue;
        };
        let mod_name = import.module().to_owned();
        let fn_name = import.name().to_owned();
        if fn_name == "instance-network" {
            linker.func_new(&mod_name, &fn_name, func_ty, |_, _, results| {
                if let Some(slot) = results.first_mut() {
                    *slot = wasmtime::Val::I32(1);
                }
                Ok(())
            })?;
        } else if fn_name.starts_with("[resource-drop]") {
            linker.func_new(&mod_name, &fn_name, func_ty, |_, _, _| Ok(()))?;
        } else if matches!(
            fn_name.as_str(),
            "create-tcp-socket" | "create-udp-socket" | "resolve-addresses"
        ) {
            linker.func_new(&mod_name, &fn_name, func_ty, |mut c, params, _| {
                if let Some(wasmtime::Val::I32(ret)) = params.last() {
                    let ret = *ret as u32;
                    // Canonical ABI for `result<own<...>, error-code>`:
                    // discriminant 1 = Err at +0, `error-code::access-denied` = 1 at +4.
                    mem_write_u8(&mut c, ret, 1)?;
                    mem_write_u8(&mut c, ret + 4, 1)?;
                }
                Ok(())
            })?;
        } else {
            linker.func_new(&mod_name, &fn_name, func_ty, |_, _, _| {
                Err(wasmtime::format_err!(
                    "wasi:sockets access denied (allowed_outbound_hosts is empty)"
                ))
            })?;
        }
    }
    Ok(())
}

fn register_http_types(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    // Resource drops
    for drop_name in [
        "[resource-drop]incoming-request",
        "[resource-drop]outgoing-request",
        "[resource-drop]request-options",
        "[resource-drop]response-outparam",
        "[resource-drop]incoming-response",
        "[resource-drop]incoming-body",
        "[resource-drop]future-trailers",
        "[resource-drop]outgoing-response",
        "[resource-drop]outgoing-body",
        "[resource-drop]future-incoming-response",
        "[resource-drop]fields",
    ] {
        linker.func_wrap(m, drop_name, |mut c: Caller<'_, Host>, h: u32| {
            if h >= TABLE_BASE {
                c.data_mut().table.remove(h);
            }
        })?;
    }

    // [constructor]fields() -> u32
    linker.func_wrap(m, "[constructor]fields", |mut c: Caller<'_, Host>| -> u32 {
        c.data_mut().table.insert(Resource::Fields(Vec::new()))
    })?;

    // [static]fields.from-list(ptr, len, ret)
    linker.func_wrap(
        m,
        "[static]fields.from-list",
        |mut c: Caller<'_, Host>, ptr: u32, len: u32, ret: u32| -> Result<()> {
            // `len` is guest-controlled: bounds-check the list against guest memory before
            // sizing anything from it.
            let byte_len = len
                .checked_mul(16)
                .ok_or_else(|| wasmtime::format_err!("fields.from-list: list length overflows"))?;
            let raw = mem_read_vec(&c, ptr, byte_len)?;
            let mut pairs = Vec::with_capacity(raw.len() / 16);
            for entry in raw.as_chunks::<16>().0 {
                let word = |i: usize| u32::from_le_bytes(entry[i..i + 4].try_into().unwrap());
                let key =
                    String::from_utf8_lossy(&mem_read_vec(&c, word(0), word(4))?).into_owned();
                let val = mem_read_vec(&c, word(8), word(12))?;
                if !is_valid_field(&key, &val) {
                    mem_write_u8(&mut c, ret, 1)?; // Err
                    return mem_write_u8(&mut c, ret + 4, HEADER_ERROR_INVALID_SYNTAX);
                }
                pairs.push((key, val));
            }
            let handle = c.data_mut().table.insert(Resource::Fields(pairs));
            mem_write_u8(&mut c, ret, 0)?; // Ok
            mem_write_u32(&mut c, ret + 4, handle)
        },
    )?;

    // [method]fields.has(h, ptr, len) -> u32
    linker.func_wrap(
        m,
        "[method]fields.has",
        |mut c: Caller<'_, Host>, h: u32, ptr: u32, len: u32| -> Result<u32> {
            let key = String::from_utf8_lossy(&mem_read_vec(&c, ptr, len)?).to_ascii_lowercase();
            let found = if h == REQUEST_HEADERS {
                c.data_mut()
                    .ensure_req_headers()
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case(&key))
            } else if let Some(Resource::Fields(f)) = c.data().table.get(h) {
                f.iter().any(|(k, _)| k.eq_ignore_ascii_case(&key))
            } else {
                false
            };
            Ok(u32::from(found))
        },
    )?;

    // [method]fields.append(h, k_ptr, k_len, v_ptr, v_len, ret)
    linker.func_wrap(
        m,
        "[method]fields.append",
        |mut c: Caller<'_, Host>,
         h: u32,
         kp: u32,
         kl: u32,
         vp: u32,
         vl: u32,
         ret: u32|
         -> Result<()> {
            let key = String::from_utf8_lossy(&mem_read_vec(&c, kp, kl)?).into_owned();
            let val = mem_read_vec(&c, vp, vl)?;
            if !is_valid_field(&key, &val) {
                mem_write_u8(&mut c, ret, 1)?; // Err
                return mem_write_u8(&mut c, ret + 1, HEADER_ERROR_INVALID_SYNTAX);
            }
            if let Some(Resource::Fields(f)) = c.data_mut().table.get_mut(h) {
                f.push((key, val));
            }
            mem_write_u8(&mut c, ret, 0)
        },
    )?;

    // [method]fields.delete(h, k_ptr, k_len, ret)
    linker.func_wrap(
        m,
        "[method]fields.delete",
        |mut c: Caller<'_, Host>, h: u32, kp: u32, kl: u32, ret: u32| -> Result<()> {
            let key = String::from_utf8_lossy(&mem_read_vec(&c, kp, kl)?).into_owned();
            if let Some(Resource::Fields(f)) = c.data_mut().table.get_mut(h) {
                f.retain(|(k, _)| !k.eq_ignore_ascii_case(&key));
            }
            mem_write_u8(&mut c, ret, 0)
        },
    )?;

    // [method]fields.set(h, k_ptr, k_len, vals_ptr, vals_len, ret)
    linker.func_wrap(
        m,
        "[method]fields.set",
        |mut c: Caller<'_, Host>,
         h: u32,
         kp: u32,
         kl: u32,
         vp: u32,
         vl: u32,
         ret: u32|
         -> Result<()> {
            let key = String::from_utf8_lossy(&mem_read_vec(&c, kp, kl)?).into_owned();
            let byte_len = vl
                .checked_mul(8)
                .ok_or_else(|| wasmtime::format_err!("fields.set: value list length overflows"))?;
            let raw = mem_read_vec(&c, vp, byte_len)?;
            let mut vals = Vec::with_capacity(raw.len() / 8);
            for entry in raw.as_chunks::<8>().0 {
                let p = u32::from_le_bytes(entry[..4].try_into().unwrap());
                let l = u32::from_le_bytes(entry[4..].try_into().unwrap());
                vals.push(mem_read_vec(&c, p, l)?);
            }
            if vals.iter().any(|v| !is_valid_field(&key, v)) {
                mem_write_u8(&mut c, ret, 1)?; // Err
                return mem_write_u8(&mut c, ret + 1, HEADER_ERROR_INVALID_SYNTAX);
            }
            if let Some(Resource::Fields(f)) = c.data_mut().table.get_mut(h) {
                f.retain(|(k, _)| !k.eq_ignore_ascii_case(&key));
                for v in vals {
                    f.push((key.clone(), v));
                }
            }
            mem_write_u8(&mut c, ret, 0)
        },
    )?;

    // [method]fields.clone(h) -> u32
    linker.func_wrap(
        m,
        "[method]fields.clone",
        |mut c: Caller<'_, Host>, h: u32| -> u32 {
            let cloned = if h == REQUEST_HEADERS {
                c.data_mut().ensure_req_headers().clone()
            } else if let Some(Resource::Fields(f)) = c.data().table.get(h) {
                f.clone()
            } else {
                Vec::new()
            };
            c.data_mut().table.insert(Resource::Fields(cloned))
        },
    )?;

    // [method]incoming-request.headers(h) -> u32
    linker.func_wrap(
        m,
        "[method]incoming-request.headers",
        |_: Caller<'_, Host>, _h: u32| REQUEST_HEADERS,
    )?;

    // [method]incoming-request.consume(h, ret)
    linker.func_wrap(
        m,
        "[method]incoming-request.consume",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 0)?; // Ok
            mem_write_u32(&mut c, ret + 4, REQUEST_BODY)
        },
    )?;

    // [method]incoming-request.scheme(h, ret)
    linker.func_wrap(
        m,
        "[method]incoming-request.scheme",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            let is_tls = c.data().req_route_meta.is_tls;
            mem_write_u8(&mut c, ret, 1)?; // Some
            mem_write_u8(&mut c, ret + 4, if is_tls { 1 } else { 0 }) // HTTP=0, HTTPS=1
        },
    )?;

    // [constructor]outgoing-response(headers_handle) -> u32
    linker.func_wrap(
        m,
        "[constructor]outgoing-response",
        |mut c: Caller<'_, Host>, headers_h: u32| -> u32 {
            let headers = if let Some(Resource::Fields(f)) = c.data_mut().table.remove(headers_h) {
                f
            } else {
                Vec::new()
            };
            c.data_mut().resp_headers = headers;
            c.data_mut().resp_status = 200;
            OUTGOING_RESPONSE
        },
    )?;

    // [method]outgoing-response.status-code(h) -> u32
    linker.func_wrap(
        m,
        "[method]outgoing-response.status-code",
        |c: Caller<'_, Host>, _h: u32| -> u32 { u32::from(c.data().resp_status) },
    )?;

    // [method]outgoing-response.set-status-code(h, status) -> u32 (0 = Ok, 1 = Err)
    linker.func_wrap(
        m,
        "[method]outgoing-response.set-status-code",
        |mut c: Caller<'_, Host>, _h: u32, status: u32| -> u32 {
            if let Ok(code) = u16::try_from(status)
                && (100..=999).contains(&code)
            {
                c.data_mut().resp_status = code;
                0
            } else {
                1
            }
        },
    )?;

    // [method]outgoing-response.headers(h) -> u32
    linker.func_wrap(
        m,
        "[method]outgoing-response.headers",
        |mut c: Caller<'_, Host>, _h: u32| -> u32 {
            let hdrs = c.data().resp_headers.clone();
            c.data_mut().table.insert(Resource::Fields(hdrs))
        },
    )?;

    // [method]outgoing-response.body(h, ret)
    linker.func_wrap(
        m,
        "[method]outgoing-response.body",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 0)?; // Ok
            mem_write_u32(&mut c, ret + 4, RESPONSE_BODY)
        },
    )?;

    // [method]outgoing-body.write(h, ret)
    linker.func_wrap(
        m,
        "[method]outgoing-body.write",
        |mut c: Caller<'_, Host>, h: u32, ret: u32| -> Result<()> {
            let stream_h = if h == RESPONSE_BODY {
                RESPONSE_BODY_STREAM
            } else {
                OUTGOING_REQ_BODY_STREAM
            };
            mem_write_u8(&mut c, ret, 0)?; // Ok
            mem_write_u32(&mut c, ret + 4, stream_h)
        },
    )?;

    // [static]outgoing-body.finish(body_h, trailers_opt, trailers_h, ret)
    linker.func_wrap(
        m,
        "[static]outgoing-body.finish",
        |mut c: Caller<'_, Host>, h: u32, _t_opt: u32, _t_h: u32, ret: u32| -> Result<()> {
            if h == RESPONSE_BODY {
                c.data_mut().resp_finished = true;
            }
            mem_write_u8(&mut c, ret, 0) // Ok
        },
    )?;

    // [static]response-outparam.set(param, is_err, val, err_disc, p1, p2, p3, p4)
    // Wait: canonical ABI for `response-outparam.set(param: response-outparam, response: result<outgoing-response, error-code>)`
    // has 10 i32 params in WASI 0.2. Let's inspect actual Wasm signature dynamically or match the exact ABI:
    // Actually `result<own<outgoing-response>, error-code>` lowers to `(i32, i32, i32, i32, i64, i32, i32)` or similar.
    // Let's use `func_new` for `[static]response-outparam.set` so it accepts ANY canonical ABI lowering of `error-code`!
    linker.func_new(
        m,
        "[static]response-outparam.set",
        wasmtime::FuncType::new(
            linker.engine(),
            // WASI 0.2 canonical ABI lowering of `response-outparam.set(param, result<outgoing-response, error-code>)`
            // (param i32 i32 i32 i32 i64 i32 i32 i32 i32) -> ()
            [
                wasmtime::ValType::I32,
                wasmtime::ValType::I32,
                wasmtime::ValType::I32,
                wasmtime::ValType::I32,
                wasmtime::ValType::I64,
                wasmtime::ValType::I32,
                wasmtime::ValType::I32,
                wasmtime::ValType::I32,
                wasmtime::ValType::I32,
            ],
            [],
        ),
        |mut c, params, _results| {
            let is_err = params[1].unwrap_i32();
            if is_err == 0 {
                c.data_mut().resp_set = true;
            } else {
                c.data_mut().resp_status = 500;
                c.data_mut().resp_set = true;
            }
            Ok(())
        },
    )?;

    // [method]incoming-body.stream(h, ret)
    linker.func_wrap(
        m,
        "[method]incoming-body.stream",
        |mut c: Caller<'_, Host>, h: u32, ret: u32| -> Result<()> {
            let stream_h = if h == REQUEST_BODY {
                REQUEST_BODY_STREAM
            } else if let Some(Resource::IncomingBody(bytes)) = c.data_mut().table.remove(h) {
                c.data_mut().table.insert(Resource::InputStream {
                    data: bytes,
                    pos: 0,
                })
            } else {
                mem_write_u8(&mut c, ret, 1)?;
                return Ok(());
            };
            mem_write_u8(&mut c, ret, 0)?;
            mem_write_u32(&mut c, ret + 4, stream_h)
        },
    )?;

    // [static]incoming-body.finish(h) -> u32 (future-trailers)
    linker.func_wrap(
        m,
        "[static]incoming-body.finish",
        |mut c: Caller<'_, Host>, h: u32| -> u32 {
            if h >= TABLE_BASE {
                c.data_mut().table.remove(h);
            }
            c.data_mut().table.insert(Resource::PollableReady)
        },
    )?;

    // Outgoing HTTP request helpers
    linker.func_wrap(
        m,
        "[constructor]outgoing-request",
        |mut c: Caller<'_, Host>, headers_h: u32| -> u32 {
            let headers = if let Some(Resource::Fields(f)) = c.data_mut().table.remove(headers_h) {
                f
            } else {
                Vec::new()
            };
            c.data_mut().table.insert(Resource::OutgoingRequest {
                method: "GET".into(),
                scheme: None,
                authority: None,
                path_with_query: None,
                headers,
                body: Vec::new(),
            })
        },
    )?;

    linker.func_wrap(
        m,
        "[method]outgoing-request.set-scheme",
        |mut c: Caller<'_, Host>, h: u32, opt: u32, disc: u32, p: u32, l: u32| -> Result<u32> {
            let scheme = if opt == 0 {
                None
            } else {
                Some(match disc {
                    0 => "http".into(),
                    1 => "https".into(),
                    _ => String::from_utf8_lossy(&mem_read_vec(&c, p, l)?).into_owned(),
                })
            };
            if let Some(Resource::OutgoingRequest { scheme: s, .. }) = c.data_mut().table.get_mut(h)
            {
                *s = scheme;
            }
            Ok(0)
        },
    )?;

    linker.func_wrap(
        m,
        "[method]outgoing-request.set-authority",
        |mut c: Caller<'_, Host>, h: u32, opt: u32, p: u32, l: u32| -> Result<u32> {
            let auth = if opt == 0 {
                None
            } else {
                Some(String::from_utf8_lossy(&mem_read_vec(&c, p, l)?).into_owned())
            };
            if let Some(Resource::OutgoingRequest { authority, .. }) = c.data_mut().table.get_mut(h)
            {
                *authority = auth;
            }
            Ok(0)
        },
    )?;

    linker.func_wrap(
        m,
        "[method]outgoing-request.set-path-with-query",
        |mut c: Caller<'_, Host>, h: u32, opt: u32, p: u32, l: u32| -> Result<u32> {
            let pq = if opt == 0 {
                None
            } else {
                Some(String::from_utf8_lossy(&mem_read_vec(&c, p, l)?).into_owned())
            };
            if let Some(Resource::OutgoingRequest {
                path_with_query, ..
            }) = c.data_mut().table.get_mut(h)
            {
                *path_with_query = pq;
            }
            Ok(0)
        },
    )?;

    linker.func_wrap(
        m,
        "[method]outgoing-request.set-method",
        |mut c: Caller<'_, Host>, h: u32, disc: u32, p: u32, l: u32| -> Result<u32> {
            let method = match disc {
                0 => "GET".into(),
                1 => "HEAD".into(),
                2 => "POST".into(),
                3 => "PUT".into(),
                4 => "DELETE".into(),
                5 => "CONNECT".into(),
                6 => "OPTIONS".into(),
                7 => "TRACE".into(),
                8 => "PATCH".into(),
                _ => String::from_utf8_lossy(&mem_read_vec(&c, p, l)?).into_owned(),
            };
            if let Some(Resource::OutgoingRequest { method: m_ref, .. }) =
                c.data_mut().table.get_mut(h)
            {
                *m_ref = method;
            }
            Ok(0)
        },
    )?;

    linker.func_wrap(
        m,
        "[method]outgoing-request.body",
        |mut c: Caller<'_, Host>, h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 0)?;
            mem_write_u32(&mut c, ret + 4, h)
        },
    )?;

    linker.func_wrap(
        m,
        "[method]future-incoming-response.subscribe",
        |mut c: Caller<'_, Host>, h: u32| -> u32 {
            if let Some(Resource::FutureIncomingResponse(p)) = c.data().table.get(h) {
                let p = Arc::clone(p);
                c.data_mut().table.insert(Resource::PollableOutbound(p))
            } else {
                c.data_mut().table.insert(Resource::PollableReady)
            }
        },
    )?;

    linker.func_wrap(
        m,
        "[method]future-incoming-response.get",
        |mut c: Caller<'_, Host>, h: u32, ret: u32| -> Result<()> {
            let taken = if let Some(Resource::FutureIncomingResponse(p)) = c.data().table.get(h) {
                p.outcome.lock().ok().and_then(|mut g| g.take())
            } else {
                None
            };
            match taken {
                None => mem_write_u8(&mut c, ret, 0), // None (not ready)
                Some(Ok((status, headers, body))) => {
                    let resp_h = c.data_mut().table.insert(Resource::IncomingResponse {
                        status,
                        headers,
                        body,
                    });
                    // `error-code` has 8-byte alignment (u64 variants), so every wrapping
                    // `option` / `result` aligns its payload to an 8-byte boundary.
                    mem_write_u8(&mut c, ret, 1)?; // Some
                    mem_write_u8(&mut c, ret + 8, 0)?; // Ok (outer result)
                    mem_write_u8(&mut c, ret + 16, 0)?; // Ok (inner result)
                    mem_write_u32(&mut c, ret + 24, resp_h)
                }
                Some(Err(code)) => {
                    mem_write_u8(&mut c, ret, 1)?; // Some
                    mem_write_u8(&mut c, ret + 8, 0)?; // Ok (outer result)
                    mem_write_u8(&mut c, ret + 16, 1)?; // Err (inner result)
                    mem_write_u8(&mut c, ret + 24, code)
                }
            }
        },
    )?;

    linker.func_wrap(
        m,
        "[method]incoming-response.status",
        |c: Caller<'_, Host>, h: u32| -> u32 {
            match c.data().table.get(h) {
                Some(Resource::IncomingResponse { status, .. }) => u32::from(*status),
                _ => 500,
            }
        },
    )?;

    linker.func_wrap(
        m,
        "[method]incoming-response.headers",
        |mut c: Caller<'_, Host>, h: u32| -> u32 {
            let hdrs = match c.data().table.get(h) {
                Some(Resource::IncomingResponse { headers, .. }) => headers.clone(),
                _ => Vec::new(),
            };
            c.data_mut().table.insert(Resource::Fields(hdrs))
        },
    )?;

    linker.func_wrap(
        m,
        "[method]incoming-response.consume",
        |mut c: Caller<'_, Host>, h: u32, ret: u32| -> Result<()> {
            let body = match c.data_mut().table.get_mut(h) {
                Some(Resource::IncomingResponse { body, .. }) => std::mem::take(body),
                _ => {
                    mem_write_u8(&mut c, ret, 1)?;
                    return Ok(());
                }
            };
            let body_h = c.data_mut().table.insert(Resource::IncomingBody(body));
            mem_write_u8(&mut c, ret, 0)?;
            mem_write_u32(&mut c, ret + 4, body_h)
        },
    )?;

    linker.func_wrap(
        m,
        "[constructor]request-options",
        |mut c: Caller<'_, Host>| -> u32 { c.data_mut().table.insert(Resource::RequestOptions) },
    )?;

    // Imports that invoke `cabi_realloc` (must be async when `needs_async` is true).
    if needs_async {
        linker.func_wrap_async(
            m,
            "[method]incoming-request.method",
            |mut c: Caller<'_, Host>, (_h, ret): (u32, u32)| {
                Box::new(async move {
                    let method = c.data().req_method.clone();
                    write_method_async(&mut c, &method, ret).await
                })
            },
        )?;
        linker.func_wrap_async(
            m,
            "[method]incoming-request.path-with-query",
            |mut c: Caller<'_, Host>, (_h, ret): (u32, u32)| {
                Box::new(async move {
                    let target = c.data().req_target.clone();
                    let ptr = guest_alloc_async(&mut c, target.len() as u32, 1).await?;
                    mem_write(&mut c, ptr, &target)?;
                    mem_write_u8(&mut c, ret, 1)?;
                    mem_write_u32(&mut c, ret + 4, ptr)?;
                    mem_write_u32(&mut c, ret + 8, target.len() as u32)
                })
            },
        )?;
        linker.func_wrap_async(
            m,
            "[method]incoming-request.authority",
            |mut c: Caller<'_, Host>, (_h, ret): (u32, u32)| {
                Box::new(async move {
                    let host = c
                        .data_mut()
                        .ensure_req_headers()
                        .iter()
                        .find(|(k, _)| k == "host")
                        .map(|(_, v)| v.clone());
                    if let Some(h) = host {
                        let ptr = guest_alloc_async(&mut c, h.len() as u32, 1).await?;
                        mem_write(&mut c, ptr, &h)?;
                        mem_write_u8(&mut c, ret, 1)?;
                        mem_write_u32(&mut c, ret + 4, ptr)?;
                        mem_write_u32(&mut c, ret + 8, h.len() as u32)
                    } else {
                        mem_write_u8(&mut c, ret, 0)
                    }
                })
            },
        )?;
        linker.func_wrap_async(
            m,
            "[method]fields.entries",
            |mut c: Caller<'_, Host>, (h, ret): (u32, u32)| {
                Box::new(async move {
                    let pairs = if h == REQUEST_HEADERS {
                        c.data_mut().ensure_req_headers().clone()
                    } else if let Some(Resource::Fields(f)) = c.data().table.get(h) {
                        f.clone()
                    } else {
                        Vec::new()
                    };
                    write_field_entries_async(&mut c, &pairs, ret).await
                })
            },
        )?;
        linker.func_wrap_async(
            m,
            "[method]fields.get",
            |mut c: Caller<'_, Host>, (h, kp, kl, ret): (u32, u32, u32, u32)| {
                Box::new(async move {
                    let key = String::from_utf8_lossy(&mem_read_vec(&c, kp, kl)?).into_owned();
                    let vals: Vec<Vec<u8>> = if h == REQUEST_HEADERS {
                        c.data_mut()
                            .ensure_req_headers()
                            .iter()
                            .filter(|(k, _)| k.eq_ignore_ascii_case(&key))
                            .map(|(_, v)| v.clone())
                            .collect()
                    } else if let Some(Resource::Fields(f)) = c.data().table.get(h) {
                        f.iter()
                            .filter(|(k, _)| k.eq_ignore_ascii_case(&key))
                            .map(|(_, v)| v.clone())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    write_byte_list_async(&mut c, &vals, ret).await
                })
            },
        )?;
    } else {
        linker.func_wrap(
            m,
            "[method]incoming-request.method",
            |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
                let method = c.data().req_method.clone();
                write_method_sync(&mut c, &method, ret)
            },
        )?;
        linker.func_wrap(
            m,
            "[method]incoming-request.path-with-query",
            |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
                let target = c.data().req_target.clone();
                let ptr = guest_alloc_sync(&mut c, target.len() as u32, 1)?;
                mem_write(&mut c, ptr, &target)?;
                mem_write_u8(&mut c, ret, 1)?;
                mem_write_u32(&mut c, ret + 4, ptr)?;
                mem_write_u32(&mut c, ret + 8, target.len() as u32)
            },
        )?;
        linker.func_wrap(
            m,
            "[method]incoming-request.authority",
            |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
                let host = c
                    .data_mut()
                    .ensure_req_headers()
                    .iter()
                    .find(|(k, _)| k == "host")
                    .map(|(_, v)| v.clone());
                if let Some(h) = host {
                    let ptr = guest_alloc_sync(&mut c, h.len() as u32, 1)?;
                    mem_write(&mut c, ptr, &h)?;
                    mem_write_u8(&mut c, ret, 1)?;
                    mem_write_u32(&mut c, ret + 4, ptr)?;
                    mem_write_u32(&mut c, ret + 8, h.len() as u32)
                } else {
                    mem_write_u8(&mut c, ret, 0)
                }
            },
        )?;
        linker.func_wrap(
            m,
            "[method]fields.entries",
            |mut c: Caller<'_, Host>, h: u32, ret: u32| -> Result<()> {
                let pairs = if h == REQUEST_HEADERS {
                    c.data_mut().ensure_req_headers().clone()
                } else if let Some(Resource::Fields(f)) = c.data().table.get(h) {
                    f.clone()
                } else {
                    Vec::new()
                };
                write_field_entries_sync(&mut c, &pairs, ret)
            },
        )?;
        linker.func_wrap(
            m,
            "[method]fields.get",
            |mut c: Caller<'_, Host>, h: u32, kp: u32, kl: u32, ret: u32| -> Result<()> {
                let key = String::from_utf8_lossy(&mem_read_vec(&c, kp, kl)?).into_owned();
                let vals: Vec<Vec<u8>> = if h == REQUEST_HEADERS {
                    c.data_mut()
                        .ensure_req_headers()
                        .iter()
                        .filter(|(k, _)| k.eq_ignore_ascii_case(&key))
                        .map(|(_, v)| v.clone())
                        .collect()
                } else if let Some(Resource::Fields(f)) = c.data().table.get(h) {
                    f.iter()
                        .filter(|(k, _)| k.eq_ignore_ascii_case(&key))
                        .map(|(_, v)| v.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                write_byte_list_sync(&mut c, &vals, ret)
            },
        )?;
    }

    Ok(())
}

fn method_disc(method: &[u8]) -> Option<u8> {
    Some(match method {
        b"GET" => 0,
        b"HEAD" => 1,
        b"POST" => 2,
        b"PUT" => 3,
        b"DELETE" => 4,
        b"CONNECT" => 5,
        b"OPTIONS" => 6,
        b"TRACE" => 7,
        b"PATCH" => 8,
        _ => return None,
    })
}

fn write_method_sync(c: &mut Caller<'_, Host>, method: &[u8], ret: u32) -> Result<()> {
    if let Some(d) = method_disc(method) {
        mem_write_u8(c, ret, d)
    } else {
        let ptr = guest_alloc_sync(c, method.len() as u32, 1)?;
        mem_write(c, ptr, method)?;
        mem_write_u8(c, ret, 9)?;
        mem_write_u32(c, ret + 4, ptr)?;
        mem_write_u32(c, ret + 8, method.len() as u32)
    }
}

async fn write_method_async(c: &mut Caller<'_, Host>, method: &[u8], ret: u32) -> Result<()> {
    if let Some(d) = method_disc(method) {
        mem_write_u8(c, ret, d)
    } else {
        let ptr = guest_alloc_async(c, method.len() as u32, 1).await?;
        mem_write(c, ptr, method)?;
        mem_write_u8(c, ret, 9)?;
        mem_write_u32(c, ret + 4, ptr)?;
        mem_write_u32(c, ret + 8, method.len() as u32)
    }
}

fn write_field_entries_sync(c: &mut Caller<'_, Host>, pairs: &HeaderPairs, ret: u32) -> Result<()> {
    if pairs.is_empty() {
        mem_write_u32(c, ret, 0)?;
        return mem_write_u32(c, ret + 4, 0);
    }
    let list_ptr = guest_alloc_sync(c, (pairs.len() as u32) * 16, 4)?;
    for (i, (k, v)) in pairs.iter().enumerate() {
        let kp = guest_alloc_sync(c, k.len() as u32, 1)?;
        mem_write(c, kp, k.as_bytes())?;
        let vp = guest_alloc_sync(c, v.len() as u32, 1)?;
        mem_write(c, vp, v)?;
        let off = list_ptr + (i as u32) * 16;
        mem_write_u32(c, off, kp)?;
        mem_write_u32(c, off + 4, k.len() as u32)?;
        mem_write_u32(c, off + 8, vp)?;
        mem_write_u32(c, off + 12, v.len() as u32)?;
    }
    mem_write_u32(c, ret, list_ptr)?;
    mem_write_u32(c, ret + 4, pairs.len() as u32)
}

async fn write_field_entries_async(
    c: &mut Caller<'_, Host>,
    pairs: &HeaderPairs,
    ret: u32,
) -> Result<()> {
    if pairs.is_empty() {
        mem_write_u32(c, ret, 0)?;
        return mem_write_u32(c, ret + 4, 0);
    }
    let list_ptr = guest_alloc_async(c, (pairs.len() as u32) * 16, 4).await?;
    for (i, (k, v)) in pairs.iter().enumerate() {
        let kp = guest_alloc_async(c, k.len() as u32, 1).await?;
        mem_write(c, kp, k.as_bytes())?;
        let vp = guest_alloc_async(c, v.len() as u32, 1).await?;
        mem_write(c, vp, v)?;
        let off = list_ptr + (i as u32) * 16;
        mem_write_u32(c, off, kp)?;
        mem_write_u32(c, off + 4, k.len() as u32)?;
        mem_write_u32(c, off + 8, vp)?;
        mem_write_u32(c, off + 12, v.len() as u32)?;
    }
    mem_write_u32(c, ret, list_ptr)?;
    mem_write_u32(c, ret + 4, pairs.len() as u32)
}

fn write_byte_list_sync(c: &mut Caller<'_, Host>, vals: &[Vec<u8>], ret: u32) -> Result<()> {
    if vals.is_empty() {
        mem_write_u32(c, ret, 0)?;
        return mem_write_u32(c, ret + 4, 0);
    }
    let list_ptr = guest_alloc_sync(c, (vals.len() as u32) * 8, 4)?;
    for (i, v) in vals.iter().enumerate() {
        let vp = guest_alloc_sync(c, v.len() as u32, 1)?;
        mem_write(c, vp, v)?;
        let off = list_ptr + (i as u32) * 8;
        mem_write_u32(c, off, vp)?;
        mem_write_u32(c, off + 4, v.len() as u32)?;
    }
    mem_write_u32(c, ret, list_ptr)?;
    mem_write_u32(c, ret + 4, vals.len() as u32)
}

async fn write_byte_list_async(c: &mut Caller<'_, Host>, vals: &[Vec<u8>], ret: u32) -> Result<()> {
    if vals.is_empty() {
        mem_write_u32(c, ret, 0)?;
        return mem_write_u32(c, ret + 4, 0);
    }
    let list_ptr = guest_alloc_async(c, (vals.len() as u32) * 8, 4).await?;
    for (i, v) in vals.iter().enumerate() {
        let vp = guest_alloc_async(c, v.len() as u32, 1).await?;
        mem_write(c, vp, v)?;
        let off = list_ptr + (i as u32) * 8;
        mem_write_u32(c, off, vp)?;
        mem_write_u32(c, off + 4, v.len() as u32)?;
    }
    mem_write_u32(c, ret, list_ptr)?;
    mem_write_u32(c, ret + 4, vals.len() as u32)
}

fn register_http_outgoing(linker: &mut Linker<Host>, m: &str) -> Result<()> {
    linker.func_wrap(
        m,
        "handle",
        |mut c: Caller<'_, Host>,
         req_h: u32,
         _opt_some: u32,
         _opt_h: u32,
         ret: u32|
         -> Result<()> {
            // Components with non-empty `allowed_outbound_hosts` fall back to Spin's
            // FactorsExecutor; on the fast path no outbound hosts are permitted.
            // Return an already-resolved `future-incoming-response` containing
            // `ErrorCode::HttpRequestDenied` to match Spin's `OutboundHttpFactor` behavior.
            let _ = c.data_mut().table.remove(req_h);
            let pending = Arc::new(PendingOutbound {
                outcome: std::sync::Mutex::new(Some(Err(ERROR_HTTP_REQUEST_DENIED))),
                notify: tokio::sync::Notify::new(),
            });
            let fut_h = c
                .data_mut()
                .table
                .insert(Resource::FutureIncomingResponse(pending));
            mem_write_u8(&mut c, ret, 0)?;
            mem_write_u32(&mut c, ret + 8, fut_h)
        },
    )?;
    Ok(())
}

fn register_io_streams(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    linker.func_wrap(
        m,
        "[resource-drop]input-stream",
        |mut c: Caller<'_, Host>, h: u32| {
            if h >= TABLE_BASE {
                c.data_mut().table.remove(h);
            }
        },
    )?;
    linker.func_wrap(
        m,
        "[resource-drop]output-stream",
        |mut c: Caller<'_, Host>, h: u32| {
            if h >= TABLE_BASE {
                c.data_mut().table.remove(h);
            }
        },
    )?;
    linker.func_wrap(
        m,
        "[method]output-stream.check-write",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 0)?;
            mem_write_u64(&mut c, ret + 8, 65536)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]output-stream.write",
        |mut c: Caller<'_, Host>, h: u32, p: u32, l: u32, ret: u32| -> Result<()> {
            let bytes = mem_read_vec(&c, p, l)?;
            write_output_stream(&mut c, h, &bytes)?;
            mem_write_u8(&mut c, ret, 0)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]output-stream.blocking-write-and-flush",
        |mut c: Caller<'_, Host>, h: u32, p: u32, l: u32, ret: u32| -> Result<()> {
            let bytes = mem_read_vec(&c, p, l)?;
            write_output_stream(&mut c, h, &bytes)?;
            mem_write_u8(&mut c, ret, 0)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]output-stream.flush",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> { mem_write_u8(&mut c, ret, 0) },
    )?;
    linker.func_wrap(
        m,
        "[method]output-stream.blocking-flush",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> { mem_write_u8(&mut c, ret, 0) },
    )?;
    linker.func_wrap(
        m,
        "[method]output-stream.subscribe",
        |mut c: Caller<'_, Host>, _h: u32| -> u32 {
            c.data_mut().table.insert(Resource::PollableReady)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]input-stream.subscribe",
        |mut c: Caller<'_, Host>, _h: u32| -> u32 {
            c.data_mut().table.insert(Resource::PollableReady)
        },
    )?;

    if needs_async {
        for name in [
            "[method]input-stream.read",
            "[method]input-stream.blocking-read",
        ] {
            linker.func_wrap_async(
                m,
                name,
                |mut c: Caller<'_, Host>, (h, max_len, ret): (u32, u64, u32)| {
                    Box::new(async move {
                        let chunk = read_input_stream(&mut c, h, max_len as usize);
                        match chunk {
                            None => {
                                // Err(Closed)
                                mem_write_u8(&mut c, ret, 1)?;
                                mem_write_u8(&mut c, ret + 4, 1)
                            }
                            Some(bytes) => {
                                let ptr = guest_alloc_async(&mut c, bytes.len() as u32, 1).await?;
                                mem_write(&mut c, ptr, &bytes)?;
                                mem_write_u8(&mut c, ret, 0)?;
                                mem_write_u32(&mut c, ret + 4, ptr)?;
                                mem_write_u32(&mut c, ret + 8, bytes.len() as u32)
                            }
                        }
                    })
                },
            )?;
        }
    } else {
        for name in [
            "[method]input-stream.read",
            "[method]input-stream.blocking-read",
        ] {
            linker.func_wrap(
                m,
                name,
                |mut c: Caller<'_, Host>, h: u32, max_len: u64, ret: u32| -> Result<()> {
                    let chunk = read_input_stream(&mut c, h, max_len as usize);
                    match chunk {
                        None => {
                            mem_write_u8(&mut c, ret, 1)?;
                            mem_write_u8(&mut c, ret + 4, 1)
                        }
                        Some(bytes) => {
                            let ptr = guest_alloc_sync(&mut c, bytes.len() as u32, 1)?;
                            mem_write(&mut c, ptr, &bytes)?;
                            mem_write_u8(&mut c, ret, 0)?;
                            mem_write_u32(&mut c, ret + 4, ptr)?;
                            mem_write_u32(&mut c, ret + 8, bytes.len() as u32)
                        }
                    }
                },
            )?;
        }
    }
    Ok(())
}

fn write_output_stream(c: &mut Caller<'_, Host>, h: u32, bytes: &[u8]) -> Result<()> {
    let max = c.data().max_body_bytes;
    if h == RESPONSE_BODY_STREAM {
        append_within(&mut c.data_mut().resp_body, bytes, max)?;
    } else if h == STDERR {
        let _ = std::io::stderr().write_all(bytes);
    } else if h == STDOUT {
        let _ = std::io::stdout().write_all(bytes);
    } else if let Some(Resource::OutgoingRequest { body, .. }) = c.data_mut().table.get_mut(h) {
        append_within(body, bytes, max)?;
    }
    Ok(())
}

/// Appends `bytes` to a body held in host memory, failing the guest call once the body would
/// exceed `max` bytes.
fn append_within(body: &mut Vec<u8>, bytes: &[u8], max: usize) -> Result<()> {
    if body.len().saturating_add(bytes.len()) > max {
        return Err(wasmtime::format_err!(
            "body exceeds {max} bytes: the fast engine holds WASIp2 bodies in memory until the guest returns"
        ));
    }
    body.extend_from_slice(bytes);
    Ok(())
}

fn read_input_stream(c: &mut Caller<'_, Host>, h: u32, max_len: usize) -> Option<Vec<u8>> {
    let take_max = max_len.min(64 * 1024);
    if h == REQUEST_BODY_STREAM {
        let pos = c.data().req_body_pos;
        if pos >= c.data().req_body.len() {
            return None;
        }
        let end = (pos + take_max).min(c.data().req_body.len());
        let chunk = c.data().req_body[pos..end].to_vec();
        c.data_mut().req_body_pos = end;
        return Some(chunk);
    }
    if let Some(Resource::InputStream { data, pos }) = c.data_mut().table.get_mut(h) {
        if *pos >= data.len() {
            return None;
        }
        let end = (*pos + take_max).min(data.len());
        let chunk = data[*pos..end].to_vec();
        *pos = end;
        return Some(chunk);
    }
    None
}

fn register_io_poll(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    linker.func_wrap(
        m,
        "[resource-drop]pollable",
        |mut c: Caller<'_, Host>, h: u32| {
            if h >= TABLE_BASE {
                c.data_mut().table.remove(h);
            }
        },
    )?;
    linker.func_wrap(
        m,
        "[method]pollable.ready",
        |c: Caller<'_, Host>, h: u32| -> u32 {
            let ready = match c.data().table.get(h) {
                Some(Resource::PollableReady) | None => true,
                Some(Resource::PollableTimer(deadline)) => Instant::now() >= *deadline,
                Some(Resource::PollableOutbound(p)) => p.outcome.lock().is_ok_and(|g| g.is_some()),
                _ => true,
            };
            u32::from(ready)
        },
    )?;

    if needs_async {
        linker.func_wrap_async(
            m,
            "[method]pollable.block",
            |c: Caller<'_, Host>, (h,): (u32,)| {
                Box::new(async move {
                    let action = match c.data().table.get(h) {
                        Some(Resource::PollableTimer(d)) => Some(EitherWait::Timer(*d)),
                        Some(Resource::PollableOutbound(p)) => {
                            Some(EitherWait::Outbound(Arc::clone(p)))
                        }
                        _ => None,
                    };
                    match action {
                        Some(EitherWait::Timer(d)) => {
                            if let Some(dur) = d.checked_duration_since(Instant::now()) {
                                tokio::time::sleep(dur).await;
                            }
                        }
                        Some(EitherWait::Outbound(p)) => {
                            while p.outcome.lock().is_ok_and(|g| g.is_none()) {
                                p.notify.notified().await;
                            }
                        }
                        None => {}
                    }
                    Ok(())
                })
            },
        )?;
        linker.func_wrap_async(
            m,
            "poll",
            |mut c: Caller<'_, Host>, (ptr, len, ret): (u32, u32, u32)| {
                Box::new(async move {
                    let raw = mem_read_vec(&c, ptr, len.saturating_mul(4))?;
                    let handles: Vec<u32> = raw
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|ch| u32::from_le_bytes(*ch))
                        .collect();
                    let mut ready_indices: Vec<u32> = Vec::new();
                    let mut earliest_timer: Option<Instant> = None;
                    let mut first_outbound: Option<Arc<PendingOutbound>> = None;

                    for (i, &h) in handles.iter().enumerate() {
                        match c.data().table.get(h) {
                            Some(Resource::PollableReady) | None => ready_indices.push(i as u32),
                            Some(Resource::PollableTimer(d)) => {
                                if Instant::now() >= *d {
                                    ready_indices.push(i as u32);
                                } else {
                                    earliest_timer = Some(match earliest_timer {
                                        Some(e) => e.min(*d),
                                        None => *d,
                                    });
                                }
                            }
                            Some(Resource::PollableOutbound(p)) => {
                                if p.outcome.lock().is_ok_and(|g| g.is_some()) {
                                    ready_indices.push(i as u32);
                                } else if first_outbound.is_none() {
                                    first_outbound = Some(Arc::clone(p));
                                }
                            }
                            _ => ready_indices.push(i as u32),
                        }
                    }

                    if ready_indices.is_empty() {
                        if let Some(p) = first_outbound {
                            while p.outcome.lock().is_ok_and(|g| g.is_none()) {
                                if let Some(d) = earliest_timer {
                                    let dur = d.saturating_duration_since(Instant::now());
                                    if tokio::time::timeout(dur, p.notify.notified())
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                } else {
                                    p.notify.notified().await;
                                }
                            }
                        } else if let Some(d) = earliest_timer {
                            let dur = d.saturating_duration_since(Instant::now());
                            tokio::time::sleep(dur).await;
                        }
                        for (i, &h) in handles.iter().enumerate() {
                            let is_ready = match c.data().table.get(h) {
                                Some(Resource::PollableTimer(d)) => Instant::now() >= *d,
                                Some(Resource::PollableOutbound(p)) => {
                                    p.outcome.lock().is_ok_and(|g| g.is_some())
                                }
                                _ => true,
                            };
                            if is_ready {
                                ready_indices.push(i as u32);
                            }
                        }
                        if ready_indices.is_empty() && !handles.is_empty() {
                            ready_indices.push(0);
                        }
                    }

                    let out_ptr =
                        guest_alloc_async(&mut c, (ready_indices.len() as u32) * 4, 4).await?;
                    for (j, idx) in ready_indices.iter().enumerate() {
                        mem_write_u32(&mut c, out_ptr + (j as u32) * 4, *idx)?;
                    }
                    mem_write_u32(&mut c, ret, out_ptr)?;
                    mem_write_u32(&mut c, ret + 4, ready_indices.len() as u32)
                })
            },
        )?;
    } else {
        // The zero-fiber path never waits. It is only chosen for a module that has nothing
        // to wait for (see `CompiledComponent::compile`): it cannot create a timer and its
        // outbound requests are denied, so every pollable it can hold is ready.
        linker.func_wrap(
            m,
            "[method]pollable.block",
            |_c: Caller<'_, Host>, _h: u32| {},
        )?;
        linker.func_wrap(
            m,
            "poll",
            |mut c: Caller<'_, Host>, ptr: u32, len: u32, ret: u32| -> Result<()> {
                let count = (mem_read_vec(&c, ptr, len.saturating_mul(4))?.len() / 4) as u32;
                let out_ptr = guest_alloc_sync(&mut c, count * 4, 4)?;
                for i in 0..count {
                    mem_write_u32(&mut c, out_ptr + i * 4, i)?;
                }
                mem_write_u32(&mut c, ret, out_ptr)?;
                mem_write_u32(&mut c, ret + 4, count)
            },
        )?;
    }
    Ok(())
}

enum EitherWait {
    Timer(Instant),
    Outbound(Arc<PendingOutbound>),
}

fn register_io_error(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    linker.func_wrap(
        m,
        "[resource-drop]error",
        |mut c: Caller<'_, Host>, h: u32| {
            if h >= TABLE_BASE {
                c.data_mut().table.remove(h);
            }
        },
    )?;
    if needs_async {
        linker.func_wrap_async(
            m,
            "[method]error.to-debug-string",
            |mut c: Caller<'_, Host>, (_h, ret): (u32, u32)| {
                Box::new(async move {
                    let msg = "io error";
                    let ptr = guest_alloc_async(&mut c, msg.len() as u32, 1).await?;
                    mem_write(&mut c, ptr, msg.as_bytes())?;
                    mem_write_u32(&mut c, ret, ptr)?;
                    mem_write_u32(&mut c, ret + 4, msg.len() as u32)
                })
            },
        )?;
    } else {
        linker.func_wrap(
            m,
            "[method]error.to-debug-string",
            |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
                let msg = "io error";
                let ptr = guest_alloc_sync(&mut c, msg.len() as u32, 1)?;
                mem_write(&mut c, ptr, msg.as_bytes())?;
                mem_write_u32(&mut c, ret, ptr)?;
                mem_write_u32(&mut c, ret + 4, msg.len() as u32)
            },
        )?;
    }
    Ok(())
}

fn register_monotonic_clock(linker: &mut Linker<Host>, m: &str) -> Result<()> {
    linker.func_wrap(m, "now", |c: Caller<'_, Host>| -> u64 {
        c.data().start_instant.elapsed().as_nanos() as u64
    })?;
    linker.func_wrap(m, "resolution", || -> u64 { 1 })?;
    linker.func_wrap(
        m,
        "subscribe-duration",
        |mut c: Caller<'_, Host>, nanos: u64| -> u32 {
            let deadline = Instant::now() + Duration::from_nanos(nanos);
            c.data_mut().table.insert(Resource::PollableTimer(deadline))
        },
    )?;
    linker.func_wrap(
        m,
        "subscribe-instant",
        |mut c: Caller<'_, Host>, when_nanos: u64| -> u32 {
            let deadline = c.data().start_instant + Duration::from_nanos(when_nanos);
            c.data_mut().table.insert(Resource::PollableTimer(deadline))
        },
    )?;
    Ok(())
}

fn register_wall_clock(linker: &mut Linker<Host>, m: &str) -> Result<()> {
    linker.func_wrap(
        m,
        "now",
        |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
            let dur = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            mem_write_u64(&mut c, ret, dur.as_secs())?;
            mem_write_u32(&mut c, ret + 8, dur.subsec_nanos())
        },
    )?;
    linker.func_wrap(
        m,
        "resolution",
        |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
            mem_write_u64(&mut c, ret, 0)?;
            mem_write_u32(&mut c, ret + 8, 1)
        },
    )?;
    Ok(())
}

fn fill_guest_random(c: &mut Caller<'_, Host>, ptr: u32, len: usize) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    let mem = c
        .data()
        .memory
        .ok_or_else(|| wasmtime::format_err!("guest memory not initialized"))?;
    let start = ptr as usize;
    let end = start
        .checked_add(len)
        .ok_or_else(|| wasmtime::format_err!("random_get address overflow"))?;
    let (data, host) = mem.data_and_store_mut(c);
    let slice = data
        .get_mut(start..end)
        .ok_or_else(|| wasmtime::format_err!("random_get out of bounds"))?;
    host.rng
        .fill_bytes(slice)
        .map_err(|e| wasmtime::format_err!("worker rng failed: {e}"))
}

fn register_random(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    linker.func_wrap(
        m,
        "get-random-u64",
        |mut c: Caller<'_, Host>| -> Result<u64> {
            c.data_mut()
                .rng
                .next_u64()
                .map_err(|e| wasmtime::format_err!("worker rng failed: {e}"))
        },
    )?;
    if needs_async {
        linker.func_wrap_async(
            m,
            "get-random-bytes",
            |mut c: Caller<'_, Host>, (len, ret): (u64, u32)| {
                Box::new(async move {
                    let n = len.min(MAX_RANDOM_BYTES) as usize;
                    let ptr = guest_alloc_async(&mut c, n as u32, 1).await?;
                    fill_guest_random(&mut c, ptr, n)?;
                    mem_write_u32(&mut c, ret, ptr)?;
                    mem_write_u32(&mut c, ret + 4, n as u32)
                })
            },
        )?;
    } else {
        linker.func_wrap(
            m,
            "get-random-bytes",
            |mut c: Caller<'_, Host>, len: u64, ret: u32| -> Result<()> {
                let n = len.min(MAX_RANDOM_BYTES) as usize;
                let ptr = guest_alloc_sync(&mut c, n as u32, 1)?;
                fill_guest_random(&mut c, ptr, n)?;
                mem_write_u32(&mut c, ret, ptr)?;
                mem_write_u32(&mut c, ret + 4, n as u32)
            },
        )?;
    }
    Ok(())
}

fn register_insecure_random(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    linker.func_wrap(
        m,
        "get-insecure-random-u64",
        |mut c: Caller<'_, Host>| -> Result<u64> {
            c.data_mut()
                .rng
                .next_u64()
                .map_err(|e| wasmtime::format_err!("worker rng failed: {e}"))
        },
    )?;
    if needs_async {
        linker.func_wrap_async(
            m,
            "get-insecure-random-bytes",
            |mut c: Caller<'_, Host>, (len, ret): (u64, u32)| {
                Box::new(async move {
                    let n = len.min(MAX_RANDOM_BYTES) as usize;
                    let ptr = guest_alloc_async(&mut c, n as u32, 1).await?;
                    fill_guest_random(&mut c, ptr, n)?;
                    mem_write_u32(&mut c, ret, ptr)?;
                    mem_write_u32(&mut c, ret + 4, n as u32)
                })
            },
        )?;
    } else {
        linker.func_wrap(
            m,
            "get-insecure-random-bytes",
            |mut c: Caller<'_, Host>, len: u64, ret: u32| -> Result<()> {
                let n = len.min(MAX_RANDOM_BYTES) as usize;
                let ptr = guest_alloc_sync(&mut c, n as u32, 1)?;
                fill_guest_random(&mut c, ptr, n)?;
                mem_write_u32(&mut c, ret, ptr)?;
                mem_write_u32(&mut c, ret + 4, n as u32)
            },
        )?;
    }
    Ok(())
}

fn register_insecure_seed(linker: &mut Linker<Host>, m: &str) -> Result<()> {
    linker.func_wrap(
        m,
        "insecure-seed",
        |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
            let (lo, hi) = c
                .data_mut()
                .rng
                .next_u128_pair()
                .map_err(|e| wasmtime::format_err!("worker rng failed: {e}"))?;
            mem_write_u64(&mut c, ret, lo)?;
            mem_write_u64(&mut c, ret + 8, hi)
        },
    )?;
    Ok(())
}

fn register_cli_env(linker: &mut Linker<Host>, m: &str, needs_async: bool) -> Result<()> {
    linker.func_wrap(
        m,
        "get-arguments",
        |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
            mem_write_u32(&mut c, ret, 0)?;
            mem_write_u32(&mut c, ret + 4, 0)
        },
    )?;
    linker.func_wrap(
        m,
        "initial-cwd",
        |mut c: Caller<'_, Host>, ret: u32| -> Result<()> { mem_write_u8(&mut c, ret, 0) },
    )?;
    if needs_async {
        linker.func_wrap_async(
            m,
            "get-environment",
            |mut c: Caller<'_, Host>, (ret,): (u32,)| {
                Box::new(async move {
                    let env = c.data().env.clone();
                    if env.is_empty() {
                        mem_write_u32(&mut c, ret, 0)?;
                        return mem_write_u32(&mut c, ret + 4, 0);
                    }
                    let list_ptr = guest_alloc_async(&mut c, (env.len() as u32) * 16, 4).await?;
                    for (i, (k, v)) in env.iter().enumerate() {
                        let kp = guest_alloc_async(&mut c, k.len() as u32, 1).await?;
                        mem_write(&mut c, kp, k.as_bytes())?;
                        let vp = guest_alloc_async(&mut c, v.len() as u32, 1).await?;
                        mem_write(&mut c, vp, v.as_bytes())?;
                        let off = list_ptr + (i as u32) * 16;
                        mem_write_u32(&mut c, off, kp)?;
                        mem_write_u32(&mut c, off + 4, k.len() as u32)?;
                        mem_write_u32(&mut c, off + 8, vp)?;
                        mem_write_u32(&mut c, off + 12, v.len() as u32)?;
                    }
                    mem_write_u32(&mut c, ret, list_ptr)?;
                    mem_write_u32(&mut c, ret + 4, env.len() as u32)
                })
            },
        )?;
    } else {
        linker.func_wrap(
            m,
            "get-environment",
            |mut c: Caller<'_, Host>, ret: u32| -> Result<()> {
                let env = c.data().env.clone();
                if env.is_empty() {
                    mem_write_u32(&mut c, ret, 0)?;
                    return mem_write_u32(&mut c, ret + 4, 0);
                }
                let list_ptr = guest_alloc_sync(&mut c, (env.len() as u32) * 16, 4)?;
                for (i, (k, v)) in env.iter().enumerate() {
                    let kp = guest_alloc_sync(&mut c, k.len() as u32, 1)?;
                    mem_write(&mut c, kp, k.as_bytes())?;
                    let vp = guest_alloc_sync(&mut c, v.len() as u32, 1)?;
                    mem_write(&mut c, vp, v.as_bytes())?;
                    let off = list_ptr + (i as u32) * 16;
                    mem_write_u32(&mut c, off, kp)?;
                    mem_write_u32(&mut c, off + 4, k.len() as u32)?;
                    mem_write_u32(&mut c, off + 8, vp)?;
                    mem_write_u32(&mut c, off + 12, v.len() as u32)?;
                }
                mem_write_u32(&mut c, ret, list_ptr)?;
                mem_write_u32(&mut c, ret + 4, env.len() as u32)
            },
        )?;
    }
    Ok(())
}

fn register_cli_exit(linker: &mut Linker<Host>, m: &str) -> Result<()> {
    linker.func_wrap(m, "exit", |code: u32| -> Result<()> {
        wasmtime::bail!("guest exited with status {code}")
    })?;
    linker.func_wrap(m, "exit-with-code", |code: u32| -> Result<()> {
        wasmtime::bail!("guest exited with code {code}")
    })?;
    Ok(())
}

fn register_fs_types(linker: &mut Linker<Host>, m: &str) -> Result<()> {
    // Error code 4 = bad-descriptor / 28 = no-entry
    const ERR_NO_ENTRY: u8 = 28;
    linker.func_wrap(m, "[resource-drop]descriptor", |_: u32| {})?;
    linker.func_wrap(m, "[resource-drop]directory-entry-stream", |_: u32| {})?;
    linker.func_wrap(
        m,
        "filesystem-error-code",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> { mem_write_u8(&mut c, ret, 0) },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.read-via-stream",
        |mut c: Caller<'_, Host>, _h: u32, _off: u64, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 4, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.write-via-stream",
        |mut c: Caller<'_, Host>, _h: u32, _off: u64, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 4, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.append-via-stream",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 4, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.get-flags",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 1, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.stat",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 8, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.stat-at",
        |mut c: Caller<'_, Host>, _h: u32, _pf: u32, _pp: u32, _pl: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 8, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.open-at",
        |mut c: Caller<'_, Host>,
         _h: u32,
         _pf: u32,
         _pp: u32,
         _pl: u32,
         _of: u32,
         _df: u32,
         ret: u32|
         -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 4, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.metadata-hash",
        |mut c: Caller<'_, Host>, _h: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 8, ERR_NO_ENTRY)
        },
    )?;
    linker.func_wrap(
        m,
        "[method]descriptor.metadata-hash-at",
        |mut c: Caller<'_, Host>, _h: u32, _pf: u32, _pp: u32, _pl: u32, ret: u32| -> Result<()> {
            mem_write_u8(&mut c, ret, 1)?;
            mem_write_u8(&mut c, ret + 8, ERR_NO_ENTRY)
        },
    )?;
    Ok(())
}

fn register_wasip1(linker: &mut Linker<Host>) -> Result<()> {
    let m = "wasi_snapshot_preview1";
    linker.func_wrap(
        m,
        "environ_sizes_get",
        |mut c: Caller<'_, Host>, count_p: u32, size_p: u32| -> Result<u32> {
            let count = c.data().env.len() as u32;
            let size: u32 = c
                .data()
                .env
                .iter()
                .map(|(k, v)| (k.len() + 1 + v.len() + 1) as u32)
                .sum();
            mem_write_u32(&mut c, count_p, count)?;
            mem_write_u32(&mut c, size_p, size)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(
        m,
        "environ_get",
        |mut c: Caller<'_, Host>, mut ptrs: u32, mut buf: u32| -> Result<u32> {
            let env = c.data().env.clone();
            for (k, v) in env {
                mem_write_u32(&mut c, ptrs, buf)?;
                ptrs += 4;
                let entry = format!("{k}={v}\0");
                mem_write(&mut c, buf, entry.as_bytes())?;
                buf += entry.len() as u32;
            }
            Ok(0)
        },
    )?;
    linker.func_wrap(
        m,
        "args_sizes_get",
        |mut c: Caller<'_, Host>, count_p: u32, size_p: u32| -> Result<u32> {
            mem_write_u32(&mut c, count_p, 0)?;
            mem_write_u32(&mut c, size_p, 0)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(m, "args_get", |_: u32, _: u32| -> u32 { 0 })?;
    linker.func_wrap(
        m,
        "clock_time_get",
        |mut c: Caller<'_, Host>, id: u32, _prec: u64, out: u32| -> Result<u32> {
            let ns = if id == 0 {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64
            } else {
                c.data().start_instant.elapsed().as_nanos() as u64
            };
            mem_write_u64(&mut c, out, ns)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(
        m,
        "random_get",
        |mut c: Caller<'_, Host>, ptr: u32, len: u32| -> Result<u32> {
            fill_guest_random(&mut c, ptr, len as usize)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(
        m,
        "fd_write",
        |mut c: Caller<'_, Host>,
         fd: u32,
         iovs: u32,
         iovs_len: u32,
         nwritten: u32|
         -> Result<u32> {
            let mut total = 0u32;
            for i in 0..iovs_len {
                let p = u32::from_le_bytes(mem_read_vec(&c, iovs + i * 8, 4)?.try_into().unwrap());
                let l =
                    u32::from_le_bytes(mem_read_vec(&c, iovs + i * 8 + 4, 4)?.try_into().unwrap());
                let bytes = mem_read_vec(&c, p, l)?;
                if fd == 1 {
                    let _ = std::io::stdout().write_all(&bytes);
                } else if fd == 2 {
                    let _ = std::io::stderr().write_all(&bytes);
                }
                total = total.saturating_add(l);
            }
            mem_write_u32(&mut c, nwritten, total)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(m, "fd_close", |_: u32| -> u32 { 0 })?;
    linker.func_wrap(m, "fd_prestat_get", |_: u32, _: u32| -> u32 {
        8 /* EBADF */
    })?;
    linker.func_wrap(m, "fd_fdstat_get", |_: u32, _: u32| -> u32 {
        8 /* EBADF */
    })?;
    linker.func_wrap(m, "sched_yield", || -> u32 { 0 })?;
    linker.func_wrap(m, "proc_exit", |code: u32| -> Result<()> {
        wasmtime::bail!("guest proc_exit({code})")
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_cannot_grow_past_its_limit() {
        let mut body = Vec::new();
        append_within(&mut body, b"12345", 8).unwrap();
        append_within(&mut body, b"678", 8).unwrap();
        assert!(append_within(&mut body, b"9", 8).is_err());
        assert_eq!(body, b"12345678");
    }
}
