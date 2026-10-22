// SPDX-FileCopyrightText: 2025-2026 Jörg Bernau <blacksmith@forgeiec.io>
// SPDX-License-Identifier: Apache-2.0
//! Anvil — plain-Rust IPC transport (iceoryx2 0.9) exporting the historical
//! stable C ABI (see `anvil_iox_wrapper.h`).
//!
//! This replaces the C++ `anvil_iox_wrapper.cpp` that sat on the iceoryx2
//! **C-FFI 0.8**. The generated PLC runtime (`forgeiec_plc`) now links
//! `libanvil.a` (`-lanvil`) instead of compiling the `.cpp` + linking
//! `iceoryx2_ffi_c`. Result: ONE iceoryx2 version (0.9) and ONE ABI across the
//! runtime, anvild and Hearth — no C++/FFI version drift on the shared bus.
//!
//! Wire format is byte-for-byte the same as the old C-FFI wrapper, so 0.9
//! peers connect:
//!   * `ipc::Service`, MessagingPattern PublishSubscribe
//!   * payload type details `"Anvil"` / `FixedSize` / size = `payload_size` /
//!     alignment 1  (built via the serde patch, mirroring Hearth's
//!     `anvil_payload_type`)
//!   * user-header `()` (the C-FFI set none → iox2 default)
//!
//! Thread-safety matches the C wrapper: handles are raw pointers owned by the
//! caller; iceoryx2 ports are used from the calling thread (the runtime drives
//! one node per process). No locking is added here.

// ── C-ABI-Funktionen sind `unsafe`, und ihre Ruempfe bleiben es Zeile fuer Zeile ──
//
// Clippy (`not_unsafe_ptr_arg_deref`, deny) hielt die 12 Zeigerfunktionen an: eine
// oeffentliche Funktion, die einen rohen Zeiger dereferenziert, MUSS `unsafe` sein.
// Fuer C-Aufrufer aendert sich nichts. Damit die feinen `unsafe {}`-Bloecke im
// Rumpf nicht als "unused" fallen (Edition 2021), gilt hier `unsafe_op_in_unsafe_fn`:
// jede Zeile, die den Zeiger anfasst, bleibt als solche markiert.
#![warn(unsafe_op_in_unsafe_fn)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use iceoryx2::prelude::*;
use iceoryx2::service::builder::{CustomHeaderMarker, CustomPayloadMarker};
use iceoryx2::service::ipc::Service as IpcService;
use iceoryx2::service::static_config::message_type_details::{TypeDetail, TypeVariant};

// ─── iceoryx2 0.9 type aliases (the "Anvil" wire contract) ──────────────────

type AnvilService = iceoryx2::service::port_factory::publish_subscribe::PortFactory<
    IpcService,
    [CustomPayloadMarker],
    CustomHeaderMarker,
>;
type AnvilPublisher =
    iceoryx2::port::publisher::Publisher<IpcService, [CustomPayloadMarker], CustomHeaderMarker>;
type AnvilSubscriber =
    iceoryx2::port::subscriber::Subscriber<IpcService, [CustomPayloadMarker], CustomHeaderMarker>;

// ─── Opaque handles (Box'd, handed to C as raw pointers) ────────────────────

/// Backs `anvil_node_t`.
pub struct NodeHandle {
    node: Node<IpcService>,
}

/// Backs `anvil_pub_t`. Keeps the `PortFactory` (service) alive next to the
/// publisher; `payload_size` is the registered FixedSize element size.
pub struct PubHandle {
    _service: AnvilService,
    /// Behind a mutex since 09.09.2026 (#114): the PLC scheduler runs every
    /// bridge's output scan from EVERY task thread, so one handle is used
    /// by two threads at once. iceoryx2's publisher is `!Sync` (Rc inside);
    /// unsynchronised it corrupted its sample bookkeeping — SIGSEGV in
    /// `reclaim`/`allocate`, SIGILL in `index % capacity`, an Rc refcount
    /// panic in isolation. A handle that the C world may call from any
    /// thread must serialise itself; no caller can be trusted to.
    publisher: Mutex<AnvilPublisher>,
    #[allow(dead_code)]
    payload_size: usize,
    /// The contention trace (Anwender, 09.09.2026: „aus dieser Erkenntnis
    /// brauchen wir einen Trace-Log"): which thread holds the handle, and how
    /// often another one had to wait. The wait is harmless now; that it
    /// happens says two callers race on one handle — the fact that took a
    /// day to find.
    guard: HandleGuard,
}

/// Backs `anvil_sub_t`.
pub struct SubHandle {
    _service: AnvilService,
    /// Same reason as [`PubHandle::publisher`]: the input scan runs on
    /// every task thread too.
    subscriber: Mutex<AnvilSubscriber>,
    payload_size: usize,
    guard: HandleGuard,
}

/// Who holds a handle, and how often someone else knocked meanwhile.
pub struct HandleGuard {
    service: String,
    holder: AtomicU64,
    contentions: AtomicU64,
}

static THREAD_IDS: AtomicU64 = AtomicU64::new(1);
thread_local! {
    static THREAD_ID: u64 = THREAD_IDS.fetch_add(1, Ordering::Relaxed);
}

/// A small, stable number per thread (std's ThreadId is opaque).
fn this_thread() -> u64 {
    THREAD_ID.with(|id| *id)
}

impl HandleGuard {
    fn new(service: &str) -> Self {
        Self {
            service: service.to_string(),
            holder: AtomicU64::new(0),
            contentions: AtomicU64::new(0),
        }
    }

