//! Runs connectors. A connector is a WebAssembly component built against
//! `wit/host.wit`. It has no files, no sockets and no clock but the ones
//! this host hands it, and every byte it sends or receives passes through
//! here, where it is checked against the connector's grants and counted.

#[cfg(feature = "standin")]
pub mod standin;

use std::collections::HashMap;
#[cfg(feature = "test-hooks")]
use std::hash::{Hash, Hasher};
#[cfg(feature = "test-hooks")]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use bytes::BytesMut;
#[cfg(feature = "test-hooks")]
use sha2::Digest;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use wasmtime::component::{
    Accessor, Component, Destination, HasData, Linker, ResourceTable, Source, StreamConsumer, StreamProducer, StreamReader, StreamResult,
};
use wasmtime::{AsContextMut, Config, Engine, Store, StoreContextMut, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

wasmtime::component::bindgen!({
    path: "../../wit",
    world: "connector",
    imports: { default: trappable },
    exports: { default: async | store },
});

pub use sprite::host::files::Kept;
pub use sprite::host::items::Item;
pub use sprite::host::log::Level;
use sprite::host::{connection, files, http, items, log, plugins, secrets, state};

/// What a connector may do, from its manifest and the person's approval.
#[derive(Clone, Debug, Default)]
pub struct Grants {
    /// Hosts it may connect to, as `name:port`.
    pub hosts: Vec<String>,
    /// Item types it may write.
    pub writes: Vec<String>,
    /// Memory it may use, in bytes.
    pub memory: usize,
    /// The most it may take in one answer, in bytes; 0 for the usual.
    pub download: usize,
    /// For tests against a local stand-in: connect without TLS.
    pub plain: bool,
    /// Those of `hosts` that are things in the person's own home, such as
    /// a home hub: reached without TLS too, and only at an address on a
    /// home network.
    pub home: Vec<String>,
}

/// The box's side of a connector: where its items, state and log lines go.
pub trait Backend: Send + Sync + 'static {
    fn put(&self, kind: &str, items: Vec<Item>) -> Result<(), String>;
    /// Drop the items of this type whose ids are not listed.
    fn keep(&self, kind: &str, ids: Vec<String>) -> Result<(), String>;
    /// Take a file the connector hands over, and say what was made of it.
    /// May be slow, as reading a large PDF is: it is not run on the async side.
    fn file(&self, _name: &str, _body: Vec<u8>) -> Result<Kept, String> {
        Err("this box keeps no files from plugins".into())
    }
    fn secret(&self, name: &str) -> Option<String>;
    fn state_get(&self, key: &str) -> Option<String>;
    fn state_set(&self, key: &str, value: &str);
    fn log(&self, level: Level, text: &str);
    /// Have another plugin carry out an action, if this one may use it.
    fn call(&self, plugin: &str, _action: &str, _input: &str) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        let said = format!("this plugin is not set to use {plugin}");
        Box::pin(async move { Err(said) })
    }
}

/// Bytes that left the box and came back, per connector run.
#[derive(Default, Debug)]
pub struct Ledger {
    pub sent: AtomicU64,
    pub received: AtomicU64,
}

struct Ctx {
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
    grants: Grants,
    backend: Arc<dyn Backend>,
    ledger: Arc<Ledger>,
}

impl WasiView for Ctx {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// The engine that compiles and runs connectors. One per box.
#[derive(Clone)]
pub struct Runtime {
    engine: Engine,
    linker: Arc<Linker<Ctx>>,
    #[cfg(feature = "test-hooks")]
    cache_dir: Option<PathBuf>,
    #[cfg(feature = "test-hooks")]
    engine_key: String,
}

#[cfg(feature = "test-hooks")]
struct Sha256Hasher(sha2::Sha256);

#[cfg(feature = "test-hooks")]
impl Hasher for Sha256Hasher {
    fn finish(&self) -> u64 {
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

#[cfg(feature = "test-hooks")]
fn engine_key(engine: &Engine) -> String {
    let mut hasher = Sha256Hasher(sha2::Sha256::new());
    engine.precompile_compatibility_hash().hash(&mut hasher);
    let digest = hex::encode(hasher.0.finalize());
    digest[..16].to_string()
}

/// A compiled connector, ready to run any number of times.
#[derive(Clone)]
pub struct Loaded {
    component: Component,
}

fn trap(e: wasmtime::Error) -> anyhow::Error {
    anyhow::anyhow!("{e:#}")
}

struct SpriteHost;

impl HasData for SpriteHost {
    type Data<'a> = &'a mut Ctx;
}

#[cfg(feature = "test-hooks")]
const CACHE_MAGIC: &[u8; 4] = b"SCW1";
#[cfg(feature = "test-hooks")]
const CACHE_HEADER_LEN: usize = CACHE_MAGIC.len() + 32;

#[cfg(all(unix, feature = "test-hooks"))]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid() is a standard POSIX call with no preconditions.
    unsafe { geteuid() }
}

#[cfg(feature = "test-hooks")]
fn ensure_private_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            anyhow::bail!("wasm cache path {} is not a real directory", dir.display());
        }
        if meta.uid() != current_euid() {
            anyhow::bail!("wasm cache directory {} is not owned by the current user", dir.display());
        }
        if (meta.mode() & 0o077) != 0 {
            anyhow::bail!(
                "wasm cache directory {} must be owner-only (0700), found {:o}",
                dir.display(),
                meta.mode() & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            anyhow::bail!("wasm cache path {} is not a real directory", dir.display());
        }
    }
    Ok(())
}

