//! A box started as a real process on a temporary data folder, a stand-in
//! phone that speaks `/v1/` with a pinned certificate and signed requests,
//! and an MCP client for an agent.

pub mod cloud;
pub mod voice;

use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sprite_proto::*;

pub struct BoxProc {
    child: Child,
    pub dir: PathBuf,
    pub addr: SocketAddr,
}

impl BoxProc {
    /// `sprited` is the path of the binary to run.
    pub async fn start(sprited: &str, dir: &Path) -> Self {
        Self::start_with(sprited, dir, &[]).await
    }

    /// Start with extra environment variables, such as a public address.
    pub async fn start_with(sprited: &str, dir: &Path, env: &[(&str, String)]) -> Self {
        Self::start_on(sprited, dir, &test_listener(), None, env).await
    }

    /// Start the way the container does: `sprite-init` first, which runs
    /// `sprited`, keeps its keys and installs releases. Both binaries sit
    /// side by side in the build folder.
    pub async fn start_init(sprited: &str, dir: &Path, socket: &TcpListener, env: &[(&str, String)]) -> Self {
        let init = sibling(sprited, "sprite-init");
        let mut full = vec![("SPRITE_SPRITED", sprited.to_string()), (sprite_init::TEST_READY_MS_ENV, "2000".to_string())];
        full.extend_from_slice(env);
        Self::start_on(init.to_str().unwrap(), dir, socket, None, &full).await
    }

    /// Start on a chosen address, so a restart comes back where it was.
    pub async fn start_on(program: &str, dir: &Path, socket: &TcpListener, public: Option<&TcpListener>, env: &[(&str, String)]) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let addr = socket.local_addr().unwrap();
        let mut command = Command::new(program);
        inherit(&mut command, "SPRITE_LISTEN_FD", socket);
        if let Some(http) = public {
            command.env("SPRITE_PUBLIC_LISTEN", http.local_addr().unwrap().to_string());
            inherit(&mut command, "SPRITE_PUBLIC_LISTEN_FD", http);
        }
        let child = command
            .env("SPRITE_DATA", dir)
            .env("SPRITE_LISTEN", addr.to_string())
            .env("SPRITE_ADDR", addr.to_string())
            // Tests never read the real index of plugins.
            .env("SPRITE_PLUGIN_INDEX", "")
            // Share compiled wasm components across tests and keep test-only waits short.
            .env("SPRITE_TEST_WASM_CACHE", wasm_cache(program))
            .env("SPRITE_TEST_SOURCES_MS", "100")
            .env("SPRITE_TEST_SHUTDOWN_MS", "200")
            .envs(env.iter().map(|(k, v)| (k.to_string(), v.clone())))
            .stdout(Stdio::null())
            .spawn()
            .expect("start sprited");
        let me = BoxProc {
            child,
            dir: dir.to_path_buf(),
            addr,
        };
        wait_until_up(addr).await;
        me
    }

    /// Stop the process the way a host shutdown would.
    pub fn stop(mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
    }

    pub fn claim_link(&self) -> ClaimLink {
        let text = std::fs::read_to_string(self.dir.join("claim.txt")).expect("claim.txt");
        ClaimLink::parse(text.lines().nth(1).expect("link line")).expect("claim link")
    }
}