    /// Take `m`, and if it was held by another thread, say so: the first
    /// time and every 1000th at any debug level, every time at trace
    /// (`anvil_set_debug(3)`). Poisoned locks still yield their value.
    fn enter<'a, T>(&self, m: &'a Mutex<T>, what: &str) -> std::sync::MutexGuard<'a, T> {
        let me = this_thread();
        let guard = match m.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let other = self.holder.load(Ordering::Acquire);
                let n = self.contentions.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n % 1000 == 0 || debug() >= 3 {
                    eprintln!(
                        "Anvil: contention on '{}' ({what}): thread #{me} waits for thread #{other} \
                         — {n} so far. Two callers use one handle concurrently; the handle \
                         serialises them, but the callers race (#114).",
                        self.service
                    );
                }
                m.lock().unwrap_or_else(|e| e.into_inner())
            }
        };
        self.holder.store(me, Ordering::Release);
        guard
    }

    fn leave(&self) {
        self.holder.store(0, Ordering::Release);
    }
}

// ─── Debug + diagnostics state ──────────────────────────────────────────────

static ANVIL_DEBUG: AtomicI32 = AtomicI32::new(0);

#[inline]
fn debug() -> i32 {
    ANVIL_DEBUG.load(Ordering::Relaxed)
}

/// Topics that hit an incompatible-type open since process start (monotonic),
/// surfaced via `anvil_get_mismatch_topics`.
static MISMATCH_TOPICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn note_mismatch(service_name: &str) {
    if let Ok(mut set) = MISMATCH_TOPICS.lock() {
        if !set.iter().any(|t| t == service_name) {
            set.push(service_name.to_string());
        }
    }
    eprintln!(
        "Anvil: ABI/type mismatch on '{service_name}' — another process uses a \
         DIFFERENT payload layout for the same topic. Rebuild + redeploy all \
         peers (runtime/anvild/hearth) so they share one iceoryx2 version. \
         Build-info: {}",
        build_info_str()
    );
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Borrow a C string as an owned Rust `String` (lossy). `None` if NULL.
unsafe fn c_str(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: nicht null (oben geprueft); dass `p` nullterminiert ist, sichert der
    // Aufrufer zu — das ist der Vertrag jeder `unsafe`-Funktion dieser Datei.
    Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

/// The `"Anvil"` FixedSize payload `TypeDetail` for a given struct size.
///
/// iceoryx2 only connects pub↔sub when the payload type details match exactly
/// (type_name + variant + size ==; alignment <=). A native `[u8]` slice
/// (`Dynamic`/`"u8"`/size 1) would be rejected. `TypeDetail`'s fields are
/// `pub(crate)`, so — exactly like Hearth's `anvil_payload_type` — we take a
/// real `u8`/FixedSize detail (correct shape: alignment 1) and patch
/// `type_name` + `size` through serde.
fn anvil_payload_type(size: usize) -> TypeDetail {
    payload_type_named("Anvil", size)
}

/// Dieselbe Bauform unter anderem Typnamen. Der Tongs-Bus ([`bus`]) faehrt
/// `"AnvilBus"`, damit ein Peer, der versehentlich denselben Dienstnamen mit
/// dem Prozessabbild-Typ oeffnet, abgewiesen wird statt Rahmen als Struct zu
/// lesen.
fn payload_type_named(name: &str, size: usize) -> TypeDetail {
    let template = TypeDetail::new::<u8>(TypeVariant::FixedSize);
    let patched = (|| -> Option<TypeDetail> {
        let mut v = serde_json::to_value(&template).ok()?;
        v["type_name"] = serde_json::Value::String(name.to_string());
        v["size"] = serde_json::json!(size.max(1));
        serde_json::from_value(v).ok()
    })();
    patched.unwrap_or(template)
}

/// User-header `TypeDetail` = unit `()` — the C-FFI wrapper set no user header,
/// so iox2 registered the default `()`. Mirroring it keeps the service hash
/// identical to the runtime's historical services (restart-safe).
fn anvil_user_header_type() -> TypeDetail {
    TypeDetail::new::<()>(TypeVariant::FixedSize)
}

/// Open-or-create the `"Anvil"` pub-sub service for `service_name`/`payload_size`.
fn open_anvil_service(
    node: &Node<IpcService>,
    service_name: &str,
    payload_size: usize,
) -> Option<AnvilService> {
    let sname = match ServiceName::new(service_name) {
        Ok(s) => s,
        Err(e) => {
            if debug() >= 1 {
                eprintln!("Anvil: bad service name '{service_name}': {e:?}");
            }
            return None;
        }
    };
    let payload_type = anvil_payload_type(payload_size);
    let user_header_type = anvil_user_header_type();

    // SAFETY: custom type-detail override — the byte layout is fully described
    // by the FixedSize "Anvil" payload (size bytes) + () user-header. Same call
    // sequence as Hearth's proven bridge.
    let result = unsafe {
        node.service_builder(&sname)
            .publish_subscribe::<[CustomPayloadMarker]>()
            .user_header::<CustomHeaderMarker>()
            .__internal_set_payload_type_details(&payload_type)
            .__internal_set_user_header_type_details(&user_header_type)
            .open_or_create()
    };
    match result {
        Ok(service) => Some(service),
        Err(e) => {
            let msg = format!("{e:?}");
            if msg.contains("IncompatibleTypes") {
                note_mismatch(service_name);
            } else if debug() >= 1 {
                eprintln!("Anvil: open_or_create '{service_name}' failed: {msg}");
            }
            None
        }
    }
}

pub mod bus;

// ─── C ABI: always-defined (no iceoryx2 needed) ─────────────────────────────

/// Enable/disable diagnostic logging (0=silent, 1=errors, 2=verbose).
#[no_mangle]
pub extern "C" fn anvil_set_debug(level: c_int) {
    ANVIL_DEBUG.store(level, Ordering::Relaxed);
    // One knob: ANVIL_DEBUG also drives the iceoryx2 log level so a single
    // `--anvil-debug 2` surfaces iceoryx2's own `fail!` cause messages.
    set_log_level(iox_level_for_debug(level));
    if level > 0 {
        eprintln!("Anvil: debug level set to {level}");
    }
}

/// The Anvil IPC **ABI contract version**. Bump this BY HAND whenever the
/// on-the-wire topic layout or the C-ABI changes incompatibly — i.e. anything
/// that would make a peer built against an older value fail to share the bus:
/// the `"Anvil"` payload `TypeDetail` shape, the service-name → hash mapping,
/// or the signatures of the `anvil_*` functions below.
///
/// Unlike `anvil_wrapper_build_info` (a build-time *identity* string, useful
/// for logs) this is a deliberate *compatibility* number. The editor reports
/// it from the `libanvil.a` it bundles and compares against the value anvild
/// announces in the gRPC handshake — a divergence is surfaced proactively at
/// connect, before any topic actually collides at runtime.
///
/// MUST stay in lockstep with the `ANVIL_ABI_VERSION` macro in
/// `anvil_iox_wrapper.h` (the C/C++ consumers' source of truth).
pub const ANVIL_ABI_VERSION: u32 = 1;

/// The ABI contract version (see [`ANVIL_ABI_VERSION`]). Always defined — needs
/// no iceoryx2 — so even a transport-less peer can answer the handshake.
#[no_mangle]
pub extern "C" fn anvil_abi_version() -> u32 {
    ANVIL_ABI_VERSION
}

// ─── iceoryx2 log-level control (makes the InternalError black box visible) ──
//
// iceoryx2 logs the REAL cause of a NodeCreationFailure (e.g.
// DynamicStorageOpenError(VersionMismatch)) via its `fail!` macro — but at
// TRACE, while the default level is INFO, and the IOX2_LOG_LEVEL env var only
// takes effect once an application calls set_log_level_from_env_or_default().
// Neither anvild nor its peers did that, so the cause stayed invisible (see the
// anvil_local bring-up post-mortem). These functions let anvild flip the iceoryx2
// log level — at startup from the env, and live via the editor/MCP.

/// Map an Anvil debug level (0..=2, as used by ANVIL_DEBUG / `--anvil-debug`)
/// onto an iceoryx2 log level and apply it. One knob raises BOTH Anvil's own
/// diagnostics and iceoryx2's internal logging.
fn iox_level_for_debug(level: c_int) -> LogLevel {
    match level {
        i if i <= 0 => LogLevel::Warn,
        1 => LogLevel::Info,
        2 => LogLevel::Debug,
        _ => LogLevel::Trace,
    }
}

/// Apply the iceoryx2 log level from the `IOX2_LOG_LEVEL` env var (or iceoryx2's
/// default if unset). anvild calls this at startup so `IOX2_LOG_LEVEL=trace`
/// actually surfaces iceoryx2's `fail!` cause messages.
#[no_mangle]
pub extern "C" fn anvil_set_log_level_from_env() {
    set_log_level_from_env_or_default();
}

/// Set the iceoryx2 log level explicitly (0=Warn .. 4=Trace). Drives the live
/// editor/MCP control (`anvil_set_log_level`). Out-of-range clamps to Trace.
#[no_mangle]
pub extern "C" fn anvil_set_log_level(level: c_int) {
    let lvl = match level {
        i if i <= 0 => LogLevel::Warn,
        1 => LogLevel::Info,
        2 => LogLevel::Debug,
        3 => LogLevel::Trace,
        _ => LogLevel::Trace,
    };
    set_log_level(lvl);
}

fn build_info_str() -> &'static str {
    // Version + git sha (set via ANVIL_WRAPPER_GIT_SHA at build time, else
    // "unknown"). Two processes sharing a topic compare these to spot skew.
    concat!("anvil-rs ", env!("CARGO_PKG_VERSION"), " git:",)
}

/// Build-info string (NUL-terminated, static) for cross-process skew checks.
#[no_mangle]
pub extern "C" fn anvil_wrapper_build_info() -> *const c_char {
    // Compose a 'static NUL-terminated buffer once.
    use std::sync::OnceLock;
    static BUF: OnceLock<std::ffi::CString> = OnceLock::new();
    let s = BUF.get_or_init(|| {
        let sha = option_env!("ANVIL_WRAPPER_GIT_SHA").unwrap_or("unknown");
        std::ffi::CString::new(format!("{}{sha}", build_info_str())).unwrap_or_default()
    });
    s.as_ptr()
}

/// Comma-separate the mismatch topics into `buf` (truncated to `buflen-1`).
/// Returns the number of distinct topics. `buf=NULL`/`buflen=0` → count only.
/// # Safety
/// C-ABI: `buf` muss null sein oder auf `buflen` beschreibbare Bytes zeigen.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_get_mismatch_topics(buf: *mut c_char, buflen: usize) -> c_int {
    let set = match MISMATCH_TOPICS.lock() {
        Ok(s) => s,
        Err(_) => return 0,
    };
    if !buf.is_null() && buflen > 0 {
        let joined = set.join(",");
        let bytes = joined.as_bytes();
        let n = bytes.len().min(buflen - 1);
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), buf as *mut u8, n);
            *buf.add(n) = 0;
        }
    }
    set.len() as c_int
}

