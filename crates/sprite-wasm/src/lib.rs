//! Runs connectors. A connector is a WebAssembly component built against
//! `wit/host.wit`. It has no files, no sockets and no clock but the ones
//! this host hands it, and every byte it sends or receives passes through
//! here, where it is checked against the connector's grants and counted.

#[cfg(feature = "standin")]
pub mod standin;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use bytes::BytesMut;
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

pub use sprite::host::items::Item;
pub use sprite::host::log::Level;
use sprite::host::{connection, http, items, log, plugins, secrets, state};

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

impl Runtime {
    pub fn new() -> anyhow::Result<Self> {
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
        secrets::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        state::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        log::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        plugins::add_to_linker::<_, SpriteHost>(&mut linker, |ctx| ctx).map_err(trap)?;
        Ok(Runtime {
            engine,
            linker: Arc::new(linker),
        })
    }

    /// Compile a component. This is the slow part; do it once.
    pub fn load(&self, wasm: &[u8]) -> anyhow::Result<Loaded> {
        Ok(Loaded {
            component: Component::new(&self.engine, wasm).map_err(trap)?,
        })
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

impl<T> connection::HostWithStore<T> for SpriteHost {
    async fn open(accessor: &Accessor<T, Self>, host: String, port: u16, outgoing: StreamReader<u8>) -> wasmtime::Result<Result<StreamReader<u8>, String>> {
        let (grants, ledger) = accessor.with(|mut access| {
            let ctx = access.get();
            (ctx.grants.clone(), ctx.ledger.clone())
        });
        let name = format!("{host}:{port}");
        if !grants.hosts.iter().any(|h| h.eq_ignore_ascii_case(&name)) {
            return Ok(Err(format!("this connector is not allowed to reach {name}")));
        }
        let (reader, writer) = match dial(&host, port, grants.plain).await {
            Ok(pair) => pair,
            Err(e) => return Ok(Err(format!("could not connect to {name}: {e}"))),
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

/// That a thing at home is where it should be: every address its name
/// has is on a home network.
async fn home_address(host: &str, port: u16) -> Result<(), String> {
    let found: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| format!("nothing called {host} was found on your network"))?
        .collect();
    if found.is_empty() {
        return Err(format!("nothing called {host} was found on your network"));
    }
    if !found.iter().all(|a| is_home(a.ip())) {
        return Err(format!("{host} is not on your home network; this plugin reaches it only there"));
    }
    Ok(())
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

async fn dial(host: &str, port: u16, plain: bool) -> std::io::Result<(Reader, Writer)> {
    let tcp = tokio::time::timeout(std::time::Duration::from_secs(20), tokio::net::TcpStream::connect((host, port)))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))??;
    tcp.set_nodelay(true).ok();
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
