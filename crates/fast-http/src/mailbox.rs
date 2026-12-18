//! Zero-host-call Mailbox ABIs for both `leptos_wasi` (`lean:mailbox` v1/v2)
//! and `laravel-wasi` (`laravel_mailbox_ptr` / `laravel_mailbox_handle`).

use std::io::Write;
use wasmtime::{Instance, Memory, Result, Store, TypedFunc};

use crate::imports::{Host, addr, reason};

// ---------------------------------------------------------------------------
// 1. leptos_wasi `lean:mailbox` (v1 & v2)
// ---------------------------------------------------------------------------

const LEAN_VERSION_V1: u32 = 1;
const LEAN_VERSION_V2: u32 = 2;
const LEAN_STATE: u32 = 4;
const LEAN_METHOD: u32 = 8;
const LEAN_TARGET_LEN: u32 = 12;
const LEAN_TARGET_CAPACITY: u32 = 16;
const LEAN_STATUS: u32 = 20;
const LEAN_HEADERS: u32 = 24;
const LEAN_BODY: u32 = 32;
const LEAN_TARGET_V1: u32 = 40;
const LEAN_REQ_FLAGS: u32 = 40;
const LEAN_REQ_HEADERS_LEN: u32 = 44;
const LEAN_REQ_HEADERS_CAPACITY: u32 = 48;
const LEAN_REQ_BODY_LEN: u32 = 52;
const LEAN_REQ_BODY_CAPACITY: u32 = 56;
const LEAN_TARGET_V2: u32 = 60;
const LEAN_REQUEST: u32 = 1;
const LEAN_REPLY: u32 = 2;
const LEAN_FLAG_HEADERS: u32 = 1;
const LEAN_FLAG_BODY: u32 = 2;

/// Which parts of a request fit into `lean:mailbox`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placed {
    pub direct: bool,
    pub headers: bool,
    pub body: bool,
}

/// Guest `lean:mailbox` descriptor (v1 or v2).
#[derive(Clone, Copy, Debug)]
pub struct LeanMailbox {
    at: u32,
    version: u32,
    target_offset: u32,
    target_capacity: u32,
    req_headers_offset: u32,
    req_headers_capacity: u32,
    req_body_offset: u32,
    req_body_capacity: u32,
}

impl LeanMailbox {
    /// Looks up the `lean:mailbox` export asynchronously (when engine has async imports).
    pub async fn find_async(
        instance: &Instance,
        store: &mut Store<Host>,
        memory: Memory,
    ) -> Result<Option<Self>> {
        let Ok(export) = instance.get_typed_func::<(), u32>(&mut *store, "lean:mailbox") else {
            return Ok(None);
        };
        let at = export.call_async(&mut *store, ()).await?;
        let data = memory.data(&*store);
        Ok(Self::from_memory(data, at))
    }

    /// Looks up the `lean:mailbox` export synchronously.
    pub fn find_sync(
        instance: &Instance,
        store: &mut Store<Host>,
        memory: Memory,
    ) -> Result<Option<Self>> {
        let Ok(export) = instance.get_typed_func::<(), u32>(&mut *store, "lean:mailbox") else {
            return Ok(None);
        };
        let at = export.call(&mut *store, ())?;
        let data = memory.data(&*store);
        Ok(Self::from_memory(data, at))
    }

    fn from_memory(data: &[u8], at: u32) -> Option<Self> {
        let version = read_u32(data, at, 0)?;
        let target_capacity = read_u32(data, at, LEAN_TARGET_CAPACITY)?;
        match version {
            LEAN_VERSION_V1 => Some(Self {
                at,
                version,
                target_offset: LEAN_TARGET_V1,
                target_capacity,
                req_headers_offset: 0,
                req_headers_capacity: 0,
                req_body_offset: 0,
                req_body_capacity: 0,
            }),
            LEAN_VERSION_V2 => {
                let req_headers_capacity = read_u32(data, at, LEAN_REQ_HEADERS_CAPACITY)?;
                let req_body_capacity = read_u32(data, at, LEAN_REQ_BODY_CAPACITY)?;
                let req_headers_offset = LEAN_TARGET_V2.checked_add(target_capacity)?;
                let req_body_offset = req_headers_offset.checked_add(req_headers_capacity)?;
                Some(Self {
                    at,
                    version,
                    target_offset: LEAN_TARGET_V2,
                    target_capacity,
                    req_headers_offset,
                    req_headers_capacity,
                    req_body_offset,
                    req_body_capacity,
                })
            }
            _ => None,
        }
    }