// ─── Dead-node cleanup: the supervisor's verb ───────────────────────────────
//
// Measured 09.09.2026 (#114): after three PLC incarnations 84 `iox2_*`
// segments sat in /dev/shm while /tmp/iceoryx2 was gone; the next PLC opened
// a stale connection whose queue head read capacity 0 and died in
// `anvil_publish` with `index % 0` (SIGILL, panic=abort). Nobody reaped the
// dead incarnation's resources between spawns — the systemd ExecStartPre only
// runs at daemon start.
//
// iceoryx2 knows which nodes are dead and how to remove exactly their
// resources. That is the only safe cleanup at runtime: a pattern delete of
// /dev/shm/iox2_* would tear down the LIVE peers too (the tongs, bellowsd,
// and — during a switch-over — the PLC being replaced).

/// Remove the stale resources of every node iceoryx2 considers dead, using
/// `config`. Returns `(cleaned, failed)`.
pub fn cleanup_dead_nodes_with(config: &Config, timeout: Duration) -> (u64, u64) {
    let st = Node::<IpcService>::blocking_cleanup_dead_nodes(config, timeout);
    (st.cleanups, st.failed_cleanups)
}

/// [`cleanup_dead_nodes_with`] on the global iceoryx2 configuration — the one
/// every bus peer loads (`/etc/iceoryx2`, see [`anvil_node_create`]).
pub fn cleanup_dead_nodes(timeout: Duration) -> (u64, u64) {
    cleanup_dead_nodes_with(Config::global_config(), timeout)
}

