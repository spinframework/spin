//! Core-module extraction from WASIp2 components, eligibility checking, and AOT `.cwasm` caching.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Detected execution ABI for a core module running on `spin-fast-http`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastAbi {
    /// `leptos_wasi` zero-host-call `lean:mailbox` (v1 or v2) over `wasi:http/incoming-handler`.
    LeanMailbox {
        /// Exact exported `wasi:http/incoming-handler@0.2.*#handle` name.
        handle_export: String,
    },
    /// `laravel-wasi` zero-host-call `laravel_mailbox_ptr` + `laravel_mailbox_handle`.
    LaravelMailbox,
    /// Standard WASIp2 `wasi:http/incoming-handler@0.2.*#handle` without a mailbox export.
    DirectWasiHttp {
        /// Exact exported `wasi:http/incoming-handler@0.2.*#handle` name.
        handle_export: String,
    },
}

/// Analyzed core module ready for compilation into the fast engine.
#[derive(Debug, Clone)]
pub struct AnalyzedModule {
    /// Raw core Wasm module bytes (unbundled from component if needed).
    pub core_bytes: Vec<u8>,
    /// Detected ABI.
    pub abi: FastAbi,
    /// All distinct module import names needed by this core module.
    pub import_modules: BTreeSet<String>,
    /// Whether the module imports `wasi:io/poll` or `wasi:http/outgoing-handler`
    /// (requiring async Wasmtime calls for blocking poll/outbound HTTP).
    pub needs_async: bool,
    /// Whether the module imports `wasi:clocks/monotonic-clock` `subscribe-*`, i.e. can
    /// create a pollable that is not ready yet.
    pub creates_timers: bool,
}

impl AnalyzedModule {
    /// Whether a call into the guest can end up waiting on the host, and so has to run on a
    /// fiber: the guest polls, and it holds something that may not be ready yet (the response
    /// to an outbound request it is allowed to make, or a timer).
    pub(crate) fn can_wait(&self, outbound_allowed: bool) -> bool {
        self.needs_async && (outbound_allowed || self.creates_timers)
    }
}