    /// Writes request metadata/headers/body directly into guest linear memory.
    pub fn put_request(
        self,
        data: &mut [u8],
        method: &[u8],
        target: &[u8],
        headers: &[u8],
        body: Option<&[u8]>,
    ) -> Placed {
        let (Some(code), Ok(len)) = (lean_method_code(method), u32::try_from(target.len())) else {
            return Placed::default();
        };
        if len > self.target_capacity {
            return Placed::default();
        }
        let Some(target_at) = self.at.checked_add(self.target_offset) else {
            return Placed::default();
        };
        let Some(bytes) = range_mut(data, target_at, len) else {
            return Placed::default();
        };
        bytes.copy_from_slice(target);

        let mut placed = Placed {
            direct: true,
            headers: false,
            body: false,
        };
        if self.version >= LEAN_VERSION_V2 {
            let mut flags = 0_u32;
            if let Ok(hlen) = u32::try_from(headers.len())
                && hlen <= self.req_headers_capacity
                && let Some(at) = self.at.checked_add(self.req_headers_offset)
                && let Some(dst) = range_mut(data, at, hlen)
            {
                dst.copy_from_slice(headers);
                if write_u32(data, self.at, LEAN_REQ_HEADERS_LEN, hlen) {
                    flags |= LEAN_FLAG_HEADERS;
                    placed.headers = true;
                }
            }
            if !placed.headers {
                let _ = write_u32(data, self.at, LEAN_REQ_HEADERS_LEN, 0);
            }

            if let Some(body) = body
                && let Ok(blen) = u32::try_from(body.len())
                && blen <= self.req_body_capacity
                && let Some(at) = self.at.checked_add(self.req_body_offset)
                && let Some(dst) = range_mut(data, at, blen)
            {
                dst.copy_from_slice(body);
                if write_u32(data, self.at, LEAN_REQ_BODY_LEN, blen) {
                    flags |= LEAN_FLAG_BODY;
                    placed.body = true;
                }
            }
            if !placed.body {
                let _ = write_u32(data, self.at, LEAN_REQ_BODY_LEN, 0);
            }

            if !write_u32(data, self.at, LEAN_REQ_FLAGS, flags) {
                return Placed::default();
            }
        }

        if write_u32(data, self.at, LEAN_METHOD, code)
            && write_u32(data, self.at, LEAN_TARGET_LEN, len)
            && write_u32(data, self.at, LEAN_STATE, LEAN_REQUEST)
        {
            placed
        } else {
            Placed::default()
        }
    }

    /// Writes a ready reply straight from guest memory into the connection wire buffer `out`.
    pub fn write_reply(self, data: &mut [u8], method: &[u8], out: &mut Vec<u8>) -> Result<bool> {
        if read_u32(data, self.at, LEAN_STATE) != Some(LEAN_REPLY) {
            return Ok(false);
        }
        write_u32(data, self.at, LEAN_STATE, 0);
        let field = |offset| {
            read_u32(data, self.at, offset)
                .ok_or_else(|| wasmtime::format_err!("mailbox out of bounds"))
        };
        let status = u16::try_from(field(LEAN_STATUS)?)
            .ok()
            .filter(|s| (100..=999).contains(s))
            .ok_or_else(|| wasmtime::format_err!("invalid status"))?;
        let (headers_at, headers_len) = (field(LEAN_HEADERS)?, field(LEAN_HEADERS + 4)?);
        let (body_at, body_len) = (field(LEAN_BODY)?, field(LEAN_BODY + 4)?);
        let oob = || wasmtime::format_err!("guest pointer out of bounds");
        let headers = get_slice(data, headers_at, headers_len).ok_or_else(oob)?;
        let body = get_slice(data, body_at, body_len).ok_or_else(oob)?;

        out.clear();
        out.reserve(64 + headers.len() + body.len());
        push_status_line(out, status);
        let declared = match append_headers(headers, out) {
            Ok(d) => d,
            Err(e) => {
                out.clear();
                return Err(e);
            }
        };
        if method == b"HEAD" {
            if let Some(length) = declared {
                out.extend_from_slice(b"content-length: ");
                push_u64_decimal(out, length);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"\r\n");
        } else {
            out.extend_from_slice(b"content-length: ");
            push_u64_decimal(out, body.len() as u64);
            out.extend_from_slice(b"\r\n\r\n");
            out.extend_from_slice(body);
        }
        Ok(true)
    }
}