/// C ABI of [`cleanup_dead_nodes`]: returns the number of dead nodes cleaned;
/// the number of failed cleanups goes to `failed` when non-NULL.
/// # Safety
/// C-ABI: `failed` muss null sein oder auf ein beschreibbares `c_int` zeigen.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_cleanup_dead_nodes(timeout_ms: u32, failed: *mut c_int) -> c_int {
    let (ok, bad) = cleanup_dead_nodes(Duration::from_millis(u64::from(timeout_ms)));
    if !failed.is_null() {
        unsafe { *failed = bad as c_int };
    }
    if bad > 0 && debug() >= 1 {
        eprintln!("Anvil: {bad} dead node(s) could not be cleaned up ({ok} cleaned)");
    }
    ok as c_int
}

/// Clears the holder when the call returns, whichever way.
struct Leave<'a>(&'a HandleGuard);
impl Drop for Leave<'_> {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// How often another thread had to wait for this publisher — 0 means the
/// callers never raced. Diagnostics and tests.
/// # Safety
/// C-ABI: `pub_` muss null sein oder ein lebendes Handle aus `anvil_pub_create` sein.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_pub_contentions(pub_: *mut PubHandle) -> u64 {
    if pub_.is_null() {
        return 0;
    }
    unsafe { &*pub_ }.guard.contentions.load(Ordering::Relaxed)
}

/// Same for a subscriber.
/// # Safety
/// C-ABI: `sub` muss null sein oder ein lebendes Handle aus `anvil_sub_create` sein.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_sub_contentions(sub: *mut SubHandle) -> u64 {
    if sub.is_null() {
        return 0;
    }
    unsafe { &*sub }.guard.contentions.load(Ordering::Relaxed)
}

// ─── C ABI: node ────────────────────────────────────────────────────────────

/// Create an iceoryx2 node. Returns NULL on failure.
///
/// Root-Path: NICHT hier im Code gesetzt. Seit dem §8-Amendment
/// (write-gate-2026-07-02.md) laden ALLE Bus-Peers (anvild, forgeiec_plc,
/// hearth, tongs) den iceoryx2-Root aus einer maschinen-globalen `iceoryx2.toml`
/// (`[global] root-path=...`), die der Installer VOR dem Service-Start an den
/// OS-globalen Config-Pfad legt — Windows `C:\ProgramData\iceoryx2`, Linux/macOS
/// `/etc/iceoryx2`. Ein libanvil-Code-Override erreichte hearth nicht (hearth
/// nutzt iceoryx2 direkt); der config-file-Weg deckt alle Peers ohne Code.
/// # Safety
/// C-ABI: `name` muss null sein oder auf eine nullterminierte Zeichenkette zeigen.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_node_create(name: *const c_char) -> *mut NodeHandle {
    // No cleanup pass here — until 09.09.2026 a comment promised one that
    // never existed. Reaping dead nodes is the SUPERVISOR's verb
    // (`cleanup_dead_nodes` / `anvil_cleanup_dead_nodes` below): anvild runs it
    // when a PLC incarnation dies and before it spawns the next one. A peer
    // creating a node must not decide about other peers' resources.
    let nm = unsafe { c_str(name) }.unwrap_or_default();

    let mut builder = NodeBuilder::new();
    if !nm.is_empty() {
        if let Ok(node_name) = NodeName::new(&nm) {
            builder = builder.name(&node_name);
        }
    }
    match builder.create::<IpcService>() {
        Ok(node) => Box::into_raw(Box::new(NodeHandle { node })),
        Err(e) => {
            if debug() >= 1 {
                eprintln!("Anvil: node create failed: {e:?}");
            }
            ptr::null_mut()
        }
    }
}

/// Destroy a node and release its resources.
/// # Safety
/// C-ABI: `node` muss null sein oder ein Handle aus `anvil_node_create` sein, das danach nicht mehr benutzt wird.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_node_destroy(node: *mut NodeHandle) {
    if node.is_null() {
        return;
    }
    // Drop the node (releases its iceoryx2 resources).
    drop(unsafe { Box::from_raw(node) });
}

// ─── C ABI: publisher ───────────────────────────────────────────────────────

/// Create a publisher on `service_name` with the given max payload size.
/// # Safety
/// C-ABI: `node` muss ein lebendes Handle aus `anvil_node_create` sein, `service_name` null oder nullterminiert.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_pub_create(
    node: *mut NodeHandle,
    service_name: *const c_char,
    payload_size: usize,
) -> *mut PubHandle {
    if node.is_null() {
        return ptr::null_mut();
    }
    let node = unsafe { &(*node).node };
    let svc = match unsafe { c_str(service_name) } {
        Some(s) => s,
        None => return ptr::null_mut(),
    };
    let service = match open_anvil_service(node, &svc, payload_size) {
        Some(s) => s,
        None => return ptr::null_mut(),
    };
    let publisher = match service.publisher_builder().create() {
        Ok(p) => p,
        Err(e) => {
            if debug() >= 1 {
                eprintln!("Anvil: publisher '{svc}' failed: {e:?}");
            }
            return ptr::null_mut();
        }
    };
    if debug() >= 2 {
        eprintln!("Anvil: pub service '{svc}' payload_size={payload_size}");
    }
    Box::into_raw(Box::new(PubHandle {
        _service: service,
        publisher: Mutex::new(publisher),
        payload_size,
        guard: HandleGuard::new(&svc),
    }))
}