impl Drop for BoxProc {
    fn drop(&mut self) {
        // Ask first: `sprite-init` then takes its `sprited` down with it.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        for _ in 0..60 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Keep this socket across restarts so no other test can take its port.
pub fn test_listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

/// Reserve a loopback port without listening, for connection-refused tests.
pub fn non_listening_socket() -> tokio::net::TcpSocket {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket
}

/// Clear close-on-exec only in this child. Concurrent spawns must never
/// inherit another test's socket. sprite-init passes it on to each daemon.
fn inherit(command: &mut Command, name: &str, socket: &TcpListener) {
    let fd = socket.as_raw_fd();
    command.env(name, fd.to_string());
    // SAFETY: fcntl is async-signal-safe and the socket outlives spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Shared disk cache for compiled WebAssembly components inside the build
/// folder (`target/wasm-cache`), reused across tests and runs.
pub fn wasm_cache(program: &str) -> PathBuf {
    Path::new(program)
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new("target"))
        .join("wasm-cache")
}

/// Another binary of this workspace, next to `sprited` in the build folder.
pub fn sibling(sprited: &str, name: &str) -> PathBuf {
    let path = Path::new(sprited).parent().expect("a build folder").join(name);
    assert!(path.exists(), "{} is not built; run `cargo build --workspace` first", path.display());
    path
}

pub async fn wait_until_up(addr: SocketAddr) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
    // A bound socket can queue the probe even if the child fails before accept.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if probe
            .get(format!("https://{addr}/v1/info"))
            .timeout(Duration::from_secs(1))
            .send()
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("sprited did not start");
}

/// An HTTP client that trusts only this box's certificate.
pub fn pinned_client(addr: SocketAddr, cert_pem: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(cert_pem.as_bytes()).unwrap()])
        .resolve(TLS_NAME, addr)
        .build()
        .unwrap()
}

pub struct Phone {
    pub http: reqwest::Client,
    pub base: String,
    pub key: DeviceKey,
    pub device_id: String,
    pub person_id: String,
    pub data_key: String,
    pub household_key: String,
    /// The lease keys this phone holds, newest first.
    pub lease_keys: Vec<String>,
}

impl Phone {
    /// Check the box's certificate against the fingerprint in the claim
    /// link, pin it, and claim the box.
    pub async fn claim(addr: SocketAddr, link: &ClaimLink, person: &str) -> Self {
        let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
        let info: Info = probe.get(format!("https://{addr}/v1/info")).send().await.unwrap().json().await.unwrap();
        let der = sprited::hub::pem_to_der(&info.cert_pem).unwrap();
        assert_eq!(sha256_hex(&der), link.fingerprint, "the certificate matches the claim link");
        assert!(!info.claimed);

        let http = pinned_client(addr, &info.cert_pem);
        let base = format!("https://{TLS_NAME}:{}", addr.port());
        let key = DeviceKey::generate();
        let req = ClaimRequest {
            code: link.code.clone(),
            person_name: person.into(),
            device_name: "Test phone".into(),
            device_key: key.public_b64(),
            person_key: String::new(),
        };
        let resp = http.post(format!("{base}/v1/claim")).json(&req).send().await.unwrap();
        assert_eq!(resp.status(), 200, "claim");
        let done: ClaimResponse = resp.json().await.unwrap();
        Phone {
            http,
            base,
            key,
            device_id: done.device_id,
            person_id: done.person_id,
            data_key: done.data_key,
            household_key: done.household_key,
            lease_keys: Vec::new(),
        }
    }

    /// A device the box let in with these keys, as when it was restored.
    pub fn with(addr: SocketAddr, cert_pem: &str, key: DeviceKey, done: &ClaimResponse) -> Self {
        Phone {
            http: pinned_client(addr, cert_pem),
            base: format!("https://{TLS_NAME}:{}", addr.port()),
            key,
            device_id: done.device_id.clone(),
            person_id: done.person_id.clone(),
            data_key: done.data_key.clone(),
            household_key: done.household_key.clone(),
            lease_keys: Vec::new(),
        }
    }

    /// One more device, joining with a code typed in beside the box's
    /// address: it has no certificate hash, so the code proves the box. The
    /// status and the box's answer when it is refused.
    pub async fn join(addr: SocketAddr, code: &str, name: &str) -> Result<Self, (u16, Value)> {
        let probe = reqwest::Client::builder().danger_accept_invalid_certs(true).build().unwrap();
        let info: Info = probe.get(format!("https://{addr}/v1/info")).send().await.unwrap().json().await.unwrap();
        let fingerprint = sha256_hex(&sprited::hub::pem_to_der(&info.cert_pem).unwrap());
        let key = DeviceKey::generate();
        let req = EnrolRequest {
            device_key: key.public_b64(),
            device_name: name.into(),
            proof: join_proof(code, "device", &fingerprint, &key.public_b64()),
            ..Default::default()
        };
        let (phone, done) = Self::enrolled(addr, &info.cert_pem, key, &req).await?;
        assert!(
            join_proof_is(code, "box", &fingerprint, &phone.key.public_b64(), &done.proof),
            "the box proves it holds the code before its certificate is trusted"
        );
        Ok(phone)
    }