#[cfg(feature = "test-hooks")]
fn cache_entry_digest(key: &str, payload: &[u8]) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    hasher.update(CACHE_MAGIC);
    hasher.update(key.as_bytes());
    hasher.update([0]);
    hasher.update(payload);
    hasher.finalize().into()
}

#[cfg(feature = "test-hooks")]
fn read_verified_cache(path: &std::path::Path, key: &str) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != current_euid() || (meta.mode() & 0o077) != 0 {
            return None;
        }
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < CACHE_HEADER_LEN || &bytes[..CACHE_MAGIC.len()] != CACHE_MAGIC {
        return None;
    }
    let stored = &bytes[CACHE_MAGIC.len()..CACHE_HEADER_LEN];
    let payload = &bytes[CACHE_HEADER_LEN..];
    if stored != cache_entry_digest(key, payload) {
        return None;
    }
    Some(bytes)
}

#[cfg(feature = "test-hooks")]
fn write_cache_entry(dir: &std::path::Path, path: &std::path::Path, key: &str, payload: &[u8]) {
    use std::io::Write;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{key}.{}.{seq}.tmp", std::process::id()));
    let digest = cache_entry_digest(key, payload);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts.open(&tmp).and_then(|mut file| {
        file.write_all(CACHE_MAGIC)?;
        file.write_all(&digest)?;
        file.write_all(payload)?;
        file.flush()
    });
    if written.is_err() || std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

impl Runtime {
    fn build_engine_and_linker() -> anyhow::Result<(Engine, Arc<Linker<Ctx>>)> {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        // Connectors mostly wait. Keep what each one reserves small.
        config.memory_reservation(16 << 20);
        config.memory_guard_size(64 << 10);
        config.memory_reservation_for_growth(1 << 20);
        let engine = Engine::new(&config).map_err(trap)?;
        let mut linker: Linker<Ctx> = Linker::new(&engine);
        // Rust's standard library asks for the WASI 0.2 basics (clocks,
        // random, an exit). The context they get has no files, no
        // arguments, no environment and no sockets.
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(trap)?;
        wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(trap)?;
        connection::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        http::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        items::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        files::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        secrets::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        state::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        log::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        plugins::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        Ok((engine, Arc::new(linker)))
    }

    pub fn new() -> anyhow::Result<Self> {
        #[cfg(feature = "test-hooks")]
        {
            Self::with_cache(None)
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            let (engine, linker) = Self::build_engine_and_linker()?;
            Ok(Runtime { engine, linker })
        }
    }

    /// Create a runtime that optionally caches compiled components on disk.
    ///
    /// `cache_dir`, when set, must be a private owner-only directory (`0700`
    /// on Unix) owned by the host or test runner that neither plugins nor API
    /// callers can write to: cached bytes are verified against a key-bound
    /// digest and loaded with [`Component::deserialize`].
    #[cfg(feature = "test-hooks")]
    pub fn with_cache(cache_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        if let Some(dir) = &cache_dir {
            ensure_private_dir(dir)?;
        }
        let (engine, linker) = Self::build_engine_and_linker()?;
        let engine_key = engine_key(&engine);
        Ok(Runtime {
            engine,
            linker,
            cache_dir,
            engine_key,
        })
    }

    /// Compile a component. This is the slow part; do it once. A component
    /// that asks for something this box does not offer, as one built for a
    /// newer box may, is refused here and not when it first runs.
    pub fn load(&self, wasm: &[u8]) -> anyhow::Result<Loaded> {
        #[cfg(feature = "test-hooks")]
        if let Some(dir) = &self.cache_dir {
            ensure_private_dir(dir)?;
            let wasm_hash = hex::encode(sha2::Sha256::digest(wasm));
            let key = format!("{}-{wasm_hash}", self.engine_key);
            let path = dir.join(format!("{key}.cwasm"));
            if let Some(bytes) = read_verified_cache(&path, &key) {
                // SAFETY: `dir` is verified owner-only (`0700` on Unix) and owned
                // by the current user, `bytes` was read once into memory and its
                // payload matched the SHA-256 digest bound to `key` (engine
                // compatibility hash + source wasm SHA-256), and we deserialize
                // those exact in-memory bytes.
                if let Ok(component) = unsafe { Component::deserialize(&self.engine, &bytes[CACHE_HEADER_LEN..]) } {
                    self.offered(&component)?;
                    return Ok(Loaded { component });
                }
            }
            let component = Component::new(&self.engine, wasm).map_err(trap)?;
            self.offered(&component)?;
            if let Ok(payload) = component.serialize() {
                write_cache_entry(dir, &path, &key, &payload);
            }
            return Ok(Loaded { component });
        }
        let component = Component::new(&self.engine, wasm).map_err(trap)?;
        self.offered(&component)?;
        Ok(Loaded { component })
    }

    /// Refuse a component that asks for something this box does not offer.
    fn offered(&self, component: &Component) -> anyhow::Result<()> {
        self.linker
            .instantiate_pre(component)
            .map_err(|e| anyhow::anyhow!("it needs something this box does not offer; the box may need an update first: {e:#}"))?;
        Ok(())
    }

    async fn start(&self, connector: &Loaded, grants: Grants, backend: Arc<dyn Backend>, ledger: Arc<Ledger>) -> anyhow::Result<(Store<Ctx>, Connector)> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(grants.memory.max(1 << 20))
            .instances(4)
            .tables(8)
            .memories(4)
            .build();
        let ctx = Ctx {
            wasi: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            limits,
            grants,
            backend,
            ledger,
        };
        let mut store = Store::new(&self.engine, ctx);
        store.limiter(|ctx| &mut ctx.limits);
        let world = Connector::instantiate_async(&mut store, &connector.component, &self.linker)
            .await
            .map_err(trap)?;
        Ok((store, world))
    }

    /// Run a connector until it returns. `Ok(Err(text))` is the connector
    /// saying it could not go on; `Err` is a trap or a broken grant.
    pub async fn run(&self, connector: &Loaded, grants: Grants, backend: Arc<dyn Backend>, ledger: Arc<Ledger>) -> anyhow::Result<Result<(), String>> {
        let (mut store, world) = self.start(connector, grants, backend, ledger).await?;
        store
            .run_concurrent(async |accessor| world.call_run(accessor).await)
            .await
            .map_err(trap)?
            .map_err(trap)
    }

    /// Have a connector carry out one of its actions, in an instance of
    /// its own. The caller has already settled whether it may.
    pub async fn act(
        &self,
        connector: &Loaded,
        grants: Grants,
        backend: Arc<dyn Backend>,
        ledger: Arc<Ledger>,
        name: &str,
        input: &str,
    ) -> anyhow::Result<Result<String, String>> {
        let (mut store, world) = self.start(connector, grants, backend, ledger).await?;
        let (name, input) = (name.to_string(), input.to_string());
        store
            .run_concurrent(async |accessor| world.call_act(accessor, name, input).await)
            .await
            .map_err(trap)?
            .map_err(trap)
    }
}