#[inline]
pub(crate) fn push_u64_decimal(out: &mut Vec<u8>, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = 20;
    if n == 0 {
        out.push(b'0');
        return;
    }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
pub(crate) fn push_status_line(out: &mut Vec<u8>, status: u16) {
    match status {
        200 => out.extend_from_slice(b"HTTP/1.1 200 OK\r\n"),
        204 => out.extend_from_slice(b"HTTP/1.1 204 No Content\r\n"),
        302 => out.extend_from_slice(b"HTTP/1.1 302 Found\r\n"),
        304 => out.extend_from_slice(b"HTTP/1.1 304 Not Modified\r\n"),
        400 => out.extend_from_slice(b"HTTP/1.1 400 Bad Request\r\n"),
        404 => out.extend_from_slice(b"HTTP/1.1 404 Not Found\r\n"),
        500 => out.extend_from_slice(b"HTTP/1.1 500 Internal Server Error\r\n"),
        _ => {
            out.extend_from_slice(b"HTTP/1.1 ");
            push_u64_decimal(out, u64::from(status));
            out.push(b' ');
            out.extend_from_slice(reason(status).as_bytes());
            out.extend_from_slice(b"\r\n");
        }
    }
}

// ---------------------------------------------------------------------------
// 2. laravel-wasi `laravel_mailbox_ptr` / `laravel_mailbox_handle`
// ---------------------------------------------------------------------------

const LARAVEL_OFF_METHOD: u32 = 4;
const LARAVEL_OFF_TARGET_LEN: u32 = 8;
const LARAVEL_OFF_TARGET_CAP: u32 = 12;
const LARAVEL_OFF_REQ_HEADERS_LEN: u32 = 16;
const LARAVEL_OFF_REQ_HEADERS_CAP: u32 = 20;
const LARAVEL_OFF_REQ_BODY_LEN: u32 = 24;
const LARAVEL_OFF_REQ_BODY_CAP: u32 = 28;
const LARAVEL_OFF_RESP_STATUS: u32 = 32;
const LARAVEL_OFF_RESP_HEADERS_PTR: u32 = 36;
const LARAVEL_OFF_RESP_HEADERS_LEN: u32 = 40;
const LARAVEL_OFF_RESP_BODY_PTR: u32 = 44;
const LARAVEL_OFF_RESP_BODY_LEN: u32 = 48;
const LARAVEL_OFF_FLAGS: u32 = 52;
const LARAVEL_OFF_DATA: u32 = 64;
const LARAVEL_REQ_FLAG_TLS: u32 = 1 << 31;

/// Guest `laravel_mailbox` descriptor.
#[derive(Clone)]
pub struct LaravelMailbox {
    pub at: u32,
    pub target_cap: u32,
    pub headers_cap: u32,
    pub body_cap: u32,
    pub handle: TypedFunc<(), u32>,
}

impl LaravelMailbox {
    /// Initializes a `LaravelMailbox` from a freshly instantiated core module.
    pub fn find_sync(instance: &Instance, store: &mut Store<Host>, memory: Memory) -> Result<Self> {
        if let Ok(init) = instance.get_typed_func::<(), ()>(&mut *store, "_initialize") {
            init.call(&mut *store, ())?;
        }
        let ptr_fn = instance.get_typed_func::<(), u32>(&mut *store, "laravel_mailbox_ptr")?;
        let handle = instance.get_typed_func::<(), u32>(&mut *store, "laravel_mailbox_handle")?;
        let at = ptr_fn.call(&mut *store, ())?;
        let data = memory.data(&*store);
        let target_cap = read_u32(data, at, LARAVEL_OFF_TARGET_CAP)
            .ok_or_else(|| wasmtime::format_err!("laravel mailbox header out of bounds"))?;
        let headers_cap = read_u32(data, at, LARAVEL_OFF_REQ_HEADERS_CAP)
            .ok_or_else(|| wasmtime::format_err!("laravel mailbox header out of bounds"))?;
        let body_cap = read_u32(data, at, LARAVEL_OFF_REQ_BODY_CAP)
            .ok_or_else(|| wasmtime::format_err!("laravel mailbox header out of bounds"))?;
        Ok(Self {
            at,
            target_cap,
            headers_cap,
            body_cap,
            handle,
        })
    }

    /// Executes a request through `laravel_mailbox` and writes the HTTP/1.1 response directly to `out`.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch(
        &self,
        store: &mut Store<Host>,
        memory: Memory,
        method: &[u8],
        target: &[u8],
        headers: &[u8],
        body: &[u8],
        is_tls: bool,
        out: &mut Vec<u8>,
    ) -> Result<u16> {
        let method_code = laravel_method_code(method);
        let tlen = u32::try_from(target.len()).unwrap_or(u32::MAX);
        let hlen = u32::try_from(headers.len()).unwrap_or(u32::MAX);
        let blen = u32::try_from(body.len()).unwrap_or(u32::MAX);

        if tlen > self.target_cap {
            write_simple_error(out, 414, b"URI Too Long");
            return Ok(414);
        }
        if hlen > self.headers_cap {
            write_simple_error(out, 431, b"Request Header Fields Too Large");
            return Ok(431);
        }
        if blen > self.body_cap {
            write_simple_error(out, 413, b"Payload Too Large");
            return Ok(413);
        }

        {
            let data = memory.data_mut(&mut *store);
            // The capacities come from guest memory: don't let the offsets wrap.
            let target_off = self.at.checked_add(LARAVEL_OFF_DATA);
            let headers_off = target_off.and_then(|off| off.checked_add(self.target_cap));
            let body_off = headers_off.and_then(|off| off.checked_add(self.headers_cap));
            let (Some(target_off), Some(headers_off), Some(body_off)) =
                (target_off, headers_off, body_off)
            else {
                return Err(wasmtime::format_err!("laravel mailbox offsets overflow"));
            };

            range_mut(data, target_off, tlen)
                .ok_or_else(|| wasmtime::format_err!("laravel target out of bounds"))?
                .copy_from_slice(target);
            range_mut(data, headers_off, hlen)
                .ok_or_else(|| wasmtime::format_err!("laravel headers out of bounds"))?
                .copy_from_slice(headers);
            range_mut(data, body_off, blen)
                .ok_or_else(|| wasmtime::format_err!("laravel body out of bounds"))?
                .copy_from_slice(body);

            let method_word = if is_tls {
                method_code | LARAVEL_REQ_FLAG_TLS
            } else {
                method_code
            };
            write_u32(data, self.at, LARAVEL_OFF_METHOD, method_word);
            write_u32(data, self.at, LARAVEL_OFF_TARGET_LEN, tlen);
            write_u32(data, self.at, LARAVEL_OFF_REQ_HEADERS_LEN, hlen);
            write_u32(data, self.at, LARAVEL_OFF_REQ_BODY_LEN, blen);
            write_u32(data, self.at, LARAVEL_OFF_FLAGS, 0);
        }

        let _rc = self.handle.call(&mut *store, ())?;

        let data = memory.data(&*store);
        let status = read_u32(data, self.at, LARAVEL_OFF_RESP_STATUS)
            .and_then(|v| u16::try_from(v).ok())
            .filter(|s| (100..=999).contains(s))
            .ok_or_else(|| wasmtime::format_err!("invalid laravel mailbox status"))?;
        let h_ptr = read_u32(data, self.at, LARAVEL_OFF_RESP_HEADERS_PTR).unwrap_or(0);
        let h_len = read_u32(data, self.at, LARAVEL_OFF_RESP_HEADERS_LEN).unwrap_or(0);
        let b_ptr = read_u32(data, self.at, LARAVEL_OFF_RESP_BODY_PTR).unwrap_or(0);
        let b_len = read_u32(data, self.at, LARAVEL_OFF_RESP_BODY_LEN).unwrap_or(0);

        let resp_headers = get_slice(data, h_ptr, h_len)
            .ok_or_else(|| wasmtime::format_err!("laravel resp headers out of bounds"))?;
        let resp_body = get_slice(data, b_ptr, b_len)
            .ok_or_else(|| wasmtime::format_err!("laravel resp body out of bounds"))?;

        out.clear();
        out.reserve(64 + resp_headers.len() + resp_body.len());
        push_status_line(out, status);
        let declared = append_headers(resp_headers, out)?;
        if method == b"HEAD" {
            if let Some(length) = declared {
                out.extend_from_slice(b"content-length: ");
                push_u64_decimal(out, length);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"\r\n");
        } else {
            out.extend_from_slice(b"content-length: ");
            push_u64_decimal(out, resp_body.len() as u64);
            out.extend_from_slice(b"\r\n\r\n");
            out.extend_from_slice(resp_body);
        }
        Ok(status)
    }
}