/// Destroy a publisher.
/// # Safety
/// C-ABI: `pub_` muss null sein oder ein Handle aus `anvil_pub_create` sein, das danach nicht mehr benutzt wird.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_pub_destroy(pub_: *mut PubHandle) {
    if pub_.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(pub_) });
}

/// Publish `size` bytes from `data`. Returns 0 on success, -1 on failure.
///
/// `size` MUSS der `payload_size` entsprechen, mit der der Dienst angelegt
/// wurde. Ist es groesser, wird NICHT abgeschnitten, sondern abgelehnt —
/// siehe unten.
/// # Safety
/// C-ABI: `pub_` muss ein lebendes Handle aus `anvil_pub_create` sein, `data` muss auf `size` lesbare Bytes zeigen.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_publish(
    pub_: *mut PubHandle,
    data: *const c_void,
    size: usize,
) -> c_int {
    if pub_.is_null() || data.is_null() || size == 0 {
        return -1;
    }
    let h = unsafe { &*pub_ };
    // One thread at a time on this publisher (see PubHandle); a second
    // caller is counted and named (HandleGuard).
    let publisher = h.guard.enter(&h.publisher, "publish");
    let _leave = Leave(&h.guard);
    // Loan ONE element of the overridden "Anvil" type (= payload_size bytes),
    // copy the caller's bytes in, send. SAFETY: custom-payload API — the uninit
    // slice length is payload_size markers (1 byte each). Mirrors Hearth.
    let mut sample = match unsafe { publisher.loan_custom_payload(1) } {
        Ok(s) => s,
        Err(e) => {
            if debug() >= 1 {
                eprintln!("Anvil: loan failed: {e:?}");
            }
            return -1;
        }
    };
    let dst = sample.payload_mut();

    // Frueher stand hier `size.min(dst.len())`: passte die Nutzlast nicht,
    // wurde der Rest STILL weggeworfen und `send()` meldete trotzdem Erfolg.
    // Bei einem gepackten Struct fiel das kaum auf, weil die Groesse fest
    // ist. Sobald ueber diesen Weg etwas Laengenvariables faehrt — JSON, ein
    // Diagnosedokument — ist es toedlich: der Empfaenger bekommt ein mitten
    // im Satz abgeschnittenes Dokument, sein Parser scheitert, und die
    // QUELLE meldet, alles sei gut gegangen. Ein Werkzeug, das schweigend
    // Daten verliert, ist schlimmer als eines, das scheitert.
    if size > dst.len() {
        if debug() >= 1 {
            eprintln!(
                "Anvil: publish rejected — {size} bytes do not fit the \
                 service payload of {} bytes. NOTHING was sent. The service \
                 type is fixed-size (TypeVariant::FixedSize); its size is \
                 part of the type identity and cannot grow per sample.",
                dst.len()
            );
        }
        return -1;
    }
    // Kuerzer als die Nutzlast ist erlaubt, aber verdaechtig: der geliehene
    // Puffer ist nicht zwingend genullt, der Schwanz traegt also womoeglich
    // alten Inhalt. Wer weniger sendet, muss selbst ein Laengenfeld fuehren
    // (Vorbild: ConfigMessage.payload_len).
    if size < dst.len() && debug() >= 2 {
        eprintln!(
            "Anvil: publish of {size} bytes into a {}-byte payload — the \
             remaining {} bytes keep whatever was in the loaned sample.",
            dst.len(),
            dst.len() - size
        );
    }
    unsafe {
        ptr::copy_nonoverlapping(data as *const u8, dst.as_mut_ptr() as *mut u8, size);
    }
    let sample = unsafe { sample.assume_init() };
    match sample.send() {
        Ok(_) => 0,
        Err(e) => {
            if debug() >= 1 {
                eprintln!("Anvil: send failed: {e:?}");
            }
            -1
        }
    }
}

// ─── C ABI: subscriber ──────────────────────────────────────────────────────

/// Create a subscriber on `service_name` with the given max payload size.
/// # Safety
/// C-ABI: `node` muss ein lebendes Handle aus `anvil_node_create` sein, `service_name` null oder nullterminiert.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_sub_create(
    node: *mut NodeHandle,
    service_name: *const c_char,
    payload_size: usize,
) -> *mut SubHandle {
    if node.is_null() {
        return ptr::null_mut();
    }
    let node = unsafe { &(*node).node };
    let svc = match unsafe { c_str(service_name) } {
        Some(s) => s,
        None => return ptr::null_mut(),
    };
    let service = match open_anvil_service(node, &svc, payload_size) {
        Some(s) => s,
        None => return ptr::null_mut(),
    };
    let subscriber = match service.subscriber_builder().create() {
        Ok(s) => s,
        Err(e) => {
            if debug() >= 1 {
                eprintln!("Anvil: subscriber '{svc}' failed: {e:?}");
            }
            return ptr::null_mut();
        }
    };
    if debug() >= 2 {
        eprintln!("Anvil: sub service '{svc}' payload_size={payload_size}");
    }
    Box::into_raw(Box::new(SubHandle {
        _service: service,
        subscriber: Mutex::new(subscriber),
        payload_size,
        guard: HandleGuard::new(&svc),
    }))
}

/// Destroy a subscriber.
/// # Safety
/// C-ABI: `sub` muss null sein oder ein Handle aus `anvil_sub_create` sein, das danach nicht mehr benutzt wird.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_sub_destroy(sub: *mut SubHandle) {
    if sub.is_null() {
        return;
    }
    drop(unsafe { Box::from_raw(sub) });
}