// ---- the connection a connector is handed ----

/// How a connection is made: with TLS, or without it to a thing at home.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Tls,
    Home,
}

/// The box's end of a connection a connector asks for, if it may have it.
async fn connect(grants: &Grants, way: Way, host: &str, port: u16) -> Result<(Reader, Writer), String> {
    let name = format!("{host}:{port}");
    let among = |list: &[String]| list.iter().any(|h| h.eq_ignore_ascii_case(&name));
    if !among(&grants.hosts) {
        return Err(format!("this connector is not allowed to reach {name}"));
    }
    let at_home = among(&grants.home);
    if way == Way::Home && !at_home {
        return Err(format!("{name} is not a thing at home; it is reached with TLS only"));
    }
    // Something at home is at a home network's address, wherever its name
    // leads, and the address that was checked is the one connected to.
    let to = if at_home && !grants.plain {
        home_address(host, port).await?
    } else {
        Vec::new()
    };
    dial(host, port, &to, way == Way::Home || grants.plain)
        .await
        .map_err(|e| format!("could not connect to {name}: {e}"))
}

impl SpriteHost {
    async fn hand_over<T>(
        accessor: &Accessor<T, Self>,
        way: Way,
        host: String,
        port: u16,
        outgoing: StreamReader<u8>,
    ) -> wasmtime::Result<Result<StreamReader<u8>, String>> {
        let (grants, ledger) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.grants.clone(), ctx.ledger.clone())
        });
        let (reader, writer) = match connect(&grants, way, &host, port).await {
            Ok(pair) => pair,
            Err(said) => return Ok(Err(said)),
        };
        accessor.with(|mut access| {
            outgoing.pipe(
                &mut access,
                Outgoing {
                    tx: writer,
                    flushing: false,
                    ledger: ledger.clone(),
                },
            )?;
            let incoming = StreamReader::new(&mut access, Incoming { rx: reader, ledger })?;
            Ok(Ok(incoming))
        })
    }
}