    /// One more device, let in by the person key from a synced keychain.
    pub async fn join_with_person_key(
        addr: SocketAddr,
        cert_pem: &str,
        box_id: &str,
        person_id: &str,
        person_key: &DeviceKey,
        name: &str,
    ) -> Result<Self, (u16, Value)> {
        let key = DeviceKey::generate();
        let time = sprited::now();
        let req = EnrolRequest {
            device_key: key.public_b64(),
            device_name: name.into(),
            person_id: person_id.into(),
            time,
            signature: person_key.sign_message(&enrol_message(box_id, person_id, &key.public_b64(), name, time)),
            ..Default::default()
        };
        Ok(Self::enrolled(addr, cert_pem, key, &req).await?.0)
    }

    async fn enrolled(addr: SocketAddr, cert_pem: &str, key: DeviceKey, req: &EnrolRequest) -> Result<(Self, EnrolResponse), (u16, Value)> {
        let http = pinned_client(addr, cert_pem);
        let base = format!("https://{TLS_NAME}:{}", addr.port());
        let resp = http.post(format!("{base}/v1/enrol")).json(req).send().await.unwrap();
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if status != 200 {
            return Err((status, body));
        }
        let done: EnrolResponse = serde_json::from_value(body).unwrap();
        let keys = done.keys.clone();
        let phone = Phone {
            http,
            base,
            key,
            device_id: done.device_id.clone(),
            person_id: done.person_id.clone(),
            data_key: keys.as_ref().map(|k| k.data_key.clone()).unwrap_or_default(),
            household_key: keys.map(|k| k.household_key).unwrap_or_default(),
            lease_keys: Vec::new(),
        };
        Ok((phone, done))
    }

    /// Fetch the keys the box did not hand over when this device joined:
    /// its data was locked then, or the device waited to be allowed. The
    /// answer's status when the box does not give them.
    pub async fn fetch_keys(&mut self) -> Result<(), (u16, Value)> {
        let (status, body) = self.send("GET", "/v1/keys", None).await;
        if status != 200 {
            return Err((status, body));
        }
        let keys: DeviceKeys = serde_json::from_value(body).unwrap();
        self.data_key = keys.data_key;
        self.household_key = keys.household_key;
        Ok(())
    }

    /// The same phone, talking to the box at the address it restarted on.
    pub fn at(self, addr: SocketAddr, cert_pem: &str) -> Self {
        Phone {
            http: pinned_client(addr, cert_pem),
            base: format!("https://{TLS_NAME}:{}", addr.port()),
            ..self
        }
    }

    /// Like `send`, but a box that is not answering is `None`, not a panic.
    pub async fn try_send(&self, method: &str, path: &str, body: Option<Value>) -> Option<(u16, Value)> {
        let bytes = body.map(|b| serde_json::to_vec(&b).unwrap()).unwrap_or_default();
        let time = sprited::now();
        let resp = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .header(H_DEVICE, &self.device_id)
            .header(H_TIME, time.to_string())
            .header(H_SIG, self.key.sign(method, path, time, &bytes))
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(5))
            .body(bytes)
            .send()
            .await
            .ok()?;
        let status = resp.status().as_u16();
        Some((status, resp.json().await.unwrap_or(Value::Null)))
    }

    /// Make or renew this phone's lease, or answer one on a locked box. The
    /// phone keeps the new key next to the old ones until the box confirms.
    pub async fn lease(&mut self, path: &str) -> (u16, Value) {
        let state: LeaseState = self.get("/v1/lease").await;
        let next = b64(&random_bytes::<32>());
        let keys = LeaseKeys {
            held: self.lease_keys.clone(),
            next: next.clone(),
        };
        let req = state.request(&keys).unwrap();
        self.lease_keys.insert(0, next.clone());
        let (status, body) = self.send("POST", path, Some(serde_json::to_value(req).unwrap())).await;
        if status == 200 {
            self.lease_keys = vec![next];
        }
        (status, body)
    }

    pub async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let bytes = body.map(|b| serde_json::to_vec(&b).unwrap()).unwrap_or_default();
        let time = sprited::now();
        let req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .header(H_DEVICE, &self.device_id)
            .header(H_TIME, time.to_string())
            .header(H_SIG, self.key.sign(method, path, time, &bytes))
            .header("content-type", "application/json")
            .body(bytes);
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> T {
        let (status, body) = self.send("GET", path, None).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        serde_json::from_value(body).unwrap()
    }

    pub async fn post<T: DeserializeOwned>(&self, path: &str, body: impl Serialize) -> T {
        let (status, body) = self.send("POST", path, Some(serde_json::to_value(body).unwrap())).await;
        assert_eq!(status, 200, "POST {path}: {body}");
        serde_json::from_value(body).unwrap()
    }

    /// Send this copy's updates and merge what comes back.
    pub async fn sync(&self, id: &str, note: &sprite_notes::Note, box_vv: &str) -> SyncResponse {
        let box_vv = unb64(box_vv).unwrap();
        let req = SyncRequest {
            kind: "note".into(),
            have: b64(&note.version_vector()),
            updates: b64(&note.updates_since(&box_vv).unwrap()),
        };
        let resp: SyncResponse = self.post(&format!("/v1/notes/{id}/sync"), req).await;
        note.merge(&unb64(&resp.updates).unwrap()).unwrap();
        resp
    }
}