/// Receive the next sample, copy up to `size` bytes into `buf`.
/// Returns 0 if a sample was received, -1 if none available.
/// # Safety
/// C-ABI: `sub` muss ein lebendes Handle aus `anvil_sub_create` sein, `buf` muss auf `size` beschreibbare Bytes zeigen.
/// Null wird abgefangen; alles andere kann der Aufrufer nur selbst zusichern.
#[no_mangle]
pub unsafe extern "C" fn anvil_receive(
    sub: *mut SubHandle,
    buf: *mut c_void,
    size: usize,
) -> c_int {
    if sub.is_null() || buf.is_null() || size == 0 {
        return -1;
    }
    let h = unsafe { &*sub };
    let subscriber = h.guard.enter(&h.subscriber, "receive");
    let _leave = Leave(&h.guard);
    // SAFETY: custom-payload receive — for the FixedSize "Anvil" type the
    // publisher sends 1 element = payload_size bytes, so the marker slice length
    // IS the byte count. Mirrors Hearth's receive path.
    match unsafe { subscriber.receive_custom_payload() } {
        Ok(Some(sample)) => {
            let markers = sample.payload();
            let n = h.payload_size.min(size).min(markers.len());
            unsafe {
                ptr::copy_nonoverlapping(markers.as_ptr() as *const u8, buf as *mut u8, n);
            }
            0
        }
        _ => -1,
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod publish_size_tests {
    use super::*;
    use std::ffi::CString;

    /// Eine zu grosse Nutzlast wird ABGELEHNT, nicht abgeschnitten.
    ///
    /// Bis 2026-08-25 stand hier `size.min(dst.len())`: der Rest fiel still
    /// weg und `send()` meldete 0 = Erfolg. Dieser Test ist die Gegenprobe,
    /// die es damals nicht gab — er wird rot, sobald jemand das Abschneiden
    /// zurueckbaut.
    #[test]
    #[ignore = "needs a working iceoryx2 environment. Here \
                anvil_node_create fails with InternalError (foreign registry, \
                segments of the blacksmith user in /dev/shm). Run: \
                cargo test -p anvil -- --ignored"]
    fn oversized_publish_is_rejected_not_truncated() {
        anvil_set_debug(1); // sonst schweigt der Fehlerpfad
        let node_name = CString::new("anvil-test-oversize").unwrap();
        let node = unsafe { anvil_node_create(node_name.as_ptr()) };
        // NICHT ueberspringen und gruen melden. Ein Test, der besteht, ohne
        // etwas geprueft zu haben, ist schlimmer als keiner: er stellt eine
        // Zusicherung aus, die er nicht deckt. Genau deshalb traegt dieser
        // Test ein #[ignore] — er laeuft nur, wenn ihn jemand ausdruecklich
        // anfordert, und dann gibt er ein Urteil ab.
        assert!(
            !node.is_null(),
            "no iceoryx2 node — this test cannot verify anything in this \
             environment. Do NOT read a pass as proof."
        );
        let topic = CString::new("Anvil/test/oversize").unwrap();
        let publisher = unsafe { anvil_pub_create(node, topic.as_ptr(), 16) };
        assert!(
            !publisher.is_null(),
            "no publisher — nothing could be verified here"
        );

        let fits = [0u8; 16];
        let too_big = [0u8; 17];

        assert_eq!(
            unsafe { anvil_publish(publisher, fits.as_ptr() as *const c_void, fits.len()) },
            0,
            "a payload of exactly payload_size must be accepted"
        );
        assert_eq!(
            unsafe { anvil_publish(publisher, too_big.as_ptr() as *const c_void, too_big.len()) },
            -1,
            "a payload larger than payload_size must be REJECTED — silently \
             truncating it and reporting success is the bug this test guards"
        );

        unsafe { anvil_pub_destroy(publisher) };
        unsafe { anvil_node_destroy(node) };
    }
}

#[cfg(test)]
mod supervisor_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::thread::sleep;

    fn config_at(root: &std::path::Path) -> Config {
        // iceoryx2 joins its directories onto the root verbatim — the root
        // needs the trailing separator, as the default "/tmp/iceoryx2/" has.
        let with_slash = format!("{}/", root.to_str().unwrap());
        let mut cfg = Config::default();
        cfg.global
            .set_root_path(&Path::new(with_slash.as_bytes()).unwrap());
        // Own prefix too: the global management segment in /dev/shm is named
        // from the prefix, and the one of a running daemon (other user, 0700)
        // must never be touched by a test.
        cfg.global.prefix = FileName::new(b"iox2test_").unwrap();
        cfg
    }

    fn dead_nodes(cfg: &Config) -> usize {
        let mut dead = 0;
        let _ = Node::<IpcService>::list(cfg, |state| {
            if matches!(state, NodeState::Dead(_)) {
                dead += 1;
            }
            CallbackProgression::Continue
        });
        dead
    }

    /// The child half: hold a node under ANVIL_TEST_ROOT until killed.
    /// Run only by `a_killed_node_is_cleaned_up`.
    #[test]
    #[ignore = "child of a_killed_node_is_cleaned_up"]
    fn child_holds_a_node() {
        let Ok(root) = std::env::var("ANVIL_TEST_ROOT") else {
            return;
        };
        let cfg = config_at(std::path::Path::new(&root));
        anvil_set_log_level(3);
        let _node = NodeBuilder::new()
            .config(&cfg)
            .create::<IpcService>()
            .expect("child node");
        sleep(Duration::from_secs(30));
    }

    /// A PLC incarnation that dies leaves its node behind; the supervisor's
    /// verb removes it — and only it. Counter-check: before the cleanup
    /// iceoryx2 reports the node as DEAD, after it no dead node remains and
    /// the count says 1.
    #[test]
    fn a_killed_node_is_cleaned_up() {
        let root = std::env::temp_dir().join(format!("anvil-supervisor-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = config_at(&root);

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "supervisor_tests::child_holds_a_node",
                "--ignored",
            ])
            .env("ANVIL_TEST_ROOT", &root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");

        // Wait until the child's node exists (its details land under <root>/nodes).
        let nodes_dir = root.join("nodes");
        let mut seen = false;
        for _ in 0..100 {
            if nodes_dir.read_dir().map(|d| d.count() > 0).unwrap_or(false) {
                seen = true;
                break;
            }
            sleep(Duration::from_millis(50));
        }
        assert!(
            seen,
            "the child never registered a node under {}",
            nodes_dir.display()
        );
        assert_eq!(dead_nodes(&cfg), 0, "a living node is not dead");

        child.kill().expect("kill child");
        child.wait().expect("reap child");

        assert_eq!(
            dead_nodes(&cfg),
            1,
            "after SIGKILL iceoryx2 must see ONE dead node"
        );
        let (cleaned, failed) = cleanup_dead_nodes_with(&cfg, Duration::from_secs(2));
        assert_eq!((cleaned, failed), (1, 0));
        assert_eq!(dead_nodes(&cfg), 0, "the dead node's resources are gone");
        // Idempotent: nothing left to reap.
        assert_eq!(
            cleanup_dead_nodes_with(&cfg, Duration::from_secs(1)),
            (0, 0)
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod churn_tests {
    //! The PLC's sender against a subscriber that comes and goes — what
    //! happens on the plant when anvild replaces the tongs 2 s after a PLC
    //! start (#114). Runs in an isolated iceoryx2 namespace (own root, own
    //! prefix) so it never touches a running daemon.
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::Arc;
    use std::thread::sleep;

    const TOPIC: &[u8] = b"Anvil/Churn\0";
    const SIZE: usize = 32;

    /// Point THIS process's global iceoryx2 config at an isolated namespace.
    fn isolate(root: &std::path::Path) {
        let file = root.join("config.toml");
        std::fs::write(
            &file,
            format!(
                "[global]\nroot-path = \"{}/\"\nprefix = \"iox2churn_\"\n",
                root.display()
            ),
        )
        .unwrap();
        let fp = FilePath::new(file.to_str().unwrap().as_bytes()).unwrap();
        Config::setup_global_config_from_file(&fp).expect("isolated iceoryx2 config");
    }

    /// The tongs half: subscribe, read for a while, then leave — gracefully
    /// (ANVIL_CHURN_MODE=graceful, like a SIGTERM'd tongs) or by being killed.
    #[test]
    #[ignore = "child of a_publisher_survives_subscriber_churn"]
    fn child_subscribes() {
        let Ok(root) = std::env::var("ANVIL_TEST_ROOT") else {
            return;
        };
        isolate(std::path::Path::new(&root));
        let node = unsafe { anvil_node_create(b"tongs\0".as_ptr() as *const c_char) };
        assert!(!node.is_null());
        let sub = unsafe { anvil_sub_create(node, TOPIC.as_ptr() as *const c_char, SIZE) };
        assert!(!sub.is_null());
        let mut buf = [0u8; SIZE];
        let graceful = std::env::var("ANVIL_CHURN_MODE").as_deref() == Ok("graceful");
        let until = std::time::Instant::now() + Duration::from_millis(300);
        while std::time::Instant::now() < until {
            let _ = unsafe { anvil_receive(sub, buf.as_mut_ptr() as *mut c_void, SIZE) };
            sleep(Duration::from_millis(5));
        }
        if graceful {
            unsafe { anvil_sub_destroy(sub) };
            unsafe { anvil_node_destroy(node) };
            return;
        }
        sleep(Duration::from_secs(30)); // the parent kills us
    }

    struct SendPtr(*mut PubHandle);
    unsafe impl Send for SendPtr {}

    /// The PLC publishes every 20 ms while ten tongs come and go — five
    /// leaving gracefully, five killed. The publisher must survive all of it
    /// (on 09.09.2026 the real PLC died in anvil_publish with `index % 0`
    /// 2–4 s after the tongs were replaced).
    #[test]
    fn a_publisher_survives_subscriber_churn() {
        let root = std::env::temp_dir().join(format!("anvil-churn-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        isolate(&root);
        anvil_set_log_level(0);

        let node = unsafe { anvil_node_create(b"plc\0".as_ptr() as *const c_char) };
        assert!(!node.is_null(), "publisher node");
        let pub_ = unsafe { anvil_pub_create(node, TOPIC.as_ptr() as *const c_char, SIZE) };
        assert!(!pub_.is_null(), "publisher");

        let stop = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU32::new(0));
        let failed = Arc::new(AtomicU32::new(0));
        let publisher = {
            let (stop, sent, failed) = (stop.clone(), sent.clone(), failed.clone());
            let p = SendPtr(pub_);
            std::thread::spawn(move || {
                let p = p;
                let mut payload = [0u8; SIZE];
                let mut n: u32 = 0;
                while !stop.load(Ordering::Relaxed) {
                    n = n.wrapping_add(1);
                    payload[..4].copy_from_slice(&n.to_le_bytes());
                    if unsafe { anvil_publish(p.0, payload.as_ptr() as *const c_void, SIZE) } == 0 {
                        sent.fetch_add(1, Ordering::Relaxed);
                    } else {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    sleep(Duration::from_millis(20));
                }
            })
        };

        for round in 0..10 {
            let graceful = round % 2 == 0;
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "churn_tests::child_subscribes", "--ignored"])
                .env("ANVIL_TEST_ROOT", &root)
                .env(
                    "ANVIL_CHURN_MODE",
                    if graceful { "graceful" } else { "kill" },
                )
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn tongs");
            sleep(Duration::from_millis(450));
            if !graceful {
                child.kill().expect("kill tongs");
            }
            let status = child.wait().expect("reap tongs");
            if graceful {
                assert!(status.success(), "round {round}: the tongs child failed");
            }
            // Keep publishing into the gap before the next tongs appears.
            sleep(Duration::from_millis(150));
        }

        stop.store(true, Ordering::Relaxed);
        publisher
            .join()
            .expect("the publisher thread must not have died");
        let (s, f) = (sent.load(Ordering::Relaxed), failed.load(Ordering::Relaxed));
        assert!(
            s > 100,
            "the publisher hardly published: sent={s} failed={f}"
        );
        unsafe { anvil_pub_destroy(pub_) };
        unsafe { anvil_node_destroy(node) };
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod race_tests {
    //! Two IEC tasks, one device publisher: the PLC scheduler calls every
    //! bridge's output scan from EVERY task thread, so `anvil_publish` on
    //! the same handle runs on two threads at once (#114, 09.09.2026 —
    //! forgeiec_plc died in iceoryx2's `reclaim`/`allocate` under
    //! `AnvilDeviceBridge::onOutputScan`, SIGSEGV and SIGILL by turns).
    use super::*;
    use std::sync::Arc;
    use std::thread::sleep;

    struct SendPtr(*mut PubHandle);
    unsafe impl Send for SendPtr {}
    unsafe impl Sync for SendPtr {}

    fn isolate(root: &std::path::Path) {
        let file = root.join("config.toml");
        std::fs::write(
            &file,
            format!(
                "[global]\nroot-path = \"{}/\"\nprefix = \"iox2race_\"\n",
                root.display()
            ),
        )
        .unwrap();
        let fp = FilePath::new(file.to_str().unwrap().as_bytes()).unwrap();
        Config::setup_global_config_from_file(&fp).expect("isolated iceoryx2 config");
    }

    struct SendSub(*mut SubHandle);
    unsafe impl Send for SendSub {}
    unsafe impl Sync for SendSub {}

    /// Like the PLC's device bridge: seven device topics, each with a
    /// publisher (`Anvil/<dev>`) and a subscriber (`Anvil/<dev>/bridge`),
    /// scanned by a 20 ms task AND a 200 ms task — every scan publishes on
    /// all seven and receives from all seven. Fifteen seconds. The handles
    /// must survive that.
    #[test]
    fn the_device_bridge_survives_two_task_threads() {
        let root = std::env::temp_dir().join(format!("anvil-race-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        isolate(&root);
        anvil_set_log_level(0);
        let node = unsafe { anvil_node_create(b"plc\0".as_ptr() as *const c_char) };
        assert!(!node.is_null());
        let names = [
            "Johannisbeere",
            "Maibeere",
            "Schaltschrank",
            "Pfirsich",
            "Felsenbirne",
            "Stachelbeere",
            "Maulbeere",
        ];
        let sizes = [32usize, 10, 16, 32, 32, 32, 32];
        let mut pubs = Vec::new();
        let mut subs = Vec::new();
        for (n, sz) in names.iter().zip(sizes) {
            let t = std::ffi::CString::new(format!("Anvil/{n}")).unwrap();
            let b = std::ffi::CString::new(format!("Anvil/{n}/bridge")).unwrap();
            let p = unsafe { anvil_pub_create(node, t.as_ptr(), sz) };
            let s = unsafe { anvil_sub_create(node, b.as_ptr(), sz) };
            assert!(!p.is_null() && !s.is_null(), "{n}");
            pubs.push((SendPtr(p), sz));
            subs.push((SendSub(s), sz));
        }
        let pubs = Arc::new(pubs);
        let subs = Arc::new(subs);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Phase-locked like the scheduler: both tasks count periods from ONE
        // epoch, so the 20 ms and the 200 ms task fire together every tenth
        // cycle — the collision the PLC has forty times in eight seconds.
        // (Relative sleeps drift apart and hide it: that test was green.)
        let epoch = std::time::Instant::now();
        let task = |period_ms: u64| {
            let (pubs, subs, stop) = (pubs.clone(), subs.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 64];
                let mut n: u32 = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let due = epoch + Duration::from_millis(period_ms * u64::from(n));
                    let now = std::time::Instant::now();
                    if due > now {
                        sleep(due - now);
                    }
                    for (s, sz) in subs.iter() {
                        let _ = unsafe { anvil_receive(s.0, buf.as_mut_ptr() as *mut c_void, *sz) };
                    }
                    for (p, sz) in pubs.iter() {
                        let _ = unsafe { anvil_publish(p.0, buf.as_ptr() as *const c_void, *sz) };
                    }
                }
            })
        };
        let t0 = task(20);
        let t1 = task(200);
        sleep(Duration::from_secs(15));
        stop.store(true, Ordering::Relaxed);
        t0.join().expect("task0 thread");
        t1.join().expect("taskDiag thread");
        // The trace fires under exactly this pattern: at least one handle
        // saw a second thread waiting (phase-locked tasks collide every
        // tenth cycle). Counter-check below: a single thread sees none.
        let contentions: u64 = pubs
            .iter()
            .map(|(p, _)| unsafe { anvil_pub_contentions(p.0) })
            .sum::<u64>()
            + subs
                .iter()
                .map(|(s, _)| unsafe { anvil_sub_contentions(s.0) })
                .sum::<u64>();
        assert!(
            contentions > 0,
            "two phase-locked tasks must contend at least once"
        );
        for (p, _) in pubs.iter() {
            unsafe { anvil_pub_destroy(p.0) };
        }
        for (s, _) in subs.iter() {
            unsafe { anvil_sub_destroy(s.0) };
        }
        unsafe { anvil_node_destroy(node) };
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Counter-check: one thread publishing on one handle never contends —
    /// the trace must not cry wolf.
    #[test]
    fn a_single_caller_never_contends() {
        let root = std::env::temp_dir().join(format!("anvil-race1-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        isolate(&root);
        let node = unsafe { anvil_node_create(b"plc1\0".as_ptr() as *const c_char) };
        assert!(!node.is_null());
        let p = unsafe { anvil_pub_create(node, b"Anvil/Solo\0".as_ptr() as *const c_char, 8) };
        assert!(!p.is_null());
        let payload = [0u8; 8];
        for _ in 0..500 {
            let _ = unsafe { anvil_publish(p, payload.as_ptr() as *const c_void, 8) };
        }
        assert_eq!(unsafe { anvil_pub_contentions(p) }, 0);
        unsafe { anvil_pub_destroy(p) };
        unsafe { anvil_node_destroy(node) };
        let _ = std::fs::remove_dir_all(&root);
    }
}