impl<T> connection::HostWithStore<T> for SpriteHost {
    async fn open(accessor: &Accessor<T, Self>, host: String, port: u16, outgoing: StreamReader<u8>) -> wasmtime::Result<Result<StreamReader<u8>, String>> {
        Self::hand_over(accessor, Way::Tls, host, port, outgoing).await
    }

    async fn open_home(
        accessor: &Accessor<T, Self>,
        host: String,
        port: u16,
        outgoing: StreamReader<u8>,
    ) -> wasmtime::Result<Result<StreamReader<u8>, String>> {
        Self::hand_over(accessor, Way::Home, host, port, outgoing).await
    }
}

impl connection::Host for Ctx {}

// ---- web requests ----

/// The most a connector may take in one response, unless the person
/// allowed it more.
const MAX_RESPONSE: usize = 8 << 20;

fn tls_config() -> std::io::Result<tokio_rustls::rustls::ClientConfig> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    Ok(tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_platform_verifier()
        .map_err(std::io::Error::other)?
        .with_no_client_auth())
}

/// The grant of a plugin that may reach any public website.
pub const ANYWHERE: &str = "*:443";

/// Whether an address is out on the internet: not this machine, a home or
/// office network, a link-local or carrier-shared range, or a multicast or
/// reserved one.
pub fn is_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (18..20).contains(&o[1])))
        }
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public(std::net::IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80
                    || first == 0x2001 && v6.segments()[1] == 0xdb8)
            }
        },
    }
}

/// Whether an address is on a home or office network: not this machine,
/// and not out on the internet.
pub fn is_home(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private(),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_private(),
            None => (v6.segments()[0] & 0xfe00) == 0xfc00,
        },
    }
}

/// Whether an address is in the range a VPN such as Tailscale gives its
/// devices (100.64.0.0/10). Some internet providers use the same range
/// for their customers, so such an address counts as the person's own
/// only when the box is seen to be on a VPN: see `on_vpn`.
pub fn is_vpn(ip: std::net::IpAddr) -> bool {
    let shared = |v4: std::net::Ipv4Addr| v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]);
    match ip {
        std::net::IpAddr::V4(v4) => shared(v4),
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(shared),
    }
}

/// Whether a resolver file names a VPN's own name server (Tailscale's),
/// which only a machine on that VPN is given.
pub fn names_vpn(resolv: &str) -> bool {
    resolv.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next() == Some("nameserver") && matches!(words.next(), Some("100.100.100.100" | "fd7a:115c:a1e0::53"))
    })
}

/// Whether the box is on a VPN that could lead to this address. Either
/// the box would itself speak to it from a VPN address, or, when it runs
/// in a container and sees only the container's network, the name
/// server it was handed is the VPN's own.
fn on_vpn(to: std::net::IpAddr) -> bool {
    let from_vpn = std::net::UdpSocket::bind(("0.0.0.0", 0))
        .and_then(|socket| {
            // Nothing is sent: this only asks which of the box's addresses would be used.
            socket.connect((to, 9))?;
            socket.local_addr()
        })
        .is_ok_and(|from| is_vpn(from.ip()));
    from_vpn || std::fs::read_to_string("/etc/resolv.conf").is_ok_and(|text| names_vpn(&text))
}

/// That a thing at home is where it should be: every address its name
/// has is on a home network, or on the VPN the box is on. Gives them.
async fn home_address(host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>, String> {
    let found: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| format!("nothing called {host} was found on your network"))?
        .collect();
    if found.is_empty() {
        return Err(format!("nothing called {host} was found on your network"));
    }
    for address in &found {
        let ip = address.ip();
        if is_home(ip) {
            continue;
        }
        if !is_vpn(ip) {
            return Err(format!("{host} is not on your home network or your VPN; this plugin reaches it only there"));
        }
        if !on_vpn(ip) {
            return Err(format!("{host} has a VPN address, but your box is not on a VPN"));
        }
    }
    Ok(found)
}