/// Checks whether a raw `.wasm` (component or core module) is eligible for `spin-fast-http`.
///
/// Returns `Ok(Some(AnalyzedModule))` when every import is supported by `spin-fast-http`
/// and a supported HTTP handler export is present. Returns `Ok(None)` when the component
/// should fall back to Spin's standard `FactorsExecutor` (e.g. WASIp3, WAGI, legacy
/// `fermyon:spin/http-trigger`, or unsupported Spin factors like SQLite/KV/Postgres/LLM).
pub fn analyze_wasm(raw: &[u8]) -> Result<Option<AnalyzedModule>> {
    let Some(core_bytes) = extract_core_module(raw)? else {
        return Ok(None);
    };

    let mut import_modules = BTreeSet::new();
    let mut creates_timers = false;
    let mut has_lean_mailbox = false;
    let mut has_laravel_ptr = false;
    let mut has_laravel_handle = false;
    let mut wasi_http_handle_export: Option<String> = None;
    let mut has_memory = false;

    for payload in wasmparser::Parser::new(0).parse_all(&core_bytes) {
        let payload = payload.context("failed to parse core Wasm module")?;
        match payload {
            wasmparser::Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import.context("failed to read Wasm import")?;
                    if !is_supported_import(import.module, import.name) {
                        tracing::debug!(
                            module = import.module,
                            name = import.name,
                            "spin-fast-http: unsupported import, falling back to standard Spin executor"
                        );
                        return Ok(None);
                    }
                    creates_timers |= strip_wasi_p2_version(import.module)
                        == Some("wasi:clocks/monotonic-clock")
                        && matches!(import.name, "subscribe-instant" | "subscribe-duration");
                    import_modules.insert(import.module.to_owned());
                }
            }
            wasmparser::Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export.context("failed to read Wasm export")?;
                    match export.kind {
                        wasmparser::ExternalKind::Memory if export.name == "memory" => {
                            has_memory = true;
                        }
                        wasmparser::ExternalKind::Func => {
                            if export.name == "lean:mailbox" {
                                has_lean_mailbox = true;
                            } else if export.name == "laravel_mailbox_ptr" {
                                has_laravel_ptr = true;
                            } else if export.name == "laravel_mailbox_handle" {
                                has_laravel_handle = true;
                            } else if is_wasi_http_incoming_handle(export.name) {
                                wasi_http_handle_export = Some(export.name.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if !has_memory {
        return Ok(None);
    }

    let imports_poll = import_modules
        .iter()
        .any(|m| m.starts_with("wasi:io/poll@0.2."));

    let abi = if has_laravel_ptr && has_laravel_handle {
        // This ABI is only ever called synchronously, so a guest that can wait on a timer
        // would have to sleep on the worker thread.
        if creates_timers && imports_poll {
            return Ok(None);
        }
        FastAbi::LaravelMailbox
    } else if has_lean_mailbox {
        let Some(handle_export) = wasi_http_handle_export else {
            return Ok(None);
        };
        FastAbi::LeanMailbox { handle_export }
    } else if let Some(handle_export) = wasi_http_handle_export {
        // Direct WASIp2 components importing `wasi:http/outgoing-handler` fall back
        // to Spin's OutboundHttpFactor so outbound HTTP denial and response framing
        // match upstream Spin conformance tests identically.
        if import_modules
            .iter()
            .any(|m| strip_wasi_p2_version(m) == Some("wasi:http/outgoing-handler"))
        {
            return Ok(None);
        }
        FastAbi::DirectWasiHttp { handle_export }
    } else {
        return Ok(None);
    };

    let needs_async = matches!(
        abi,
        FastAbi::LeanMailbox { .. } | FastAbi::DirectWasiHttp { .. }
    ) && imports_poll;

    Ok(Some(AnalyzedModule {
        core_bytes,
        abi,
        import_modules,
        needs_async,
        creates_timers,
    }))
}

/// Extracts the primary core module (module 0) from a WASIp2 component, or returns
/// raw core-module bytes directly. Returns `Ok(None)` if the input is not a Wasm module/component
/// or is a multi-module composed component whose first module isn't a standalone app.
pub fn extract_core_module(raw: &[u8]) -> Result<Option<Vec<u8>>> {
    if raw.len() < 8 || !raw.starts_with(b"\0asm") {
        return Ok(None);
    }
    // Component header: \0asm\x0d\0\x01\0
    if raw.starts_with(b"\0asm\x0d\0\x01\0") {
        for payload in wasmparser::Parser::new(0).parse_all(raw) {
            if let Ok(wasmparser::Payload::ModuleSection {
                unchecked_range, ..
            }) = payload
            {
                let start =
                    usize::try_from(unchecked_range.start).context("core module start overflow")?;
                let end =
                    usize::try_from(unchecked_range.end).context("core module end overflow")?;
                return Ok(Some(raw[start..end].to_vec()));
            }
        }
        return Ok(None);
    }
    // Core module header: \0asm\x01\0\0\0
    if raw.starts_with(b"\0asm\x01\0\0\0") {
        return Ok(Some(raw.to_vec()));
    }
    Ok(None)
}

fn is_wasi_http_incoming_handle(export_name: &str) -> bool {
    // e.g. "wasi:http/incoming-handler@0.2.12#handle" or "wasi:http/incoming-handler@0.2.0#handle"
    export_name.starts_with("wasi:http/incoming-handler@0.2.") && export_name.ends_with("#handle")
}

/// Returns true if `spin-fast-http`'s direct host linker implements this core-module import.
fn is_supported_import(module: &str, name: &str) -> bool {
    if module == "wasi_snapshot_preview1" {
        return true;
    }
    if module == "lean:crypto/v1" {
        return true;
    }
    let Some(base) = strip_wasi_p2_version(module) else {
        return false;
    };
    match base {
        "wasi:http/types" => matches!(
            name,
            "[resource-drop]incoming-request"
                | "[resource-drop]outgoing-request"
                | "[resource-drop]request-options"
                | "[resource-drop]response-outparam"
                | "[resource-drop]incoming-response"
                | "[resource-drop]incoming-body"
                | "[resource-drop]future-trailers"
                | "[resource-drop]outgoing-response"
                | "[resource-drop]outgoing-body"
                | "[resource-drop]future-incoming-response"
                | "[resource-drop]fields"
                | "[constructor]fields"
                | "[static]fields.from-list"
                | "[method]fields.get"
                | "[method]fields.has"
                | "[method]fields.set"
                | "[method]fields.delete"
                | "[method]fields.append"
                | "[method]fields.entries"
                | "[method]fields.clone"
                | "[method]incoming-request.method"
                | "[method]incoming-request.path-with-query"
                | "[method]incoming-request.scheme"
                | "[method]incoming-request.authority"
                | "[method]incoming-request.headers"
                | "[method]incoming-request.consume"
                | "[constructor]outgoing-request"
                | "[method]outgoing-request.body"
                | "[method]outgoing-request.method"
                | "[method]outgoing-request.set-method"
                | "[method]outgoing-request.path-with-query"
                | "[method]outgoing-request.set-path-with-query"
                | "[method]outgoing-request.scheme"
                | "[method]outgoing-request.set-scheme"
                | "[method]outgoing-request.authority"
                | "[method]outgoing-request.set-authority"
                | "[method]outgoing-request.headers"
                | "[constructor]request-options"
                | "[static]response-outparam.set"
                | "[method]incoming-response.status"
                | "[method]incoming-response.headers"
                | "[method]incoming-response.consume"
                | "[method]incoming-body.stream"
                | "[static]incoming-body.finish"
                | "[constructor]outgoing-response"
                | "[method]outgoing-response.status-code"
                | "[method]outgoing-response.set-status-code"
                | "[method]outgoing-response.headers"
                | "[method]outgoing-response.body"
                | "[method]outgoing-body.write"
                | "[static]outgoing-body.finish"
                | "[method]future-incoming-response.subscribe"
                | "[method]future-incoming-response.get"
                | "http-error-code"
        ),
        // Components with non-empty `allowed_outbound_hosts` fall back to Spin's
        // FactorsExecutor in `spin-trigger-http`. When no outbound hosts are allowed,
        // `register_http_outgoing` synchronously returns `http-request-denied` so
        // components that transitively link `wasi:http/outgoing-handler` stay fast.
        "wasi:http/outgoing-handler" => name == "handle",
        "wasi:io/streams" => matches!(
            name,
            "[resource-drop]input-stream"
                | "[resource-drop]output-stream"
                | "[method]input-stream.read"
                | "[method]input-stream.blocking-read"
                | "[method]input-stream.skip"
                | "[method]input-stream.blocking-skip"
                | "[method]input-stream.subscribe"
                | "[method]output-stream.check-write"
                | "[method]output-stream.write"
                | "[method]output-stream.blocking-write-and-flush"
                | "[method]output-stream.flush"
                | "[method]output-stream.blocking-flush"
                | "[method]output-stream.subscribe"
                | "[method]output-stream.write-zeroes"
                | "[method]output-stream.blocking-write-zeroes-and-flush"
                | "[method]output-stream.splice"
                | "[method]output-stream.blocking-splice"
        ),
        "wasi:io/poll" => matches!(
            name,
            "[resource-drop]pollable"
                | "[method]pollable.ready"
                | "[method]pollable.block"
                | "poll"
        ),
        "wasi:io/error" => matches!(
            name,
            "[resource-drop]error" | "[method]error.to-debug-string"
        ),
        "wasi:clocks/monotonic-clock" => matches!(
            name,
            "now" | "resolution" | "subscribe-instant" | "subscribe-duration"
        ),
        "wasi:clocks/wall-clock" => matches!(name, "now" | "resolution"),
        "wasi:random/random" => matches!(name, "get-random-bytes" | "get-random-u64"),
        "wasi:random/insecure" => matches!(
            name,
            "get-insecure-random-bytes" | "get-insecure-random-u64"
        ),
        "wasi:random/insecure-seed" => name == "insecure-seed",
        "wasi:cli/environment" => {
            matches!(name, "get-environment" | "get-arguments" | "initial-cwd")
        }
        "wasi:cli/exit" => matches!(name, "exit" | "exit-with-code"),
        "wasi:cli/stdin" => name == "get-stdin",
        "wasi:cli/stdout" => name == "get-stdout",
        "wasi:cli/stderr" => name == "get-stderr",
        "wasi:cli/terminal-input" => name == "[resource-drop]terminal-input",
        "wasi:cli/terminal-output" => name == "[resource-drop]terminal-output",
        "wasi:cli/terminal-stdin" => name == "get-terminal-stdin",
        "wasi:cli/terminal-stdout" => name == "get-terminal-stdout",
        "wasi:cli/terminal-stderr" => name == "get-terminal-stderr",
        // Components with mounted `files` fall back to Spin's FactorsExecutor in
        // `spin-trigger-http`. When no files are mounted, `preopens::get-directories`
        // returns empty so no valid descriptor exists; all `wasi:filesystem/types`
        // imports are stubbed to return `bad-descriptor`.
        "wasi:filesystem/types" => true,
        "wasi:filesystem/preopens" => name == "get-directories",
        // Components with non-empty `allowed_outbound_hosts` fall back to Spin's
        // FactorsExecutor in `spin-trigger-http`. When no outbound hosts are allowed,
        // `register_sockets_denied` stubs `wasi:sockets/*` to return `access-denied`
        // so Rust `wasm32-wasip2` components that transitively link `std::net` stay fast.
        "wasi:sockets/network"
        | "wasi:sockets/instance-network"
        | "wasi:sockets/tcp"
        | "wasi:sockets/tcp-create-socket"
        | "wasi:sockets/udp"
        | "wasi:sockets/udp-create-socket"
        | "wasi:sockets/ip-name-lookup" => true,
        _ => false,
    }
}

/// Strips `@0.2.*` from a WASI Preview 2 interface name, returning the base interface name.
pub fn strip_wasi_p2_version(module: &str) -> Option<&str> {
    let (base, ver) = module.split_once("@0.2.")?;
    if ver.is_empty()
        || !ver
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-' || b.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(base)
}

/// Computes the AOT `.cwasm` cache path for a core module, if caching is enabled.
pub fn aot_cache_path(core_bytes: &[u8]) -> Option<PathBuf> {
    if std::env::var_os("SPIN_FAST_NO_AOT_CACHE").is_some() {
        return None;
    }
    let cache_dir = std::env::var_os("SPIN_FAST_AOT_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .map(|p| PathBuf::from(p).join("spin-fast-aot"))
                .or_else(|| {
                    std::env::var_os("HOME")
                        .map(|h| PathBuf::from(h).join(".cache").join("spin-fast-aot"))
                })
        })?;
    let mut hasher = Sha256::new();
    hasher.update(b"spin-fast-http-v1:");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    // Engine settings that change the generated code: epoch interruption is always on.
    hasher.update(b":epoch1:");
    hasher.update(core_bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(cache_dir.join(format!("{hex}.cwasm")))
}

/// Loads a `wasmtime::Module` from the AOT cache or compiles and saves it atomically.
pub fn compile_or_load_cached(
    engine: &wasmtime::Engine,
    core_bytes: &[u8],
) -> Result<wasmtime::Module> {
    if let Some(cache_path) = aot_cache_path(core_bytes) {
        if cache_path.exists() {
            // SAFETY: The cache file is keyed by SHA-256 of the core bytes + engine config
            // and lives in our user-owned cache directory.
            if let Ok(module) = unsafe { wasmtime::Module::deserialize_file(engine, &cache_path) } {
                tracing::debug!(path = %cache_path.display(), "spin-fast-http: loaded AOT .cwasm from cache");
                return Ok(module);
            }
        }
        let precompiled = engine
            .precompile_module(core_bytes)
            .map_err(|e| anyhow::anyhow!("failed to precompile core Wasm module: {e}"))?;
        if let Some(parent) = cache_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = tmp_path_for(&cache_path);
        if std::fs::write(&tmp, &precompiled).is_ok() {
            let _ = std::fs::rename(&tmp, &cache_path);
        }
        // SAFETY: `precompiled` was just produced by `engine.precompile_module`.
        let module =
            unsafe { wasmtime::Module::deserialize(engine, &precompiled) }.map_err(|e| {
                anyhow::anyhow!("failed to deserialize freshly precompiled module: {e}")
            })?;
        return Ok(module);
    }

    wasmtime::Module::new(engine, core_bytes)
        .map_err(|e| anyhow::anyhow!("failed to compile core Wasm module: {e}"))
}

/// Checks whether a Wasm component exports `wasi:http/handler@0.3.*` and only imports standard
/// WASI interfaces supported by `wasmtime-wasi` + `wasmtime-wasi-http` p3 (no Spin factors).
/// Returns `true` if `wasm` is a WASI Preview 3 HTTP component (`wasi:http/handler@0.3.*`)
/// whose imports are all provided by `spin-fast-http`'s WASIp3 engine (WASI P2/P3 + optional
/// Spin SQLite when `allow_sqlite` is `true`).
pub fn is_eligible_wasip3_component(wasm: &[u8]) -> Result<bool> {
    is_eligible_wasip3_component_with_sqlite(wasm, false)
}

/// Which optional Spin factors are available to link into a fast WASIp3 component.
#[derive(Clone, Copy, Debug, Default)]
pub struct FastFactorFlags {
    pub sqlite: bool,
    pub variables: bool,
    pub key_value: bool,
    pub outbound_pg: bool,
    pub outbound_mysql: bool,
    pub outbound_redis: bool,
    pub outbound_http: bool,
}

/// Same as [`is_eligible_wasip3_component`], optionally permitting Spin SQLite imports
/// (`fermyon:spin/sqlite@1.0.0`, `fermyon:spin/sqlite@2.0.0`, `spin:sqlite/sqlite@3.*`).
pub fn is_eligible_wasip3_component_with_sqlite(wasm: &[u8], allow_sqlite: bool) -> Result<bool> {
    is_eligible_wasip3_component_with_factors(
        wasm,
        FastFactorFlags {
            sqlite: allow_sqlite,
            ..Default::default()
        },
    )
}

/// Same as [`is_eligible_wasip3_component`], optionally permitting the specified Spin factors.
pub fn is_eligible_wasip3_component_with_factors(
    wasm: &[u8],
    factors: FastFactorFlags,
) -> Result<bool> {
    if !wasm.starts_with(b"\0asm\x0d\0") {
        return Ok(false);
    }
    let mut depth = 0usize;
    let mut has_p3_handler_export = false;
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        match payload {
            wasmparser::Payload::Version {
                encoding: wasmparser::Encoding::Component,
                ..
            } => {
                depth += 1;
            }
            wasmparser::Payload::ModuleSection { .. } => {
                depth += 1;
            }
            wasmparser::Payload::End(_) => {
                depth = depth.saturating_sub(1);
            }
            wasmparser::Payload::ComponentImportSection(reader) if depth == 1 => {
                for imp in reader {
                    let imp = imp?;
                    let name = imp.name.name;
                    if !is_supported_wasip3_component_import(name, factors) {
                        tracing::debug!(
                            import = name,
                            "spin-fast-http: unsupported WASIp3 component import, falling back"
                        );
                        return Ok(false);
                    }
                }
            }
            wasmparser::Payload::ComponentExportSection(reader) if depth == 1 => {
                for exp in reader {
                    let exp = exp?;
                    if exp.name.name.starts_with("wasi:http/handler@0.3.") {
                        has_p3_handler_export = true;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(has_p3_handler_export)
}

fn is_supported_wasip3_component_import(name: &str, factors: FastFactorFlags) -> bool {
    // Allow standard WASI Preview 2 and Preview 3 interfaces provided by
    // `wasmtime_wasi::{p2, p3}` and `wasmtime_wasi_http::p3`.
    // Allow outbound HTTP client (`wasi:http/client@0.3.*`,
    // `wasi:http/outgoing-handler@0.2.*`) only when Spin's `OutboundHttpFactor`
    // hooks (allowlist, blocked networks, TLS, pooling, semaphore) are wired.
    if name.starts_with("wasi:http/client@") || name.starts_with("wasi:http/outgoing-handler@") {
        return factors.outbound_http;
    }
    if factors.sqlite
        && (name == "fermyon:spin/sqlite"
            || name == "fermyon:spin/sqlite@2.0.0"
            || name.starts_with("spin:sqlite/sqlite@3."))
    {
        return true;
    }
    if factors.variables
        && (name == "fermyon:spin/config"
            || name == "fermyon:spin/variables@2.0.0"
            || name.starts_with("wasi:config/store@")
            || name.starts_with("spin:variables/variables@3."))
    {
        return true;
    }
    if factors.key_value
        && (name == "fermyon:spin/key-value"
            || name == "fermyon:spin/key-value@2.0.0"
            || name.starts_with("spin:key-value/key-value@3.")
            || name.starts_with("wasi:keyvalue/store@")
            || name.starts_with("wasi:keyvalue/batch@")
            || name.starts_with("wasi:keyvalue/atomics@"))
    {
        return true;
    }
    if factors.outbound_pg
        && (name == "fermyon:spin/postgres"
            || name == "fermyon:spin/postgres@2.0.0"
            || name.starts_with("spin:postgres/postgres@3.")
            || name.starts_with("spin:postgres/postgres@4."))
    {
        return true;
    }
    if factors.outbound_mysql
        && (name == "fermyon:spin/mysql"
            || name == "fermyon:spin/mysql@2.0.0"
            || name.starts_with("spin:mysql/mysql@3."))
    {
        return true;
    }
    if factors.outbound_redis
        && (name == "fermyon:spin/redis"
            || name == "fermyon:spin/redis@2.0.0"
            || name.starts_with("spin:redis/redis@3."))
    {
        return true;
    }
    name.starts_with("wasi:cli/")
        || name.starts_with("wasi:clocks/")
        || name.starts_with("wasi:filesystem/")
        || name.starts_with("wasi:http/")
        || name.starts_with("wasi:io/")
        || name.starts_with("wasi:random/")
        || name.starts_with("wasi:sockets/")
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp.{pid}"));
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_version_works() {
        assert_eq!(
            strip_wasi_p2_version("wasi:http/types@0.2.12"),
            Some("wasi:http/types")
        );
        assert_eq!(
            strip_wasi_p2_version("wasi:http/types@0.2.0"),
            Some("wasi:http/types")
        );
        assert_eq!(strip_wasi_p2_version("wasi:http/types@0.3.2"), None);
        assert_eq!(strip_wasi_p2_version("fermyon:spin/sqlite@2.0.0"), None);
    }

    #[test]
    fn unsupported_spin_factor_falls_back() {
        assert!(!is_supported_import("fermyon:spin/sqlite@2.0.0", "open"));
        assert!(!is_supported_import("spin:key-value/store@2.0.0", "open"));
        assert!(is_supported_import(
            "wasi:http/types@0.2.12",
            "[method]incoming-request.method"
        ));
    }

    #[test]
    fn wasip3_factor_import_gating() {
        let none = FastFactorFlags::default();
        let all = FastFactorFlags {
            sqlite: true,
            variables: true,
            key_value: true,
            outbound_pg: true,
            outbound_mysql: true,
            outbound_redis: true,
            outbound_http: true,
        };
        assert!(!is_supported_wasip3_component_import(
            "spin:postgres/postgres@4.2.0",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "spin:postgres/postgres@4.2.0",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "spin:mysql/mysql@3.1.0",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "spin:mysql/mysql@3.1.0",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "spin:redis/redis@3.0.0",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "spin:redis/redis@3.0.0",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "wasi:http/client@0.3.0-rc-2026-03-15",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "wasi:http/client@0.3.0-rc-2026-03-15",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "wasi:http/outgoing-handler@0.2.3",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "wasi:http/outgoing-handler@0.2.3",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "spin:sqlite/sqlite@3.1.0",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "spin:sqlite/sqlite@3.1.0",
            all
        ));
        assert!(is_supported_wasip3_component_import(
            "fermyon:spin/sqlite@2.0.0",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "spin:variables/variables@3.0.0",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "spin:variables/variables@3.0.0",
            all
        ));
        assert!(is_supported_wasip3_component_import(
            "fermyon:spin/variables@2.0.0",
            all
        ));
        assert!(is_supported_wasip3_component_import(
            "wasi:config/store@0.2.0-draft-2024-09-27",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "spin:key-value/key-value@3.0.0",
            none
        ));
        assert!(is_supported_wasip3_component_import(
            "spin:key-value/key-value@3.0.0",
            all
        ));
        assert!(is_supported_wasip3_component_import(
            "fermyon:spin/key-value@2.0.0",
            all
        ));
        assert!(is_supported_wasip3_component_import(
            "wasi:keyvalue/store@0.2.0-draft2",
            all
        ));
        assert!(!is_supported_wasip3_component_import(
            "fermyon:spin/llm@2.0.0",
            all
        ));
    }

    fn analyze(module: &str) -> Option<AnalyzedModule> {
        analyze_wasm(&wat::parse_str(module).unwrap()).unwrap()
    }

    #[test]
    fn a_guest_that_can_wait_runs_on_a_fiber() {
        let polls = analyze(
            r#"(module
                 (import "wasi:io/poll@0.2.3" "poll" (func (param i32 i32 i32)))
                 (memory (export "memory") 1)
                 (func (export "wasi:http/incoming-handler@0.2.3#handle") (param i32 i32)))"#,
        )
        .unwrap();
        // Nothing it can hold is ever pending unless it may start an outbound request.
        assert!(!polls.can_wait(false));
        assert!(polls.can_wait(true));

        let sleeps = analyze(
            r#"(module
                 (import "wasi:io/poll@0.2.3" "poll" (func (param i32 i32 i32)))
                 (import "wasi:clocks/monotonic-clock@0.2.3" "subscribe-duration"
                   (func (param i64) (result i32)))
                 (memory (export "memory") 1)
                 (func (export "wasi:http/incoming-handler@0.2.3#handle") (param i32 i32)))"#,
        )
        .unwrap();
        assert!(sleeps.can_wait(false));
    }

    #[test]
    fn a_synchronous_abi_that_could_sleep_is_not_eligible() {
        let laravel = |imports: &str| {
            analyze(&format!(
                r#"(module
                     {imports}
                     (memory (export "memory") 1)
                     (func (export "laravel_mailbox_ptr") (result i32) (i32.const 0))
                     (func (export "laravel_mailbox_handle")))"#
            ))
        };
        let poll = r#"(import "wasi:io/poll@0.2.3" "poll" (func (param i32 i32 i32)))"#;
        let timer = r#"(import "wasi:clocks/monotonic-clock@0.2.3" "subscribe-duration"
                         (func (param i64) (result i32)))"#;

        assert!(laravel(poll).is_some_and(|m| !m.can_wait(true)));
        assert!(laravel(&format!("{poll}{timer}")).is_none());
    }
}
