//! `sprited`: the Sprite host. It owns the encrypted store and the keys in
//! memory, and serves the app API and the MCP server over one HTTPS port.

pub mod api;
pub mod hub;
pub mod keeper;
pub mod lease;
pub mod mcp;
pub mod oauth;
pub mod push;
pub mod store;
pub mod update;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::Router;
use hub::Hub;

pub struct Config {
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    /// `host:port` that phones on the home network can reach, for the claim
    /// link. Empty when unknown: the app then asks for the address.
    pub advertised: String,
    /// `https://host[:port]` at which assistants in a provider's cloud reach
    /// this box. Empty: none can.
    pub public_url: String,
    /// Where to serve that public address from, as plain HTTP for a TLS
    /// front on the same machine (a tunnel or a reverse proxy). Only sign-in
    /// and MCP are served there, never the app API.
    pub public_listen: Option<SocketAddr>,
    /// The push relay that wakes phones, such as `https://push.example`.
    /// Empty: none, and a restarted box waits for someone to open the app.
    pub push_url: String,
    /// Where releases of `sprited` are fetched from. Empty: nowhere.
    pub update_url: String,
    /// The file of release keys this box trusts; it ships in the image.
    pub release_keys: PathBuf,
}

impl Config {
    /// A box with nothing but a data folder and an address to listen on.
    pub fn new(data_dir: impl Into<PathBuf>, listen: SocketAddr) -> Self {
        Config {
            data_dir: data_dir.into(),
            listen,
            advertised: String::new(),
            public_url: String::new(),
            public_listen: None,
            push_url: String::new(),
            update_url: String::new(),
            release_keys: PathBuf::from(DEFAULT_RELEASE_KEYS),
        }
    }

    pub fn from_env() -> Result<Self> {
        let var = |k: &str, default: &str| std::env::var(k).unwrap_or_else(|_| default.to_string());
        Ok(Config {
            data_dir: PathBuf::from(var("SPRITE_DATA", "/data")),
            listen: var("SPRITE_LISTEN", "0.0.0.0:8443")
                .parse()
                .context("SPRITE_LISTEN must be an address such as 0.0.0.0:8443")?,
            advertised: var("SPRITE_ADDR", ""),
            public_url: var("SPRITE_PUBLIC_URL", ""),
            public_listen: match var("SPRITE_PUBLIC_LISTEN", "").as_str() {
                "" => None,
                addr => Some(addr.parse().context("SPRITE_PUBLIC_LISTEN must be an address such as 0.0.0.0:8080")?),
            },
            push_url: var("SPRITE_PUSH_URL", ""),
            update_url: var("SPRITE_UPDATE_URL", ""),
            release_keys: PathBuf::from(var("SPRITE_RELEASE_KEYS", DEFAULT_RELEASE_KEYS)),
        })
    }
}

pub const DEFAULT_RELEASE_KEYS: &str = "/usr/lib/sprite/release.keys";

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds since 1970 as `2026-12-06T10:15:00Z`.
pub fn iso(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from a day count (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn app(hub: Arc<Hub>) -> Router {
    let mcp = Router::new()
        .route_service("/mcp", mcp::service(hub.clone()))
        .route_layer(axum::middleware::from_fn_with_state(hub.clone(), mcp::require_agent));
    api::router(hub).merge(mcp)
}

/// What the internet may reach: assistant sign-in and MCP, nothing else.
pub fn public_app(hub: Arc<Hub>) -> Router {
    let mcp = Router::new()
        .route_service("/mcp", mcp::service(hub.clone()))
        .route_layer(axum::middleware::from_fn_with_state(hub.clone(), mcp::require_agent));
    oauth::router(hub).merge(mcp)
}

fn print_claim(hub: &Hub) {
    let Some((code, link)) = hub.pending_claim() else {
        return;
    };
    let url = link.to_url();
    println!();
    println!("  This Sprite is not claimed yet.");
    println!("  Claim code: {code}   (valid for 24 hours; also in claim.txt)");
    println!("  Box key:    {}", sprite_proto::short_fingerprint(&hub.fingerprint));
    println!("  Link:       {url}");
    if let Ok(qr) = qrcode::QrCode::new(url.as_bytes()) {
        let art = qr.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build();
        println!("\n{art}\n");
    }
    println!("  In the Sprite app choose \"Set up a new box\" and scan this code, or type the claim code.");
    println!();
}

pub async fn run(config: Config) -> Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // Everything in the data folder is for this process alone.
    unsafe { libc::umask(0o077) };
    // The keys live in this process's memory: keep them out of core dumps.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
    let hub = Hub::open(&config, keeper::Keeper::from_env())?;
    println!("sprited {} starting; data in {}", update::running_version(), config.data_dir.display());
    print_claim(&hub);
    let kept_ok = hub.unlock_kept();
    if hub.claimed() {
        match hub.keys.lock().unwrap().len() {
            0 => println!("sprited: locked until a paired phone unlocks it."),
            n => println!("sprited: {n} person's data stayed open across the restart of sprited."),
        }
    }
    push::spawn(hub.clone());

    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(hub.cert_pem.clone().into_bytes(), hub.key_pem.clone().into_bytes())
        .await
        .context("load the box certificate")?;
    let handle = axum_server::Handle::new();
    tokio::spawn({
        let handle = handle.clone();
        async move {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            println!("sprited: stopping");
            handle.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
        }
    });
    match (config.public_listen, hub.public_url.is_empty()) {
        (Some(addr), false) => {
            println!("sprited: assistants sign in at {} (served from http://{addr})", hub.public_url);
            let (app, handle) = (public_app(hub.clone()), handle.clone());
            tokio::spawn(async move {
                if let Err(e) = axum_server::bind(addr).handle(handle).serve(app.into_make_service()).await {
                    eprintln!("sprited: the public listener stopped: {e}");
                }
            });
        }
        (None, true) => {}
        _ => println!("sprited: SPRITE_PUBLIC_URL and SPRITE_PUBLIC_LISTEN go together; the public address is off."),
    }
    println!("sprited: listening on https://{}", config.listen);
    tokio::spawn({
        let (hub, handle) = (hub.clone(), handle.clone());
        async move {
            // Tell sprite-init this version works: it is serving, and every
            // key kept across the swap still opens its data.
            if handle.listening().await.is_some() && kept_ok {
                if let Some(keeper) = &hub.keeper {
                    keeper.ready();
                }
            }
        }
    });
    axum_server::bind_rustls(config.listen, tls)
        .handle(handle)
        .serve(app(hub).into_make_service())
        .await
        .context("serve")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn iso_dates() {
        assert_eq!(super::iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::iso(1_796_552_100), "2026-12-06T10:15:00Z");
        assert_eq!(super::iso(951_782_400), "2000-02-29T00:00:00Z");
    }
}