/// Where a website is, if every address it has is a public one.
async fn public_address(host: &str) -> Result<std::net::SocketAddr, String> {
    let found: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, 443))
        .await
        .map_err(|_| format!("there is no website called {host}"))?
        .collect();
    match found.first() {
        Some(first) if found.iter().all(|a| is_public(a.ip())) => Ok(*first),
        Some(_) => Err(format!("{host} is not a public website; this plugin reaches only those")),
        None => Err(format!("there is no website called {host}")),
    }
}

fn web_client_for(host: &str, address: std::net::SocketAddr) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .use_preconfigured_tls(tls_config().map_err(|e| e.to_string())?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .user_agent("sprite-connector")
        .resolve(host, address)
        .build()
        .map_err(|e| e.to_string())
}

fn web_client() -> Result<reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .use_preconfigured_tls(tls_config().map_err(|e| e.to_string())?)
                // A redirect could lead to a host the connector was not granted.
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(30))
                .user_agent("sprite-connector")
                .build()
                .map_err(|e| e.to_string())
        })
        .clone()
}

impl<T> http::HostWithStore<T> for SpriteHost {
    async fn fetch(accessor: &Accessor<T, Self>, req: http::Request) -> wasmtime::Result<Result<http::Response, String>> {
        let (grants, ledger) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.grants.clone(), ctx.ledger.clone())
        });
        let Ok(url) = reqwest::Url::parse(&req.url) else {
            return Ok(Err("that is not a web address".into()));
        };
        let secure = url.scheme() == "https";
        let name = format!("{}:{}", url.host_str().unwrap_or(""), url.port_or_known_default().unwrap_or(443));
        let at_home = grants.home.iter().any(|h| h.eq_ignore_ascii_case(&name));
        if !secure && !((grants.plain || at_home) && url.scheme() == "http") {
            return Ok(Err("connectors make https requests only".into()));
        }
        // Something at home is at a home network's address, wherever its name leads.
        if at_home
            && !grants.plain
            && let Err(said) = home_address(url.host_str().unwrap_or(""), url.port_or_known_default().unwrap_or(80)).await
        {
            return Ok(Err(said));
        }
        let named = grants.hosts.iter().any(|h| h.eq_ignore_ascii_case(&name));
        // A plugin granted the web at large reaches public https sites
        // only: never this machine, or the network it is on.
        let mut pinned = None;
        if !named {
            if !(secure && grants.hosts.iter().any(|h| h == ANYWHERE) && name.ends_with(":443")) {
                return Ok(Err(format!("this connector is not allowed to reach {name}")));
            }
            match public_address(url.host_str().unwrap_or("")).await {
                Ok(address) => pinned = Some(address),
                Err(said) => return Ok(Err(said)),
            }
        }
        let Ok(method) = reqwest::Method::from_bytes(req.method.to_ascii_uppercase().as_bytes()) else {
            return Ok(Err(format!("{} is not a request method", req.method)));
        };
        let client = match pinned {
            // The address that was checked is the one connected to.
            Some(address) => web_client_for(url.host_str().unwrap_or(""), address),
            None => web_client(),
        };
        let client = match client {
            Ok(client) => client,
            Err(e) => return Ok(Err(format!("the box cannot make web requests: {e}"))),
        };
        let mut ask = client.request(method, url);
        for (key, value) in &req.headers {
            ask = ask.header(key, value);
        }
        let sent = req.body.as_ref().map(|b| b.len()).unwrap_or(0) + req.url.len();
        if let Some(body) = req.body {
            ask = ask.body(body);
        }
        ledger.sent.fetch_add(sent as u64, Ordering::Relaxed);
        let most = grants.download.max(MAX_RESPONSE);
        // A bigger download is given longer: four more seconds a megabyte.
        if most > MAX_RESPONSE {
            ask = ask.timeout(std::time::Duration::from_secs(30 + 4 * ((most - MAX_RESPONSE) >> 20) as u64));
        }
        let mut answer = match ask.send().await {
            Ok(answer) => answer,
            Err(e) => return Ok(Err(format!("could not reach {name}: {}", e.without_url()))),
        };
        let status = answer.status().as_u16();
        let headers = answer
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let mut body = Vec::new();
        loop {
            match answer.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() + chunk.len() > most {
                        return Ok(Err(format!("{name} sent more than this plugin may take in one answer ({} MB)", most >> 20)));
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => return Ok(Err(format!("the answer from {name} broke off: {}", e.without_url()))),
            }
        }
        ledger.received.fetch_add(body.len() as u64, Ordering::Relaxed);
        Ok(Ok(http::Response { status, headers, body }))
    }
}