fn lean_method_code(method: &[u8]) -> Option<u32> {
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

fn laravel_method_code(method: &[u8]) -> u32 {
    match method {
        b"GET" => 0,
        b"HEAD" => 1,
        b"POST" => 2,
        b"PUT" => 3,
        b"DELETE" => 4,
        b"PATCH" => 5,
        b"OPTIONS" => 6,
        _ => 0,
    }
}

fn get_slice(data: &[u8], at: u32, len: u32) -> Option<&[u8]> {
    let start = addr(at);
    data.get(start..start.checked_add(addr(len))?)
}

fn range_mut(data: &mut [u8], at: u32, len: u32) -> Option<&mut [u8]> {
    let start = addr(at);
    data.get_mut(start..start.checked_add(addr(len))?)
}

fn read_u32(data: &[u8], at: u32, offset: u32) -> Option<u32> {
    let bytes = get_slice(data, at.checked_add(offset)?, 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn write_u32(data: &mut [u8], at: u32, offset: u32, value: u32) -> bool {
    at.checked_add(offset)
        .and_then(|at| range_mut(data, at, 4))
        .map(|bytes| bytes.copy_from_slice(&value.to_le_bytes()))
        .is_some()
}

pub fn write_simple_error(out: &mut Vec<u8>, status: u16, msg: &[u8]) {
    out.clear();
    let _ = write!(
        out,
        "HTTP/1.1 {status} {}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n",
        reason(status),
        msg.len()
    );
    out.extend_from_slice(msg);
}

/// Validates `name: value\r\n` lines and copies them to `out`, stripping framing headers.
#[inline]
pub fn append_headers(block: &[u8], out: &mut Vec<u8>) -> Result<Option<u64>> {
    let mut declared = None;
    let mut rest = block;
    while !rest.is_empty() {
        let lf = memchr::memchr(b'\n', rest)
            .ok_or_else(|| wasmtime::format_err!("unterminated header"))?;
        if lf == 0 || rest[lf - 1] != b'\r' {
            return Err(wasmtime::format_err!("unterminated header"));
        }
        let end = lf - 1;
        let line = &rest[..end];
        let full_line = &rest[..lf + 1];
        rest = &rest[lf + 1..];
        let colon = memchr::memchr(b':', line)
            .ok_or_else(|| wasmtime::format_err!("header without a name"))?;
        let (name, value) = (&line[..colon], line[colon + 1..].trim_ascii_start());
        if name.is_empty() || !name.iter().all(|byte| is_token(*byte)) {
            return Err(wasmtime::format_err!("invalid header name"));
        }
        if memchr::memchr3(b'\r', b'\n', b'\0', value).is_some() {
            return Err(wasmtime::format_err!("invalid header value"));
        }
        let first = name[0] | 0x20;
        if first == b'c' && name.eq_ignore_ascii_case(b"content-length") {
            declared = std::str::from_utf8(value)
                .ok()
                .and_then(|v| v.trim().parse().ok());
            continue;
        }
        if first == b't' && name.eq_ignore_ascii_case(b"transfer-encoding") {
            continue;
        }
        if line.get(colon + 1) == Some(&b' ') {
            out.extend_from_slice(full_line);
        } else {
            out.extend_from_slice(name);
            out.extend_from_slice(b": ");
            out.extend_from_slice(value);
            out.extend_from_slice(b"\r\n");
        }
    }
    Ok(declared)
}

const TOKEN_TABLE: [bool; 256] = {
    let mut t = [false; 256];
    let mut b = 0usize;
    while b < 256 {
        let c = b as u8;
        t[b] = c.is_ascii_alphanumeric()
            || matches!(
                c,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        b += 1;
    }
    t
};

#[inline]
pub(crate) fn is_token(byte: u8) -> bool {
    TOKEN_TABLE[byte as usize]
}