pub struct Agent {
    pub client: RunningService<RoleClient, ()>,
}

impl Agent {
    pub async fn connect(addr: SocketAddr, cert_pem: &str, token: &str) -> Self {
        let config = StreamableHttpClientTransportConfig::with_uri(format!("https://{TLS_NAME}:{}/mcp", addr.port())).auth_header(token);
        let transport = StreamableHttpClientTransport::with_client(pinned_client(addr, cert_pem), config);
        Agent {
            client: ().serve(transport).await.expect("MCP client connects"),
        }
    }

    /// Connect the way a cloud assistant does: a plain URL and an access token.
    pub async fn connect_url(url: &str, token: &str) -> Self {
        let config = StreamableHttpClientTransportConfig::with_uri(url.to_string()).auth_header(token);
        let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
        Agent {
            client: ().serve(transport).await.expect("MCP client connects"),
        }
    }

    pub async fn call_raw(&self, tool: &str, args: Value) -> CallToolResult {
        let Value::Object(args) = args else { panic!("arguments are an object") };
        self.client
            .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(args))
            .await
            .expect("tool call")
    }

    /// Call a tool that should succeed and parse its JSON answer.
    pub async fn call(&self, tool: &str, args: Value) -> Value {
        let result = self.call_raw(tool, args).await;
        let text = text_of(&result);
        assert_ne!(result.is_error, Some(true), "{tool} failed: {text}");
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("{tool} answered with JSON, got {text}"))
    }

    /// Call a tool that should refuse and return what it said.
    pub async fn refused(&self, tool: &str, args: Value) -> String {
        let result = self.call_raw(tool, args).await;
        assert_eq!(result.is_error, Some(true), "{tool} should refuse");
        text_of(&result)
    }
}

pub fn text_of(result: &CallToolResult) -> String {
    let value = serde_json::to_value(result).unwrap();
    value["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether a model is asked to name a conversation, or to look at an
/// answer before it goes out. The box does that beside everything else
/// around an answer, so a stand-in model leaves it out of what it was asked.
pub fn names_a_conversation(body: &Value) -> bool {
    body["output_config"]["format"]["schema"]["properties"]["title"].is_object() || checks_an_answer(body)
}

/// Whether a model is asked for a shape for the cloud in a call.
pub fn draws_a_shape(body: &Value) -> bool {
    body["messages"][0]["content"].as_str().is_some_and(|s| s.contains("On screen you are a cloud"))
}

/// Whether a model is asked to look at an answer before it goes out.
pub fn checks_an_answer(body: &Value) -> bool {
    let mistral = &body["response_format"]["json_schema"]["schema"];
    [&body["output_config"]["format"]["schema"], mistral]
        .iter()
        .any(|s| s["properties"]["promise"].is_object())
}