impl http::Host for Ctx {}

type Reader = Pin<Box<dyn AsyncRead + Send + Sync>>;
type Writer = Pin<Box<dyn AsyncWrite + Send + Sync>>;

/// Connect to `to` if addresses are given, else to wherever the name leads.
async fn dial(host: &str, port: u16, to: &[std::net::SocketAddr], plain: bool) -> std::io::Result<(Reader, Writer)> {
    let connecting = async {
        if to.is_empty() {
            tokio::net::TcpStream::connect((host, port)).await
        } else {
            tokio::net::TcpStream::connect(to).await
        }
    };
    let tcp = tokio::time::timeout(std::time::Duration::from_secs(20), connecting)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))??;
    tcp.set_nodelay(true).ok();
    // A connection that only listens would never notice that the other
    // side is gone, as after a power cut: ask now and then.
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(std::time::Duration::from_secs(60))
        .with_interval(std::time::Duration::from_secs(20));
    socket2::SockRef::from(&tcp).set_tcp_keepalive(&keepalive).ok();
    if plain {
        let (r, w) = tokio::io::split(tcp);
        return Ok((Box::pin(r), Box::pin(w)));
    }
    let config = tls_config()?;
    let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.to_string()).map_err(std::io::Error::other)?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await?;
    let (r, w) = tokio::io::split(tls);
    Ok((Box::pin(r), Box::pin(w)))
}

struct Incoming {
    rx: Reader,
    ledger: Arc<Ledger>,
}

impl<D> StreamProducer<D> for Incoming {
    type Item = u8;
    type Buffer = BytesMut;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, D>,
        dst: Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if dst.remaining(store.as_context_mut())? == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        let mut dst = dst.as_direct(store, 8192);
        let mut buf = ReadBuf::new(dst.remaining()?);
        match self.rx.as_mut().poll_read(cx, &mut buf) {
            Poll::Ready(Ok(())) if buf.filled().is_empty() => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Ready(Ok(())) => {
                let n = buf.filled().len();
                dst.mark_written(n);
                self.ledger.received.fetch_add(n as u64, Ordering::Relaxed);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Err(_)) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct Outgoing {
    tx: Writer,
    flushing: bool,
    ledger: Arc<Ledger>,
}

impl Outgoing {
    fn flush(&mut self, cx: &mut Context<'_>, finish: bool) -> Poll<wasmtime::Result<StreamResult>> {
        match self.tx.as_mut().poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.flushing = false;
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Err(_)) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => {
                self.flushing = false;
                Poll::Ready(Ok(StreamResult::Cancelled))
            }
            Poll::Pending => {
                self.flushing = true;
                Poll::Pending
            }
        }
    }
}

impl<D> StreamConsumer<D> for Outgoing {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<D>,
        src: Source<Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if self.flushing {
            return self.flush(cx, finish);
        }
        let mut src = src.as_direct(store);
        let buf = src.remaining()?;
        if buf.is_empty() {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.tx.as_mut().poll_write(cx, buf) {
            Poll::Ready(Ok(0)) | Poll::Ready(Err(_)) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Ready(Ok(n)) => {
                src.mark_read(n);
                self.ledger.sent.fetch_add(n as u64, Ordering::Relaxed);
                self.flush(cx, finish)
            }
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

// ---- items, secrets, state, log ----

impl<T> items::HostWithStore<T> for SpriteHost {
    async fn put(accessor: &Accessor<T, Self>, kind: String, items: Vec<Item>) -> wasmtime::Result<Result<(), String>> {
        let (allowed, backend) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.grants.writes.contains(&kind), ctx.backend.clone())
        });
        if !allowed {
            return Ok(Err(format!("this connector is not allowed to write {kind} items")));
        }
        Ok(backend.put(&kind, items))
    }

    async fn keep(accessor: &Accessor<T, Self>, kind: String, ids: Vec<String>) -> wasmtime::Result<Result<(), String>> {
        let (allowed, backend) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.grants.writes.contains(&kind), ctx.backend.clone())
        });
        if !allowed {
            return Ok(Err(format!("this connector is not allowed to write {kind} items")));
        }
        Ok(backend.keep(&kind, ids))
    }
}

impl items::Host for Ctx {}

/// The most one file a connector hands over may be, in bytes.
pub const FILE_MOST: usize = 8 * 1024 * 1024;

impl<T> files::HostWithStore<T> for SpriteHost {
    async fn put(accessor: &Accessor<T, Self>, name: String, body: Vec<u8>) -> wasmtime::Result<Result<Kept, String>> {
        let (allowed, backend) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.grants.writes.iter().any(|kind| kind == "file" || kind == "picture"), ctx.backend.clone())
        });
        if !allowed {
            return Ok(Err("this connector is not allowed to hand over files".into()));
        }
        if body.len() > FILE_MOST {
            return Ok(Err(format!("{name} is larger than the {} MB a file may be", FILE_MOST >> 20)));
        }
        // Reading a file can take seconds: off the async side.
        let kept = tokio::task::spawn_blocking(move || backend.file(&name, body)).await;
        Ok(kept.unwrap_or_else(|_| Err("the box could not read that file".into())))
    }
}

impl files::Host for Ctx {}

impl<T> plugins::HostWithStore<T> for SpriteHost {
    async fn call(accessor: &Accessor<T, Self>, plugin: String, action: String, input: String) -> wasmtime::Result<Result<String, String>> {
        let backend = accessor.with(|mut access| access.get().backend.clone());
        Ok(backend.call(&plugin, &action, &input).await)
    }
}

impl plugins::Host for Ctx {}

impl secrets::Host for Ctx {
    fn get(&mut self, name: String) -> wasmtime::Result<Option<String>> {
        Ok(self.backend.secret(&name))
    }
}

impl state::Host for Ctx {
    fn get(&mut self, key: String) -> wasmtime::Result<Option<String>> {
        Ok(self.backend.state_get(&key))
    }

    fn set(&mut self, key: String, value: String) -> wasmtime::Result<()> {
        self.backend.state_set(&key, &value);
        Ok(())
    }
}

impl log::Host for Ctx {
    fn write(&mut self, level: Level, text: String) -> wasmtime::Result<()> {
        self.backend.log(level, &text);
        Ok(())
    }
}

/// A backend that keeps everything in memory, for tests and trials.
#[derive(Default)]
pub struct MemoryBackend {
    pub secrets: HashMap<String, String>,
    pub state: std::sync::Mutex<HashMap<String, String>>,
    pub items: std::sync::Mutex<Vec<(String, Item)>>,
    /// The files handed over: each one's name and bytes.
    pub files: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
    pub log: std::sync::Mutex<Vec<String>>,
    pub changed: tokio::sync::Notify,
}

impl Backend for MemoryBackend {
    fn put(&self, kind: &str, items: Vec<Item>) -> Result<(), String> {
        self.items.lock().unwrap().extend(items.into_iter().map(|i| (kind.to_string(), i)));
        self.changed.notify_waiters();
        Ok(())
    }

    fn keep(&self, kind: &str, ids: Vec<String>) -> Result<(), String> {
        self.items.lock().unwrap().retain(|(k, item)| k != kind || ids.contains(&item.id));
        Ok(())
    }

    fn file(&self, name: &str, body: Vec<u8>) -> Result<Kept, String> {
        let mut files = self.files.lock().unwrap();
        files.push((name.to_string(), body));
        Ok(Kept {
            id: format!("file-{}", files.len()),
            kind: name.rsplit_once('.').map(|(_, e)| e.to_uppercase()).unwrap_or("file".into()),
            about: String::new(),
        })
    }

    fn secret(&self, name: &str) -> Option<String> {
        self.secrets.get(name).cloned()
    }

    fn state_get(&self, key: &str) -> Option<String> {
        self.state.lock().unwrap().get(key).cloned()
    }

    fn state_set(&self, key: &str, value: &str) {
        self.state.lock().unwrap().insert(key.to_string(), value.to_string());
    }

    fn log(&self, _level: Level, text: &str) {
        self.log.lock().unwrap().push(text.to_string());
    }
}

#[cfg(test)]
mod home_tests {
    use sha2::Digest;

    use super::{is_home, is_vpn, names_vpn};

    #[test]
    fn a_home_network_and_a_vpn_are_told_apart() {
        let home = |ip: &str| is_home(ip.parse().unwrap());
        let vpn = |ip: &str| is_vpn(ip.parse().unwrap());
        // Home and office networks, and a VPN's IPv6 addresses.
        assert!(home("192.168.1.20") && home("10.0.0.5") && home("172.16.4.1") && home("fd7a:115c:a1e0::1"));
        // A VPN's own range, such as Tailscale's: not home by itself.
        assert!(vpn("100.64.0.1") && vpn("100.127.255.254") && !home("100.64.0.1"));
        // Just outside that range, this machine, and the internet.
        for ip in ["100.63.255.255", "100.128.0.1", "127.0.0.1", "::1", "192.0.2.1", "2001:db8::1"] {
            assert!(!home(ip) && !vpn(ip), "{ip}");
        }
    }

    #[tokio::test]
    async fn without_tls_only_a_thing_at_home_is_reached() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let here = format!("127.0.0.1:{port}");
        let grants = |home: bool, plain: bool| super::Grants {
            hosts: vec![here.clone()],
            home: if home { vec![here.clone()] } else { Vec::new() },
            plain,
            ..Default::default()
        };
        let said = async |g: super::Grants, port: u16| super::connect(&g, super::Way::Home, "127.0.0.1", port).await.err();
        // A host the manifest does not call a thing at home, one it does not
        // name at all, and one that is not at a home network's address.
        assert!(said(grants(false, false), port).await.unwrap().contains("not a thing at home"));
        assert!(said(grants(true, false), port.wrapping_add(1)).await.unwrap().contains("not allowed"));
        assert!(said(grants(true, false), port).await.is_some());
        assert_eq!(said(grants(true, true), port).await, None);
    }

    #[test]
    fn a_vpn_is_seen_by_its_name_server() {
        assert!(names_vpn("# made by a VPN\nnameserver 100.100.100.100\nsearch example.ts.net\n"));
        assert!(names_vpn("nameserver fd7a:115c:a1e0::53\n"));
        assert!(!names_vpn("nameserver 192.168.1.1\n# nameserver 100.100.100.100\n"));
    }

    #[test]
    fn compiled_component_cache_reuses_and_recovers() {
        // Minimal empty WebAssembly component: magic + component version/layer.
        const EMPTY_COMPONENT: &[u8] = b"\0asm\x0d\x00\x01\x00";
        let dir = std::env::temp_dir().join(format!("sprite-wasm-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rt = super::Runtime::with_cache(Some(dir.clone())).unwrap();
        // First load compiles and writes one owner-only .cwasm entry.
        rt.load(EMPTY_COMPONENT).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::symlink_metadata(&dir).unwrap().mode() & 0o777, 0o700);
        }
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "cwasm"))
            .collect();
        assert_eq!(entries.len(), 1);
        let cached = entries[0].path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::symlink_metadata(&cached).unwrap().mode() & 0o777, 0o600);
        }
        let valid_bytes = std::fs::read(&cached).unwrap();
        // Second load hits the cache.
        rt.load(EMPTY_COMPONENT).unwrap();
        // A damaged payload (single flipped bit) fails digest verification and is rebuilt.
        let mut damaged = valid_bytes.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 0xff;
        std::fs::write(&cached, &damaged).unwrap();
        rt.load(EMPTY_COMPONENT).unwrap();
        assert_eq!(std::fs::read(&cached).unwrap(), valid_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compiled_component_cache_rejects_swapped_entry() {
        const COMP_A: &[u8] = b"\0asm\x0d\x00\x01\x00";
        // Second distinct valid component (empty component + 1-byte custom section "a").
        const COMP_B: &[u8] = b"\0asm\x0d\x00\x01\x00\x00\x02\x01a";
        let dir = std::env::temp_dir().join(format!("sprite-wasm-cache-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rt = super::Runtime::with_cache(Some(dir.clone())).unwrap();
        rt.load(COMP_A).unwrap();
        rt.load(COMP_B).unwrap();

        let key_a = format!("{}-{}", rt.engine_key, hex::encode(sha2::Sha256::digest(COMP_A)));
        let key_b = format!("{}-{}", rt.engine_key, hex::encode(sha2::Sha256::digest(COMP_B)));
        let path_a = dir.join(format!("{key_a}.cwasm"));
        let path_b = dir.join(format!("{key_b}.cwasm"));
        let bytes_a = std::fs::read(&path_a).unwrap();
        let bytes_b = std::fs::read(&path_b).unwrap();
        assert_ne!(bytes_a, bytes_b);

        // Swap A's valid cached entry into B's filename: digest is bound to A's key, so B must rebuild.
        std::fs::write(&path_b, &bytes_a).unwrap();
        rt.load(COMP_B).unwrap();
        assert_eq!(std::fs::read(&path_b).unwrap(), bytes_b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn compiled_component_cache_refuses_non_private_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sprite-wasm-cache-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Refused at runtime creation when directory is group/other accessible.
        assert!(super::Runtime::with_cache(Some(dir.clone())).is_err());

        // Also refused on load if permissions are widened after creation.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let rt = super::Runtime::with_cache(Some(dir.clone())).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(rt.load(b"\0asm\x0d\x00\x01\x00").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
