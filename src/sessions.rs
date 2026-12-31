//! Independently owned runtime sessions. Clients discover a session, verify its
//! incarnation over a private socket, and ask its daemon to perform operations.
use crate::{config::Config, ea, serve::Serve, Cli, Commands};
use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::{
    fs::PermissionsExt,
    net::{UnixListener, UnixStream},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Runtime identity must not leak into a new session, but adapter settings
/// are user configuration and must survive foreground/background launches.
pub(crate) fn runtime_environment_key(key: &std::ffi::OsStr) -> bool {
    (key.to_string_lossy().starts_with("OMAR_")
        && key != "OMAR_JEV_MODEL"
        && key != "OMAR_JEV_ON_ERROR"
        && key != "OMAR_SBX_BIN"
        // Backends whose workflow agents keep the terminal UI
        // (`backend::protocol_workflow_agents`).
        && key != "OMAR_TUI_WORKFLOW_AGENTS"
        // Backends whose OMAR agent and chat agents keep the terminal UI
        // (`backend::protocol_agents`).
        && key != "OMAR_TUI_AGENTS"
        // Where omar upgrade gets builds, which Mission Control's upgrade
        // (src/upgrade.rs) starts from inside a session too.
        && key != "OMAR_RELEASES_URL"
        && key != "OMAR_SOURCE_URL"
        // The administrator's policy (`crate::managed`) holds in sessions too.
        && key != "OMAR_MANAGED_CONFIG"
        // Where upgrades are asked for (`crate::upgrade_service`).
        && key != "OMAR_UPGRADE_SERVICE_CONFIG"
        // Which of its keys the administrator provided (`crate::provided`).
        && key != crate::provided::VAR)
        || key == "TMUX"
        || key == "TMUX_PANE"
        || key == "OMARC_BIN"
}

const PROTOCOL: u32 = 1;
const MAX_FRAME: u64 = 8 * 1024 * 1024;

#[derive(Args, Debug, Clone)]
pub struct UpOptions {
    /// Deprecated: use -s NAME
    #[arg(long, hide = true)]
    pub name: Option<String>,
    #[arg(long)]
    pub workdir: Option<PathBuf>,
    /// Port for Mission Control, on 127.0.0.1 only: reach it from elsewhere
    /// through an SSH tunnel. Default: a free port. Kept across restarts
    #[arg(long)]
    pub port: Option<u16>,
    /// Also serve a read-only Mission Control, with no credential. The IP
    /// picks who can watch:
    ///   127.0.0.1:8080  this machine only (SSH tunnel)
    ///   10.0.1.5:8080   one of this machine's IPs: whoever can reach it
    ///   0.0.0.0:8080    every interface: whoever the firewall lets in
    #[arg(long, verbatim_doc_comment)]
    pub view_address: Option<SocketAddr>,
    #[arg(long)]
    pub no_ea: bool,
    #[arg(long, default_value_t = 60)]
    pub startup_timeout: u64,
    /// Open Mission Control once the runtime is ready
    #[arg(long)]
    pub web: bool,
    /// Attach the terminal dashboard once the runtime is ready
    #[arg(long)]
    pub tui: bool,
    /// Where browsers reach Mission Control. Kept across restarts; giving
    /// it again replaces it:
    ///   https://omar.example.com        listen 0.0.0.0:443, Let's Encrypt certificate, renewed automatically
    ///   https://omar.example.com:8443   listen 0.0.0.0:8443, Let's Encrypt; it validates on port 443 only,
    ///                                   so forward 443 to 8443 for issue and renewal
    ///   https://203.0.113.10            listen 0.0.0.0:443, self-signed certificate for the IP (browser warning)
    ///   http://localhost:8080           listen 127.0.0.1:8080, plain HTTP
    /// HTTPS beyond loopback needs a password set first (omar passwd):
    /// every browser signs in. Plain HTTP is for loopback only, in place of --port
    #[arg(long, verbatim_doc_comment, value_parser = Endpoint::parse)]
    pub url: Option<Endpoint>,
    /// Also serve Mission Control on this Unix socket, mode 0660, for a
    /// proxy on this machine that terminates HTTPS and passes the browser's
    /// Host on. Needs a password set first (omar passwd): every browser
    /// signs in. Its directory must be writable only by this user (or be
    /// sticky). Kept across restarts; giving it again replaces it
    #[arg(long)]
    pub http_socket: Option<PathBuf>,
    /// Put --http-socket in this group, the proxy's, so it can connect
    #[arg(long, requires = "http_socket")]
    pub http_socket_group: Option<String>,
    /// Stay in the foreground: the session's log goes to this terminal and
    /// Ctrl-C stops it. New sessions only
    #[arg(long, conflicts_with_all = ["web", "tui"])]
    pub fg: bool,
    /// Fail unless this build bundles Mission Control (for tests)
    #[arg(long, hide = true)]
    pub ui: bool,
}

/// `omar up --url`: where Mission Control is served, by what browsers type.
#[derive(Clone, Debug, PartialEq)]
pub enum Endpoint {
    /// `http://` on loopback: the session's own plain address.
    Plain(SocketAddr),
    /// `https://`: `url` is what browsers use, `host` names the certificate,
    /// `listen` is what is bound.
    Https {
        url: String,
        host: String,
        listen: SocketAddr,
    },
}

impl Endpoint {
    /// `scheme://host[:port][/]`, nothing more: Mission Control lives at the
    /// root. The port defaults to the scheme's.
    pub fn parse(text: &str) -> Result<Self> {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let (https, rest) = if let Some(rest) = text.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = text.strip_prefix("http://") {
            (false, rest)
        } else {
            bail!("{text}: the URL must start with https:// or http://");
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        anyhow::ensure!(
            !authority.is_empty() && !authority.contains(['/', '?', '#', '@']),
            "{text}: give only scheme, host and port, e.g. https://omar.example.com"
        );
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => {
                let port = port
                    .parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .with_context(|| format!("{text}: bad port '{port}'"))?;
                (host, port)
            }
            _ => (authority, if https { 443 } else { 80 }),
        };
        let host = host.to_ascii_lowercase();
        let ip: Option<IpAddr> = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            Some(v6) => Some(
                v6.parse::<Ipv6Addr>()
                    .with_context(|| format!("{text}: bad IPv6 address"))?
                    .into(),
            ),
            None => host.parse().ok(),
        };
        let bind: IpAddr = match ip {
            Some(ip) if ip.is_unspecified() => {
                bail!("{text}: name the address browsers use, not {host}")
            }
            Some(ip) if ip.is_loopback() => ip,
            Some(IpAddr::V6(_)) => Ipv6Addr::UNSPECIFIED.into(),
            Some(IpAddr::V4(_)) => Ipv4Addr::UNSPECIFIED.into(),
            None => {
                let label = |l: &str| {
                    !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                };
                anyhow::ensure!(host.split('.').all(label), "{text}: bad host '{host}'");
                if host == "localhost" {
                    Ipv4Addr::LOCALHOST.into()
                } else {
                    Ipv4Addr::UNSPECIFIED.into()
                }
            }
        };
        let listen = SocketAddr::new(bind, port);
        if !https {
            anyhow::ensure!(
                bind.is_loopback(),
                "{text}: plain HTTP would carry the password across the network readable; use https://"
            );
            return Ok(Self::Plain(listen));
        }
        let url = match port {
            443 => format!("https://{host}"),
            port => format!("https://{host}:{port}"),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']').into();
        Ok(Self::Https { url, host, listen })
    }

    /// The saved form: the URL for HTTPS. Plain HTTP is the session's own
    /// address, which the session record keeps.
    fn https_url(&self) -> Option<String> {
        match self {
            Self::Plain(_) => None,
            Self::Https { url, .. } => Some(url.clone()),
        }
    }
}

/// Let's Encrypt for a domain; self-signed for an IP or localhost, which it
/// cannot certify.
fn certificate(host: &str) -> crate::tls::Source {
    if host == "localhost" || host.parse::<std::net::IpAddr>().is_ok() {
        crate::tls::Source::SelfSigned {
            host: host.into(),
            dir: crate::tls::state_dir(host),
        }
    } else {
        crate::tls::Source::Acme {
            domain: host.into(),
        }
    }
}

/// HTTPS as `omar serve --listen` saved it before `--url`, so such a session
/// still restarts: a domain becomes its URL; certificate files are no longer
/// taken, so an IP gets a self-signed certificate instead.
#[derive(Deserialize)]
struct LegacyHttps {
    listen: SocketAddr,
    #[serde(default)]
    domain: Option<String>,
}

impl LegacyHttps {
    fn url(&self) -> Result<String> {
        let host = match (&self.domain, self.listen.ip()) {
            (Some(domain), _) => domain.clone(),
            (None, ip) if ip.is_unspecified() => bail!(
                "this session served HTTPS on {} with its own certificate, which omar no longer \
                 takes; restart it with --url https://ADDRESS",
                self.listen
            ),
            (None, std::net::IpAddr::V6(ip)) => format!("[{ip}]"),
            (None, ip) => ip.to_string(),
        };
        Ok(match self.listen.port() {
            443 => format!("https://{host}"),
            port => format!("https://{host}:{port}"),
        })
    }
}

/// Mission Control beyond loopback needs root's password: every browser must
/// then sign in, over an encrypted connection.
fn check_public(listen: SocketAddr) -> Result<()> {
    anyhow::ensure!(
        listen.ip().is_loopback() || crate::vault::Vault::at(&home_root()).exists(),
        "refusing to serve {listen} with no password: anyone who reaches it could run programs here. \
         Set a password first: omar passwd"
    );
    Ok(())
}
impl Default for UpOptions {
    fn default() -> Self {
        Self {
            name: None,
            workdir: None,
            port: None,
            view_address: None,
            no_ea: false,
            startup_timeout: 60,
            web: false,
            tui: false,
            url: None,
            http_socket: None,
            http_socket_group: None,
            fg: false,
            ui: false,
        }
    }
}

impl UpOptions {
    fn http_socket(&self) -> Result<Option<HttpSocket>> {
        self.http_socket
            .as_ref()
            .map(|path| {
                Ok(HttpSocket {
                    path: std::path::absolute(path)?,
                    group: self.http_socket_group.clone(),
                })
            })
            .transpose()
    }
}

/// `omar up --http-socket`, as kept across restarts.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct HttpSocket {
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
}

fn check_http_socket(socket: &HttpSocket) -> Result<()> {
    crate::http_socket::check_password(&home_root(), &socket.path)
}

/// The administrator's policy (`crate::managed`), if a daemon may start
/// under it with these options.
fn managed_start(view_address: Option<SocketAddr>) -> Result<crate::managed::Managed> {
    let managed = crate::managed::Managed::load()?;
    managed.check_start(&home_root())?;
    anyhow::ensure!(
        !(managed.require_password && view_address.is_some()),
        "this server requires a sign-in for everything, so it serves no read-only view: \
         drop --view-address"
    );
    Ok(managed)
}
#[derive(Args, Debug)]
pub struct StartOptions {
    pub program: PathBuf,
    #[arg(long = "input")]
    pub inputs: Vec<String>,
    #[arg(long)]
    pub replace: bool,
    /// Seconds an agent may leave an invocation unanswered before it is
    /// retried: the first time it is told again, after that it is restarted
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..))]
    pub retry_seconds: u64,
    #[arg(long)]
    pub fast: bool,
    /// Stay in the foreground until the run ends and print its final record.
    /// Ctrl-C detaches; the run keeps going in its session.
    #[arg(long)]
    pub fg: bool,
    /// How often to checkpoint: `off`, `tag` (every tag), `30m` (physical
    /// time), or `logical:30m` (the tags' own time); default every physical
    /// hour. Changeable while running with `omar checkpoint configure`.
    #[arg(long)]
    pub checkpoint_period: Option<String>,
    /// Keep the instances' workspaces when the run ends. Without this they
    /// go with the run; a paused run keeps them either way.
    #[arg(long)]
    pub keep_workspaces: bool,
    /// Run each team instance in its own Docker Sandbox (a microVM that sees
    /// only its workspace), from `[sandbox].template` or OMAR's published kit.
    /// Each team backend must be connected for sandboxes first:
    /// `omar connect <backend> --sandbox`. On by default under
    /// `[sandbox] enabled = true`.
    #[arg(long)]
    pub sandbox: bool,
    /// Like --sandbox, from this kit: an image pinned by digest, or a local
    /// kit directory.
    #[arg(long)]
    pub sandbox_template: Option<String>,
    /// Run the teams on the host even where the config enables sandboxes.
    #[arg(long, conflicts_with_all = ["sandbox", "sandbox_template"])]
    pub no_sandbox: bool,
}
#[derive(Subcommand, Debug)]
pub enum EaAction {
    /// List the session's OMAR agents
    List,
    /// Allocate an independent OMAR agent namespace
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Launch or relaunch an OMAR agent's assistant
    Start {
        /// OMAR agent id or name
        name: String,
    },
    /// Manage the selected OMAR agent's scheduled events
    Event {
        #[command(subcommand)]
        action: crate::EventAction,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// The session's one identity: the registry file, the state directory,
    /// the tmux server and the control socket are all named after it.
    pub name: String,
    pub protocol: u32,
    pub incarnation: String,
    pub state: String,
    pub pid: u32,
    pub url: String,
    /// The read-only Mission Control, when the session serves one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_url: Option<String>,
    /// Mission Control over HTTPS (`omar up --url https://...`), behind sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_url: Option<String>,
    /// Mission Control on a Unix socket (`omar up --http-socket`), behind sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_socket: Option<PathBuf>,
    pub socket: PathBuf,
    pub directory: PathBuf,
    pub executable: PathBuf,
    pub source_executable: PathBuf,
    pub version: String,
    pub build_id: String,
    pub tmux_server: String,
    /// Run by a systemd `Type=notify` unit (`NOTIFY_SOCKET`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supervised: bool,
}
#[derive(Serialize, Deserialize)]
struct Launch {
    session: Session,
    address: SocketAddr,
    #[serde(default)]
    view_address: Option<SocketAddr>,
    /// `omar up --url https://...`, kept across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// Before `--url`: read once, then saved as `url`.
    #[serde(default, skip_serializing)]
    https: Option<LegacyHttps>,
    /// `omar up --http-socket`, kept across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_socket: Option<HttpSocket>,
    no_ea: bool,
    /// Foreground startup prints the session record in the requested mode.
    #[serde(default)]
    json: bool,
}
impl Launch {
    /// The HTTPS URL, from `url` or else the pre-`--url` form.
    fn https_url(&self) -> Result<Option<String>> {
        match (&self.url, &self.https) {
            (Some(url), _) => Ok(Some(url.clone())),
            (None, Some(legacy)) => legacy.url().map(Some),
            (None, None) => Ok(None),
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Request {
    protocol: u32,
    id: String,
    incarnation: String,
    operation: Value,
}

pub fn home_root() -> PathBuf {
    std::env::var_os("OMAR_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".omar")
        })
}
pub fn state_root() -> PathBuf {
    std::env::var_os("OMAR_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(home_root)
}
/// Resolve an MCP context's owner from its private launch record, rather than
/// routing through environment inherited from a different session.
pub(crate) fn owner(directory: &Path) -> Result<Option<Session>> {
    match fs::read(directory.join("launch.json")) {
        Ok(bytes) => Ok(Some(serde_json::from_slice::<Launch>(&bytes)?.session)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn is_managed() -> bool {
    std::env::var_os("OMAR_SESSION_ID").is_some() && std::env::var_os("OMAR_STATE_DIR").is_some()
}
fn registry() -> PathBuf {
    home_root().join("registry")
}
fn home_tag() -> String {
    let home = home_root();
    let home = fs::canonicalize(&home).unwrap_or(home);
    let digest = Sha256::digest(home.to_string_lossy().as_bytes());
    format!("{:x}", digest)[..8].to_string()
}
fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    crate::topology::write_json_atomic(path, value)
}
fn publish(session: &Session) -> Result<()> {
    write_json(&registry().join(format!("{}.json", session.name)), session)
}
fn validate_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "session names use 1–64 letters, digits, '-' or '_'"
    );
    Ok(())
}
struct RegistryLock(File);
impl RegistryLock {
    fn acquire() -> Result<Self> {
        private_dir(&registry())?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(registry().join(".lock"))?;
        anyhow::ensure!(
            unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) } == 0,
            "cannot lock session registry"
        );
        Ok(Self(file))
    }
}
impl Drop for RegistryLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::LOCK_UN);
        }
    }
}
pub fn discover() -> Result<Vec<Session>> {
    if !registry().exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for entry in fs::read_dir(registry())? {
        let path = entry?.path();
        if path.extension().is_none_or(|s| s != "json") {
            continue;
        }
        // `omar rm` can take a record away between the listing and the read.
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut session: Session = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid session record {}", path.display()))?;
        if matches!(session.state.as_str(), "ready" | "stopping" | "starting") {
            match rpc(&session, json!({"op":"hello"}), Duration::from_millis(500)) {
                Ok(value) => session = serde_json::from_value(value)?,
                Err(_) => {
                    session.state = if session.pid > 0 && crate::process::pid_alive(session.pid) {
                        "unreachable"
                    } else {
                        "stale"
                    }
                    .into()
                }
            }
        }
        result.push(session);
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}
pub fn resolve(selector: &str) -> Result<Session> {
    discover()?
        .into_iter()
        .find(|s| s.name == selector)
        .with_context(|| format!("session '{selector}' is missing; see omar ls"))
}

/// A memorable name a new session gets when none is given: two words from
/// short lists, like Docker's container names, unique among every record.
const ADJECTIVES: &[&str] = &[
    "amber", "brisk", "calm", "clever", "cosmic", "crisp", "daring", "eager", "fancy", "gentle",
    "golden", "happy", "humble", "jolly", "keen", "lively", "lucky", "mellow", "merry", "mighty",
    "nimble", "noble", "plucky", "proud", "quiet", "rapid", "rosy", "shiny", "silent", "sleek",
    "snappy", "sunny", "swift", "tidy", "vivid", "warm", "wise", "witty", "zesty", "zippy",
];
const NOUNS: &[&str] = &[
    "apple", "badger", "bagel", "beacon", "comet", "cricket", "dolphin", "falcon", "fern",
    "harbor", "heron", "lantern", "lemon", "maple", "meadow", "noodle", "olive", "orbit", "otter",
    "panda", "pebble", "pepper", "piano", "pixel", "quartz", "rocket", "saffron", "sparrow",
    "tiger", "toast", "topaz", "tulip", "turtle", "violet", "walnut", "willow", "yak", "zebra",
    "zephyr", "zinnia",
];
fn generate_name(taken: &[Session]) -> String {
    for attempt in 0..64u32 {
        let bits = Uuid::new_v4().as_u128();
        let adjective = ADJECTIVES[(bits as usize) % ADJECTIVES.len()];
        let noun = NOUNS[((bits >> 32) as usize) % NOUNS.len()];
        let name = if attempt < 32 {
            format!("{adjective}-{noun}")
        } else {
            format!("{adjective}-{noun}-{}", (bits >> 64) as u16 % 1000)
        };
        if !taken.iter().any(|s| s.name == name) {
            return name;
        }
    }
    format!("session-{}", Uuid::new_v4().simple())
}
fn target(cli: &Cli) -> Result<Session> {
    let selector = cli
        .session
        .clone()
        .or_else(|| std::env::var("OMAR_SESSION_ID").ok())
        .context("select a runtime with --session <id-or-name>; use omar ls or omar up")?;
    resolve(&selector)
}
fn ea_selector(cli: &Cli) -> String {
    cli.ea
        .clone()
        .or_else(|| {
            if cli.session.is_none() {
                std::env::var("OMAR_EA_ID").ok()
            } else {
                None
            }
        })
        .unwrap_or_else(|| {
            target(cli)
                .ok()
                .and_then(|s| ea::load_registry(&s.directory).iter().map(|ea| ea.id).min())
                .unwrap_or(0)
                .to_string()
        })
}
/// One control frame (a line) in a buffer wiped on drop: vault frames carry
/// passwords and secret values. It grows by copying into a bigger wiped
/// buffer, so no unwiped copy is left behind.
fn read_frame_bytes(mut stream: impl Read) -> Result<Zeroizing<Vec<u8>>> {
    let mut frame = Zeroizing::new(Vec::with_capacity(4096));
    let mut chunk = Zeroizing::new([0u8; 4096]);
    while !frame.ends_with(b"\n") && frame.len() as u64 <= MAX_FRAME {
        let read = match stream.read(&mut chunk[..]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let take = chunk[..read]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(read, |newline| newline + 1);
        if frame.len() + take > frame.capacity() {
            let mut bigger = Zeroizing::new(Vec::with_capacity(
                (frame.len() + take).max(frame.capacity() * 2),
            ));
            bigger.extend_from_slice(&frame);
            frame = bigger;
        }
        frame.extend_from_slice(&chunk[..take]);
    }
    anyhow::ensure!(
        frame.len() as u64 <= MAX_FRAME && frame.ends_with(b"\n"),
        "invalid or oversized control frame"
    );
    Ok(frame)
}
fn read_frame(stream: impl Read) -> Result<Value> {
    Ok(serde_json::from_slice(&read_frame_bytes(stream)?)?)
}
/// One value as a control frame (JSON and a newline), in a wiped buffer of
/// the exact size, so it never reallocates and leaves an unwiped copy.
fn encode_frame(value: &impl Serialize) -> Result<Zeroizing<Vec<u8>>> {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    let mut frame = Zeroizing::new(Vec::with_capacity(count.0 + 1));
    serde_json::to_writer(&mut *frame, value)?;
    frame.push(b'\n');
    Ok(frame)
}
/// A request, parsed from its frame. A vault operation keeps only its `op`
/// here: its password or value stays in the wiped frame, which
/// `vault::cli::control` reads in place, never as a `Value`.
fn parse_request(frame: &[u8]) -> Result<Request> {
    #[derive(Deserialize)]
    struct Op {
        op: Option<String>,
    }
    #[derive(Deserialize)]
    struct Header {
        protocol: u32,
        id: String,
        incarnation: String,
        operation: Op,
    }
    match serde_json::from_slice::<Header>(frame) {
        Ok(Header {
            protocol,
            id,
            incarnation,
            operation: Op { op: Some(op) },
        }) if crate::vault::cli::OPERATIONS.contains(&op.as_str()) => Ok(Request {
            protocol,
            id,
            incarnation,
            operation: json!({ "op": op }),
        }),
        _ => Ok(serde_json::from_slice(frame)?),
    }
}
/// Accepted sockets inherit the listener's nonblocking flag on macOS.
/// A complete schema bundle may arrive in several writes, so the reader must
/// wait for the bounded frame rather than treating a temporary gap as EOF.
fn read_control_request(stream: &UnixStream) -> Result<(Request, Zeroizing<Vec<u8>>)> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let frame = read_frame_bytes(stream)?;
    Ok((parse_request(&frame)?, frame))
}

pub fn rpc(session: &Session, operation: impl Serialize, timeout: Duration) -> Result<Value> {
    anyhow::ensure!(
        session.protocol == PROTOCOL,
        "unsupported session protocol {}; use that session's CLI build",
        session.protocol
    );
    let mut stream = UnixStream::connect(&session.socket)
        .with_context(|| format!("session '{}' is not reachable", session.name))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    #[derive(Serialize)]
    struct Outgoing<'a, O> {
        protocol: u32,
        id: &'a str,
        incarnation: &'a str,
        operation: O,
    }
    stream.write_all(&encode_frame(&Outgoing {
        protocol: PROTOCOL,
        id: &session.name,
        incarnation: &session.incarnation,
        operation,
    })?)?;
    let response = read_frame(stream)?;
    anyhow::ensure!(
        response["id"] == session.name && response["incarnation"] == session.incarnation,
        "runtime identity mismatch"
    );
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        bail!("{error}");
    }
    Ok(response["result"].clone())
}

/// The state of a run that is being watched, or none yet: a busy computer can
/// take longer than `patience` over one answer while the run goes on. Only a
/// session that is gone, or refuses, ends the watching.
fn watch(session: &Session, ea: Value, run: &Value, patience: Duration) -> Result<Option<Value>> {
    let late = |error: &anyhow::Error| {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|cause| matches!(cause.kind(), TimedOut | WouldBlock))
    };
    match rpc(session, json!({"op":"status","ea":ea,"run":run}), patience) {
        Err(error) if late(&error) && daemon_running(session.pid) => Ok(None),
        answer => answer.map(Some),
    }
}

/// Run before Tokio starts threads. A fresh launch never inherits parent routing.
pub fn prepare_process(cli: &Cli) -> Result<()> {
    crate::tmux::restore();
    if let Some(Commands::SessionDaemon { directory }) = &cli.command {
        let launch: Launch = serde_json::from_slice(&fs::read(directory.join("launch.json"))?)?;
        std::env::set_var("OMAR_STATE_DIR", directory);
        std::env::set_var("OMAR_SESSION_ID", &launch.session.name);
        std::env::set_var("OMAR_TMUX_SERVER", &launch.session.tmux_server);
        std::env::set_var("OMARC_BIN", directory.join("bin/omarc"));
        std::env::remove_var("TMUX");
        // Agents draw into tmux and Mission Control's xterm.js, never into the
        // terminal `omar up` ran in. A launcher's NO_COLOR (Codex's shell tool
        // sets NO_COLOR=1) would otherwise turn every agent monochrome.
        std::env::remove_var("NO_COLOR");
        crate::sd_notify::take_from_env();
    }
    if let Some(session) = dashboard_target(cli)? {
        prepare_dashboard(cli, session)?;
    }
    Ok(())
}

fn dashboard_target(cli: &Cli) -> Result<Option<Session>> {
    match &cli.command {
        Some(Commands::Attach { tui: true, .. }) => target(cli).map(Some),
        _ => Ok(None),
    }
}

/// The terminal dashboard is a client of one session: it reads that session's
/// state directory, drives its tmux server, and runs inside that server so
/// popups and agent attachment keep working. The daemon stays the owner of
/// the scheduler, assistant launches, and every workload.
fn prepare_dashboard(cli: &Cli, session: Session) -> Result<()> {
    anyhow::ensure!(
        session.state == "ready",
        "session '{}' is {}; attach needs a ready runtime",
        session.name,
        session.state
    );
    // Same precedence as every other session command: explicit `--ea`, an
    // inherited OMAR agent only with inherited routing, else OMAR agent 0. A dashboard that
    // is already running keeps its OMAR agent unless one is named.
    let explicit =
        cli.ea.is_some() || (cli.session.is_none() && std::env::var_os("OMAR_EA_ID").is_some());
    let ea = ea::resolve_ea_selector(&session.directory, Some(&ea_selector(cli)))?;
    std::env::set_var("OMAR_STATE_DIR", &session.directory);
    std::env::set_var("OMAR_SESSION_ID", &session.name);
    std::env::set_var("OMAR_TMUX_SERVER", &session.tmux_server);
    std::env::set_var("OMARC_BIN", session.directory.join("bin/omarc"));
    let running = dashboard_running(&session);
    if explicit || !running {
        ea::save_active_ea(&session.directory, ea.id)?;
    }
    if inside_tmux_server(&session.tmux_server) {
        if current_tmux_session(&session.tmux_server).as_deref() == Some(crate::DASHBOARD_SESSION) {
            return Ok(());
        }
        // An agent pane on this server switches to the dedicated dashboard
        // session rather than running a second dashboard inside the workload.
        return relaunch_dashboard(&session, ea.id, explicit, running, true);
    }
    relaunch_dashboard(&session, ea.id, explicit, running, false)
}

fn current_tmux_session(server: &str) -> Option<String> {
    let mut command = Command::new("tmux");
    command.args(["-L", server, "display-message", "-p"]);
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        command.args(["-t", &pane]);
    }
    let output = command.arg("#{session_name}").output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn dashboard_running(session: &Session) -> bool {
    Command::new("tmux")
        .args(["-L", &session.tmux_server, "has-session", "-t"])
        .arg(format!("={}", crate::DASHBOARD_SESSION))
        .env_remove("TMUX")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn inside_tmux_server(server: &str) -> bool {
    std::env::var("TMUX")
        .ok()
        .and_then(|value| {
            let socket = value.split(',').next()?.to_string();
            Path::new(&socket).file_name().map(|name| name == server)
        })
        .unwrap_or(false)
}

/// Relaunch inside the session's own tmux server.
/// A dashboard that is already running there is joined (with a launch handoff
/// when an OMAR agent was named); otherwise a fresh one is started. From a pane on
/// that server (`nested`) this client switches to the dashboard session.
/// Never returns on success: the process becomes the tmux client.
fn relaunch_dashboard(
    session: &Session,
    ea: ea::EaId,
    explicit: bool,
    running: bool,
    nested: bool,
) -> Result<()> {
    let config = Config::load(session.directory.join("config.toml").to_str())?;
    let exe = std::env::current_exe()?;
    let dashboard = format!("={}", crate::DASHBOARD_SESSION);
    let tmux = || {
        let mut command = Command::new("tmux");
        command
            .args(["-L", &session.tmux_server, "-2"])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE");
        command
    };
    let launch = |detached: bool| {
        let mut command = tmux();
        command.arg("new-session");
        if detached {
            command.arg("-d");
        }
        command
            .args(["-s", crate::DASHBOARD_SESSION, "-c"])
            .arg(&config.agent.default_workdir)
            .arg(&exe)
            .args([
                "attach",
                "-s",
                &session.name,
                "--tui",
                "--ea",
                &ea.to_string(),
            ]);
        command
    };
    if running && explicit {
        ea::save_dashboard_launch_handoff(
            &session.directory,
            &ea::DashboardLaunchHandoff {
                active_ea: ea,
                default_command: config.agent.default_command.clone(),
                default_workdir: config.agent.default_workdir.clone(),
                restart_manager: false,
            },
        )?;
    }
    if nested {
        if !running {
            anyhow::ensure!(
                launch(true).status()?.success(),
                "failed to start the dashboard session"
            );
        }
        // Switch this client to the dashboard; a pane without a client of its
        // own (a script, say) attaches nested instead.
        let switched = Command::new("tmux")
            .args([
                "-L",
                &session.tmux_server,
                "switch-client",
                "-t",
                &dashboard,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if switched
            || tmux()
                .args(["attach-session", "-t", &dashboard])
                .status()?
                .success()
        {
            std::process::exit(0);
        }
        bail!("could not switch to the dashboard session");
    }
    if running {
        let status = tmux().args(["attach-session", "-t", &dashboard]).status()?;
        if status.success() {
            std::process::exit(0);
        }
        let _ = tmux().args(["kill-session", "-t", &dashboard]).status();
    }
    let error = launch(false).exec();
    bail!("failed to launch tmux: {error}")
}

/// Whether `up` was asked to launch an assistant. An attached dashboard never
/// starts one in a session created with `--no-ea`.
pub fn launched_with_assistant(session: &Session) -> bool {
    fs::read(session.directory.join("launch.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Launch>(&bytes).ok())
        .is_some_and(|launch| !launch.no_ea)
}

/// The terminal dashboard, attached to the session `prepare_process` selected.
async fn attach_dashboard() -> Result<()> {
    let session = resolve(&std::env::var("OMAR_SESSION_ID")?)?;
    let config = Config::load(session.directory.join("config.toml").to_str())?;
    crate::run_dashboard(config, session).await
}
fn executable_on_path(path: PathBuf) -> Result<PathBuf> {
    if path.components().count() > 1 {
        return Ok(fs::canonicalize(path)?);
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = dir.join(&path);
        if candidate.is_file() {
            return Ok(fs::canonicalize(candidate)?);
        }
    }
    bail!("executable {} was not found", path.display())
}
fn file_digest(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}
fn pin_executable(source: &Path, dest: &Path) -> Result<String> {
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(dest)?;
    // The pinned copy, not its mutable original path, is the build we execute.
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o500))?;
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(dest)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}
/// Session APIs bind only to loopback.
fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}
/// Start a session. Returns the stopped record it replaced when `-s NAME`
/// restarted an existing session, so the caller can say what changed.
fn launch(cli: &Cli, options: UpOptions, foreground: bool) -> Result<(Session, Option<Session>)> {
    anyhow::ensure!(
        cli.session.is_none() || options.name.is_none(),
        "name the session once, with -s NAME"
    );
    if options.name.is_some() {
        eprintln!("warning: --name is deprecated; use -s NAME");
    }
    anyhow::ensure!(
        cli.ea.is_none(),
        "a new session starts with OMAR agent 0; create more with omar --session <session> ea create"
    );
    // `--ui` insists on the bundled Mission Control; it is served whenever the build has it.
    if options.ui && !crate::web_assets::is_bundled() {
        bail!("{}", crate::web_assets::MISSING);
    }
    match &options.url {
        Some(Endpoint::Plain(_)) => anyhow::ensure!(
            options.port.is_none(),
            "an http:// --url is the session's own address: give it or --port, not both"
        ),
        Some(Endpoint::Https { listen, .. }) => check_public(*listen)?,
        None => {}
    }
    let http_socket = options.http_socket()?;
    if let Some(socket) = &http_socket {
        check_http_socket(socket)?;
    }
    managed_start(options.view_address)?;
    let _lock = RegistryLock::acquire()?;
    let existing = discover()?;
    let name = match cli.session.clone().or(options.name) {
        Some(name) => {
            validate_name(&name)?;
            if let Some(stopped) = existing.iter().find(|s| s.name == name) {
                // A stopped session that kept its state starts again where
                // it was, on this build, like `docker start`.
                anyhow::ensure!(
                    matches!(stopped.state.as_str(), "stopped" | "failed" | "stale")
                        && stopped.directory.join("launch.json").exists(),
                    "session '{name}' already exists; omar rm -s {name} removes a stopped one"
                );
                anyhow::ensure!(
                    !foreground && cli.config.is_none() && cli.agent.is_none(),
                    "a session restarts with the configuration it was created with"
                );
                drop(_lock);
                let source = fs::canonicalize(std::env::current_exe()?)?;
                let compiler = executable_on_path(crate::topology::resolve_omarc()).ok();
                return relaunch(
                    stopped,
                    Some(&source),
                    compiler.as_deref(),
                    options.port.map(loopback),
                    options.view_address,
                    options.url.as_ref(),
                    http_socket,
                    options.startup_timeout,
                )
                .map(|started| (started, Some(stopped.clone())));
            }
            name
        }
        None => generate_name(&existing),
    };
    let directory = home_root().join("sessions").join(&name);
    private_dir(&directory)?;
    private_dir(&directory.join("bin"))?;
    private_dir(&directory.join("logs"))?;
    let source_executable = fs::canonicalize(std::env::current_exe()?)?;
    let executable = directory.join("bin/omar");
    let build_id = pin_executable(&source_executable, &executable)?;
    // A newly built runtime launched by an agent must not inherit the
    // supervising runtime's pinned compiler. Explicit external overrides stay
    // supported; invoking the parent's pinned executable uses its sibling.
    let inherited_compiler = std::env::var_os("OMAR_STATE_DIR")
        .map(PathBuf::from)
        .is_some_and(|parent| {
            source_executable != parent.join("bin/omar")
                && std::env::var_os("OMARC_BIN").map(PathBuf::from)
                    == Some(parent.join("bin/omarc"))
        });
    let compiler = if inherited_compiler {
        crate::topology::resolve_build_omarc()
    } else {
        crate::topology::resolve_omarc()
    };
    if let Ok(compiler) = executable_on_path(compiler) {
        pin_executable(&compiler, &directory.join("bin/omarc"))?;
        crate::properties::pin_library(&compiler, &directory.join("bin/omarc"))?;
    }
    let config_path = cli
        .config
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| home_root().join("config.toml"));
    let mut config = if cli.config.is_some() || config_path.exists() {
        Config::load(config_path.to_str())?
    } else {
        Config::default()
    };
    if let Some(agent) = &cli.agent {
        config.agent.default_command = crate::backend::resolve(agent)
            .map_err(anyhow::Error::msg)?
            .default_command()
            .into();
    }
    let workdir = fs::canonicalize(options.workdir.unwrap_or(std::env::current_dir()?))?;
    config.agent.default_workdir = workdir.to_string_lossy().into_owned();
    config.metrics.spawn_metrics_enabled |= cli.spawn_metrics;
    fs::write(directory.join("config.toml"), toml::to_string(&config)?)?;
    // Short private socket paths also work on macOS's 104-byte Unix path limit.
    // Names are unique within one OMAR_HOME, but the socket and tmux
    // directories are per user, so a short tag of the home keeps two homes'
    // like-named sessions apart.
    let tag = home_tag();
    let socket = crate::paths::private_temp_dir()?.join(format!("{name}-{tag}.sock"));
    // The name is free in this home, so a socket here is dead: left by a crash,
    // or by a deleted home at the same path (CI reuses one).
    let _ = fs::remove_file(&socket);
    let mut session = Session {
        name: name.clone(),
        protocol: PROTOCOL,
        incarnation: Uuid::new_v4().to_string(),
        state: "starting".into(),
        pid: 0,
        url: String::new(),
        view_url: None,
        https_url: None,
        http_socket: None,
        socket,
        directory: directory.clone(),
        executable,
        source_executable,
        version: env!("CARGO_PKG_VERSION").into(),
        build_id,
        tmux_server: format!("omar-{name}-{tag}"),
        supervised: false,
    };
    write_json(
        &directory.join("launch.json"),
        &Launch {
            session: session.clone(),
            address: match options.url {
                Some(Endpoint::Plain(address)) => address,
                _ => loopback(options.port.unwrap_or(0)),
            },
            view_address: options.view_address,
            url: options.url.as_ref().and_then(Endpoint::https_url),
            https: None,
            http_socket,
            no_ea: options.no_ea,
            json: foreground && cli.json,
        },
    )?;
    if foreground {
        session.pid = std::process::id();
        publish(&session)?;
        drop(_lock);
        // Foreground mode keeps its terminal; only background starts detach.
        let mut foreground = Command::new(&session.executable);
        foreground
            .arg("session-daemon")
            .arg(&directory)
            .current_dir(&workdir);
        for (key, _) in std::env::vars_os() {
            if runtime_environment_key(&key) {
                foreground.env_remove(key);
            }
        }
        foreground.env("OMAR_HOME", home_root());
        return Err(foreground.exec().into());
    }
    spawn_daemon(session, &workdir, _lock, options.startup_timeout).map(|s| (s, None))
}

/// Start the pinned runtime for `session` in the background and wait until
/// it answers `ready`. The registry lock is released once the process owns
/// its record.
fn spawn_daemon(
    mut session: Session,
    workdir: &Path,
    lock: RegistryLock,
    startup_timeout: u64,
) -> Result<Session> {
    let directory = session.directory.clone();
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("logs/runtime.log"))?;
    // The log is appended across starts: only this attempt's part is news.
    let log_start = log.metadata()?.len();
    let mut command = Command::new(&session.executable);
    command
        .arg("session-daemon")
        .arg(&directory)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    for (key, _) in std::env::vars_os() {
        if runtime_environment_key(&key) {
            command.env_remove(key);
        }
    }
    command.env("OMAR_HOME", home_root());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    session.pid = child.id();
    publish(&session)?;
    drop(lock);
    let deadline = Instant::now() + Duration::from_secs(startup_timeout);
    loop {
        if let Some(status) = child.try_wait()? {
            session.state = "failed".into();
            publish(&session)?;
            let path = directory.join("logs/runtime.log");
            let error = startup_error(&path, log_start).unwrap_or_default();
            bail!(
                "session startup failed ({status}){error}\nFull log: {}",
                path.display()
            );
        }
        if let Ok(value) = rpc(&session, json!({"op":"hello"}), Duration::from_millis(300)) {
            let ready: Session = serde_json::from_value(value)?;
            if ready.state == "ready" {
                // The daemon's warnings went to its log; whoever started it
                // should see them, e.g. that its assistant's CLI is missing.
                for line in startup_warnings(&directory.join("logs/runtime.log"), log_start) {
                    eprintln!("{line}");
                }
                return Ok(ready);
            }
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            // Killed by its launcher, not a crash for the next start to report.
            crate::daemon_run::clear_if(&directory, session.pid);
            // The tmux server is unique to this attempt, never an inherited one.
            end_tmux(&session);
            session.state = "failed".into();
            publish(&session)?;
            bail!(
                "startup timed out; see {}",
                directory.join("logs/runtime.log").display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The last `Error:` the daemon printed past `start` in its log, with its
/// causes, as ": <error>"; None if it printed none.
fn startup_error(log: &Path, start: u64) -> Option<String> {
    let text = fs::read(log).ok()?;
    let text = String::from_utf8_lossy(text.get(start as usize..)?);
    let at = text.rfind("\nError: ").map(|at| at + 1);
    let at = at.or_else(|| text.starts_with("Error: ").then_some(0))?;
    Some(format!(": {}", text[at + "Error: ".len()..].trim_end()))
}

/// The `Warning:` lines the daemon printed past `start` in its log.
fn startup_warnings(log: &Path, start: u64) -> Vec<String> {
    let Ok(text) = fs::read(log) else {
        return Vec::new();
    };
    String::from_utf8_lossy(text.get(start as usize..).unwrap_or_default())
        .lines()
        .filter(|line| line.starts_with("Warning: "))
        .map(str::to_owned)
        .collect()
}

/// Replace a pinned executable in one rename. Returns the new build id.
fn repin_executable(source: &Path, dest: &Path) -> Result<String> {
    let next = dest.with_extension("next");
    let _ = fs::remove_file(&next);
    let build_id = pin_executable(source, &next)?;
    fs::rename(&next, dest)?;
    Ok(build_id)
}

/// Start a stopped session again over its own state directory, on the given
/// build. The registry record keeps its name, URL and directory; the runtime
/// is a new incarnation. `address` None keeps the port the session had, so
/// clients that know its URL find it again; `view_address` None likewise keeps
/// its view port, if it had one. `url` None keeps its `--url`; a new one
/// replaces it; `http_socket` likewise.
#[allow(clippy::too_many_arguments)]
fn relaunch(
    stopped: &Session,
    executable: Option<&Path>,
    compiler: Option<&Path>,
    address: Option<SocketAddr>,
    view_address: Option<SocketAddr>,
    url: Option<&Endpoint>,
    http_socket: Option<HttpSocket>,
    startup_timeout: u64,
) -> Result<Session> {
    let lock = RegistryLock::acquire()?;
    let current = resolve(&stopped.name)?;
    anyhow::ensure!(
        matches!(current.state.as_str(), "stopped" | "failed" | "stale"),
        "session '{}' is {}",
        current.name,
        current.state
    );
    let directory = current.directory.clone();
    let mut launch: Launch = serde_json::from_slice(&fs::read(directory.join("launch.json"))?)?;
    let (source_executable, build_id) = match executable {
        Some(executable) => {
            let source = fs::canonicalize(executable)?;
            let build_id = repin_executable(&source, &directory.join("bin/omar"))?;
            (source, build_id)
        }
        None => (
            current.source_executable.clone(),
            file_digest(&directory.join("bin/omar"))?,
        ),
    };
    if let Some(compiler) = compiler {
        repin_executable(compiler, &directory.join("bin/omarc"))?;
        crate::properties::pin_library(compiler, &directory.join("bin/omarc"))?;
    }
    let version = Command::new(directory.join("bin/omar"))
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .split_whitespace()
                .last()
                .unwrap_or_default()
                .to_string()
        })
        .unwrap_or_else(|| current.version.clone());
    let mut session = current.clone();
    session.incarnation = Uuid::new_v4().to_string();
    session.state = "starting".into();
    session.pid = 0;
    session.source_executable = source_executable;
    session.build_id = build_id;
    session.version = version;
    // The tmux server is per session; a stale server from the last run
    // would answer for agents that are gone.
    end_tmux(&session);
    let _ = fs::remove_file(&session.socket);
    // Resolve today's private directory instead of recreating a vanished login
    // directory from a saved path. The HTTP address and chat history stay put.
    session.socket = crate::paths::private_temp_dir()?.join(
        session
            .socket
            .file_name()
            .context("Missing runtime socket filename")?,
    );
    launch.session = session.clone();
    launch.url = match url {
        Some(url) => url.https_url(),
        None => launch.https_url()?,
    };
    let address = match url {
        Some(Endpoint::Plain(plain)) => Some(*plain),
        _ => address,
    };
    launch.address = match address {
        Some(address) => address,
        None => current
            .url
            .trim_start_matches("http://")
            .parse()
            .unwrap_or(launch.address),
    };
    let bound_view: Option<SocketAddr> = current
        .view_url
        .as_deref()
        .and_then(|url| url.trim_start_matches("http://").parse().ok());
    launch.view_address = view_address.or_else(|| {
        let asked = launch.view_address?;
        Some(bound_view.map_or(asked, |bound| SocketAddr::new(asked.ip(), bound.port())))
    });
    if http_socket.is_some() {
        launch.http_socket = http_socket;
    }
    launch.json = false;
    write_json(&directory.join("launch.json"), &launch)?;
    let config = Config::load(directory.join("config.toml").to_str())?;
    let workdir = PathBuf::from(&config.agent.default_workdir);
    spawn_daemon(session, &workdir, lock, startup_timeout)
}

pub fn validate_exec(cli: &Cli) -> Result<()> {
    anyhow::ensure!(is_managed(), "internal command requires a session runtime");
    anyhow::ensure!(
        cli.config.is_none() && cli.agent.is_none() && !cli.spawn_metrics && cli.session.is_none(),
        "runtime configuration cannot be changed by a client invocation"
    );
    anyhow::ensure!(
        matches!(
            cli.command,
            Some(
                Commands::Spawn { .. }
                    | Commands::List { .. }
                    | Commands::Kill { .. }
                    | Commands::Workspace { .. }
                    | Commands::Checkpoint { .. }
                    | Commands::Ea {
                        action: EaAction::Event { .. }
                    }
            )
        ),
        "command cannot be executed as a runtime operation"
    );
    Ok(())
}
fn overview(server: &Serve, session: &Session) -> Result<Value> {
    let config = Config::load(session.directory.join("config.toml").to_str())?;
    let agents = crate::tmux::TmuxClient::new("")
        .list_all_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter(|agent| agent.name.starts_with(&config.dashboard.session_prefix))
        .map(|agent| {
            let owner = ea::load_registry(&session.directory)
                .into_iter()
                .find(|ea| {
                    agent.name == ea::ea_manager_session(ea.id, &config.dashboard.session_prefix)
                        || agent
                            .name
                            .starts_with(&ea::ea_prefix(ea.id, &config.dashboard.session_prefix))
                })
                .map(|ea| ea.id);
            json!({"name":agent.name,"ea_id":owner})
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"session":session, "eas":ea::load_registry(&session.directory), "agents":agents, "runs":server.session_runs(None)}),
    )
}
/// Shutdown is admitted ahead of everything else: the shared stopping state
/// is published before any work that could wait behind an in-flight
/// admission, and a forced shutdown never does that work at all.
fn begin_shutdown(
    server: &Arc<Serve>,
    shared: &Mutex<Session>,
    record: &mut Session,
    force: &AtomicBool,
    forced: bool,
    handoff: bool,
) -> Result<Value> {
    force.fetch_or(forced, Ordering::SeqCst);
    // A hand-off (an upgrade that restarts this session) keeps the unit up.
    if !handoff {
        crate::sd_notify::notify("STOPPING=1");
    }
    record.state = "stopping".into();
    publish(record)?;
    *shared.lock().unwrap() = record.clone();
    server.session_shutdown_now();
    if !forced {
        request_stops(server);
    }
    Ok(json!({"status":"stopping"}))
}

/// Graceful shutdown pauses every active run at its next tag boundary. The
/// requests may wait behind an in-flight admission, so they run off the
/// request (acknowledged at once) and off the daemon loop.
fn request_stops(server: &Arc<Serve>) {
    let server = server.clone();
    std::thread::spawn(move || {
        if let Err(error) = server.session_stopping() {
            eprintln!("graceful pause requests failed: {error:#}");
        }
    });
}

/// A signal asks for a graceful shutdown.
fn request_graceful(server: &Arc<Serve>, session: &Mutex<Session>) -> Result<()> {
    let mut record = session.lock().unwrap();
    crate::sd_notify::notify("STOPPING=1");
    record.state = "stopping".into();
    publish(&record)?;
    server.session_shutdown_now();
    request_stops(server);
    Ok(())
}

/// `omar unlock` and `omar secret`: only from this user, and never logged.
fn vault_operation(server: &Serve, operation: &Value, frame: &[u8]) -> Option<Result<Value>> {
    let op = operation["op"].as_str()?;
    if !crate::vault::cli::OPERATIONS.contains(&op) {
        return None;
    }
    Some(crate::vault::cli::control(
        server.vault(),
        frame,
        crate::backend::connection::check_key,
    ))
}

fn handle_operation(
    server: &Serve,
    scheduler: &crate::scheduler::Scheduler,
    session: &mut Session,
    operation: Value,
) -> Result<Value> {
    let op = operation["op"].as_str().context("operation is required")?;
    if op == "hello" {
        return Ok(json!(session));
    }
    if op == "overview" {
        return overview(server, session);
    }
    anyhow::ensure!(
        session.state == "ready",
        "runtime is stopping; no new operations admitted"
    );
    if op == "eas" {
        return Ok(json!(ea::load_registry(&session.directory)));
    }
    if op == "create_ea" {
        let name = operation["name"]
            .as_str()
            .context("OMAR agent name is required")?;
        let command = operation["agent"]
            .as_str()
            .map(|name| {
                crate::backend::resolve(name)
                    .map(|b| b.default_command().to_string())
                    .map_err(anyhow::Error::msg)
            })
            .transpose()?;
        let id = server.session_create_ea(name, command.as_deref())?;
        return Ok(json!({"id":id,"name":name}));
    }
    let ea = operation["ea"].as_str().unwrap_or("0");
    if op == "delete_ea" {
        let id = ea
            .parse()
            .or_else(|_| ea::resolve_ea_selector(&session.directory, Some(ea)).map(|ea| ea.id))?;
        let result = server.session_delete_ea(id, scheduler);
        if let Err(error) = &result {
            eprintln!("OMAR agent {id} deletion failed: {error:#}");
        }
        return result;
    }
    let target = ea::resolve_ea_selector(&session.directory, Some(ea))?;
    let _admission = crate::ea_lifecycle::Admission::acquire(&session.directory, target.id)?;
    match op {
        "memory" => {
            crate::knowledge::authenticated(
                &session.directory,
                operation["key"].as_str().unwrap_or(""),
            )?;
            crate::knowledge::operator(
                &session.directory,
                target.id,
                serde_json::from_value(operation["request"].clone())?,
            )
        }
        "manager_start" => server.session_start_manager(target.id),
        "start" => server.session_start(target.id, operation["request"].clone()),
        "runs" => Ok(json!(server.session_runs(
            if operation["all_eas"] == true {
                None
            } else {
                Some(target.id)
            }
        ))),
        "status" => {
            let selector = operation["run"].as_str().context("run id required")?;
            let runs = server.session_runs(Some(target.id));
            let matches = runs
                .into_iter()
                .filter(|r| r["run_id"] == selector || r["team"] == selector)
                .collect::<Vec<_>>();
            anyhow::ensure!(
                matches.len() == 1,
                "run is missing or ambiguous; use omar runs and select a run id"
            );
            Ok(matches[0].clone())
        }
        "stop" => server.session_stop(
            target.id,
            operation["run"].as_str().context("run id required")?,
        ),
        // Its own op, not a flag on "stop": a daemon that predates it refuses
        // it, where it would ignore a flag and stop gracefully instead.
        "hard_stop" => server.session_hard_stop(
            target.id,
            operation["run"].as_str().context("run id required")?,
        ),
        "pause" => server.session_pause(
            target.id,
            operation["run"].as_str().context("run id required")?,
        ),
        "schedule" => server.session_schedule(
            target.id,
            operation["run"].as_str().context("run id required")?,
            operation["action"]
                .as_str()
                .context("physical action required")?,
            operation["text"].as_str().map(String::from),
        ),
        "resume" => server.session_resume(
            target.id,
            operation["run"].as_str().context("run id required")?,
        ),
        "mutate" => server.session_mutate(
            target.id,
            operation["run"].as_str().context("run id required")?,
            &operation["request"],
        ),
        "rollback" => server.session_rollback(
            target.id,
            operation["run"].as_str().context("run id required")?,
            operation["checkpoint"]
                .as_str()
                .context("checkpoint id required")?,
        ),
        "exec" => {
            let args: Vec<String> = serde_json::from_value(operation["args"].clone())?;
            let parsed =
                Cli::try_parse_from(std::iter::once("omar".to_string()).chain(args.clone()))?;
            validate_exec(&parsed)?;
            if let Some(Commands::Kill { name }) = &parsed.command {
                // A finished run's agents are ordinary leftovers; only a live one is daemon-owned.
                anyhow::ensure!(
                    !server.session_runs(Some(target.id)).iter().any(|r| {
                        (r["team"] == name.as_str() || r["run_id"] == name.as_str())
                            && matches!(
                                r["status"].as_str(),
                                Some("starting" | "running" | "stopping")
                            )
                    }),
                    "use stop for a daemon-owned topology, or down --force for the whole session"
                );
            }
            let output = Command::new(&session.executable)
                .arg("session-exec")
                .arg("--")
                .arg("--ea")
                .arg(target.id.to_string())
                .args(args)
                .current_dir(operation["cwd"].as_str().unwrap_or("."))
                .stdin(Stdio::null())
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(
                json!({"stdout":String::from_utf8_lossy(&output.stdout), "stderr":String::from_utf8_lossy(&output.stderr)}),
            )
        }
        _ => bail!("unknown operation '{op}'"),
    }
}
struct RuntimeCleanup(Option<Session>);
impl RuntimeCleanup {
    fn cleanup(&mut self) {
        let Some(session) = self.0.take() else {
            return;
        };
        // Code reactions/compiler helpers are descendants of the daemon, while
        // agent panes may belong to a daemonized tmux server. Capture both.
        let children = crate::process::process_tree(std::process::id());
        let client = crate::tmux::TmuxClient::new("");
        for agent in client.list_all_sessions().unwrap_or_default() {
            let _ = client.kill_session_tree(&agent.name);
        }
        let _ = crate::tmux::tmux_command().arg("kill-server").output();
        client.end_private_servers();
        crate::process::signal_tree(&children, "-TERM");
        std::thread::sleep(Duration::from_millis(500));
        crate::process::signal_tree(&children, "-KILL");
        // A handler that was mid-admission may have spawned after the snapshot.
        let late = crate::process::process_tree(std::process::id());
        crate::process::signal_tree(&late, "-KILL");
        let _ = fs::remove_file(&session.socket);
    }
}
impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        self.cleanup();
    }
}
async fn daemon(directory: &Path) -> Result<()> {
    // Before any password can arrive: no ptrace, /proc/PID/mem or core dump.
    crate::vault::harden_process();
    crate::provided::init();
    let launch: Launch = serde_json::from_slice(&fs::read(directory.join("launch.json"))?)?;
    let https_url = launch.https_url()?;
    let managed = managed_start(launch.view_address)?;
    if let Some(socket) = &launch.http_socket {
        check_http_socket(socket)?;
    }
    let mut session = launch.session;
    session.pid = std::process::id();
    session.supervised = crate::sd_notify::socket().is_some();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let saved = fs::read(registry().join(format!("{}.json", session.name)))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Session>(&bytes).ok());
        if saved.is_some_and(|s| s.pid == session.pid && s.incarnation == session.incarnation) {
            break;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "launcher did not publish process ownership"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A PID file still here means the last run never shut down cleanly.
    if let Some(warning) = crate::daemon_run::check_previous(directory, session.pid) {
        eprintln!("{warning}");
    }
    crate::daemon_run::write_pid(directory, session.pid)?;
    let pid_file = crate::daemon_run::PidFile::new(directory);
    let mut cleanup = RuntimeCleanup(Some(session.clone()));
    let config = Config::load(directory.join("config.toml").to_str())?;
    crate::metrics::configure(config.metrics.spawn_metrics_enabled);
    ea::ensure_default_ea(directory)?;
    let scheduler = Arc::new(crate::scheduler::Scheduler::with_store(
        crate::scheduler::events_store_path(directory),
    ));
    crate::ea_lifecycle::recover(directory, &config.dashboard.session_prefix, &scheduler)?;
    let initial_ea = ea::load_registry(directory)
        .iter()
        .map(|ea| ea.id)
        .min()
        .context("session has no OMAR agents")?;
    let server = Arc::new(Serve::start(
        launch.address,
        &config,
        directory,
        initial_ea,
    )?);
    server.manage(managed);
    // Asked now, so the composer's backend menu opens on an answer.
    crate::serve::refresh_backend_status_in_background();
    // Every public port binds before the OMAR agent starts: a busy one fails here
    // instead of launching an assistant only to tear it down.
    session.url = format!("http://{}", server.address());
    session.view_url = match launch.view_address {
        Some(address) => Some(format!("http://{}", server.start_viewer(address)?)),
        None => None,
    };
    session.https_url = match https_url {
        Some(url) => {
            let Endpoint::Https { url, host, listen } = Endpoint::parse(&url)? else {
                bail!("{url} is not an https:// URL");
            };
            // Checked again here, as the session may restart long after.
            check_public(listen)?;
            let source = certificate(&host);
            if matches!(source, crate::tls::Source::Acme { .. }) && listen.port() != 443 {
                eprintln!(
                    "HTTPS: Let's Encrypt validates {host} on port 443; forward 443 to {} or the certificate cannot be issued",
                    listen.port()
                );
            }
            server.serve_https(listen, source)?;
            server.set_public_url(&url);
            Some(url)
        }
        None => None,
    };
    // Held to the end: dropping it removes the socket.
    let _http_socket = match &launch.http_socket {
        Some(socket) => {
            session.http_socket = Some(socket.path.clone());
            Some(server.serve_unix(&socket.path, socket.group.as_deref())?)
        }
        None => None,
    };
    match server.attach_ea(&config, directory, initial_ea, false, !launch.no_ea)? {
        crate::serve::AttachEa::Attached(_) if launch.no_ea => {}
        crate::serve::AttachEa::Attached(session) => eprintln!("OMAR agent running in {session}"),
        crate::serve::AttachEa::AlreadyRunningWithoutServe(session) => eprintln!(
            "OMAR agent {session} is running without this runtime's context; restart it with manager start"
        ),
        crate::serve::AttachEa::LaunchedWithoutServe { session, reason } => {
            eprintln!("OMAR agent {session} launched without serve context: {reason}")
        }
        // Mission Control still comes up, to say so and offer the fix.
        crate::serve::AttachEa::NotInstalled(reason) => {
            eprintln!("Warning: OMAR agent not started: {reason}")
        }
    }
    // A session owns exactly one scheduled-event delivery loop, even with no clients.
    let scheduler_task = tokio::spawn(crate::scheduler::run_event_loop(
        scheduler.clone(),
        crate::scheduler::TickerBuffer::new(),
        config.dashboard.session_prefix.clone(),
    ));
    let listener = UnixListener::bind(&session.socket)?;
    listener.set_nonblocking(true)?;
    // Before `ready`, so systemd knows the main PID before `omar up` exits.
    crate::sd_notify::notify(&format!("READY=1\nMAINPID={}", session.pid));
    session.state = "ready".into();
    publish(&session)?;
    print_started(&session, None, launch.json)?;
    let session = Arc::new(Mutex::new(session));
    let force = Arc::new(AtomicBool::new(false));
    let operations = Arc::new(Mutex::new(()));
    let mut force_since: Option<Instant> = None;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let server = server.clone();
                let session = session.clone();
                let force = force.clone();
                let operations = operations.clone();
                let scheduler = scheduler.clone();
                std::thread::spawn(move || {
                    let request = read_control_request(&stream);
                    // `down` must not queue behind a stuck operation it exists to end.
                    let direct = request.as_ref().is_ok_and(|(r, _)| {
                        matches!(r.operation["op"].as_str(), Some("hello" | "down"))
                    });
                    let _operation = (!direct).then(|| operations.lock().unwrap());
                    let mut record = session.lock().unwrap().clone();
                    let before = record.state.clone();
                    let result = request.and_then(|(request, frame)| {
                        anyhow::ensure!(
                            request.protocol == PROTOCOL
                                && request.id == record.name
                                && request.incarnation == record.incarnation,
                            "session identity/protocol mismatch"
                        );
                        // The socket's directory is already private; this
                        // also turns away another user who could reach it.
                        anyhow::ensure!(
                            crate::vault::peer_is_owner(&stream),
                            "this session belongs to another machine user"
                        );
                        if let Some(result) = vault_operation(&server, &request.operation, &frame) {
                            return result;
                        }
                        if request.operation["op"] == "down" {
                            let forced = request.operation["force"].as_bool().unwrap_or(false);
                            let handoff = request.operation["handoff"].as_bool().unwrap_or(false);
                            return begin_shutdown(
                                &server,
                                &session,
                                &mut record,
                                &force,
                                forced,
                                handoff,
                            );
                        }
                        handle_operation(&server, &scheduler, &mut record, request.operation)
                    });
                    if record.state != before {
                        *session.lock().unwrap() = record.clone();
                    }
                    let response = match result {
                        Ok(value) => {
                            json!({"id":record.name,"incarnation":record.incarnation,"result":value})
                        }
                        Err(error) => {
                            json!({"id":record.name,"incarnation":record.incarnation,"error":format!("{error:#}")})
                        }
                    };
                    let _ = writeln!(stream, "{response}");
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error.into()),
        }
        // Debug builds only: `touch <session dir>/debug-panic` crashes the
        // daemon, to exercise crash reports and supervisors' restarts.
        #[cfg(debug_assertions)]
        if fs::remove_file(directory.join("debug-panic")).is_ok() {
            panic!("debug-panic requested");
        }
        if session.lock().unwrap().state == "stopping" {
            // A handler past admission can still spawn a topology after the
            // last run check, so in-flight operations must drain first; a
            // forced shutdown waits for them only briefly.
            let idle = operations.try_lock().is_ok();
            if force.load(Ordering::SeqCst) {
                let since = *force_since.get_or_insert_with(Instant::now);
                if idle || since.elapsed() > Duration::from_secs(5) {
                    break;
                }
            } else if idle && !server.session_has_work() {
                break;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(40)) => (),
            _ = interrupt.recv() => request_graceful(&server, &session)?,
            _ = terminate.recv() => request_graceful(&server, &session)?,
        }
    }
    scheduler_task.abort();
    cleanup.cleanup();
    let mut session = session.lock().unwrap();
    // Stopped is a state, not an ending: like a container, the session keeps
    // its record, logs, chats and workflows until `omar rm`, and `omar up
    // -s NAME` starts it again with them in place.
    session.state = "stopped".into();
    // Gone before `stopped` is published, which `omar down` waits for.
    drop(pid_file);
    publish(&session)?;
    Ok(())
}
/// End a session's tmux server and those its agents started.
fn end_tmux(session: &Session) {
    let _ = Command::new("tmux")
        .args(["-L", &session.tmux_server, "kill-server"])
        .output();
    crate::tmux::TmuxClient::on_server("", Some(session.tmux_server.clone())).end_private_servers();
}
/// Remove a stopped session: its tmux server, record and state directory.
fn remove_session(session: &Session) -> Result<()> {
    end_tmux(session);
    let _ = fs::remove_file(registry().join(format!("{}.json", session.name)));
    fs::remove_dir_all(&session.directory).or_else(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(error.into())
        }
    })
}
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
extern "C" fn note_interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}
/// Turn Ctrl-C into a flag the foreground loop checks, instead of the exit
/// the default disposition would be. Blocking calls restart after it.
fn watch_interrupt() {
    // SAFETY: the handler only stores to an atomic, and `signal` is called
    // once from the main thread before the loop that reads the flag.
    unsafe {
        libc::signal(
            libc::SIGINT,
            note_interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
}
/// The registry record once the daemon has published `stopped`.
/// Whether a session's daemon is still running. One this process started is
/// its child, and reaped here: `kill -0` would see its zombie as running.
fn daemon_running(pid: u32) -> bool {
    let mut status = 0;
    // SAFETY: WNOHANG never blocks; `status` is a valid out-pointer.
    match unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) } {
        0 => true,
        reaped if reaped > 0 => false,
        _ => crate::process::pid_alive(pid),
    }
}

pub(crate) fn wait_stopped(session: &Session, timeout: Duration) -> Result<Session> {
    let deadline = Instant::now() + timeout;
    loop {
        let saved: Session = match fs::read(registry().join(format!("{}.json", session.name))) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            // Gone: `omar rm` removed it while this waited.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut gone = session.clone();
                gone.state = "stopped".into();
                return Ok(gone);
            }
            Err(error) => return Err(error.into()),
        };
        if saved.state == "stopped" {
            return Ok(saved);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "shutdown is still pending; inspect omar info -s {} or explicitly use down --force",
            session.name
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn print_value(value: Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
/// The session's runs: asked of a running runtime, read from the state
/// directory of a stopped one.
fn session_runs(session: &Session) -> Vec<Value> {
    if session.state == "ready" {
        return rpc(
            session,
            json!({"op":"runs","ea":"0","all_eas":true}),
            Duration::from_secs(5),
        )
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    }
    crate::serve::stored_runs(&session.directory)
}

/// `2 paused`, `1 running, 1 paused`, or `-`. A stopped session's run that
/// was still executing when the runtime went is `interrupted`: its restart
/// pauses it at its last checkpoint.
fn runs_summary(session: &Session, runs: &[Value]) -> String {
    let (mut running, mut paused, mut interrupted) = (0, 0, 0);
    for run in runs {
        match run["status"].as_str() {
            Some("paused") => paused += 1,
            Some("starting" | "running" | "stopping" | "pausing") if session.state == "ready" => {
                running += 1
            }
            Some("starting" | "running" | "stopping" | "pausing") => interrupted += 1,
            _ => (),
        }
    }
    let parts: Vec<String> = [
        (running, "running"),
        (paused, "paused"),
        (interrupted, "interrupted"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| format!("{count} {what}"))
    .collect();
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(", ")
    }
}

fn describe_age(seconds: u64) -> String {
    match seconds {
        0..=89 => format!("{seconds}s ago"),
        90..=5399 => format!("{} min ago", seconds / 60),
        5400..=129_599 => format!("{} h ago", seconds / 3600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

/// `Started session NAME` with how to reach it; after a restart, what build
/// it moved to and which paused workflows wait for `omar resume`.
fn print_started(session: &Session, previous: Option<&Session>, json_output: bool) -> Result<()> {
    let Some(previous) = previous else {
        if json_output {
            return print_value(json!(session));
        }
        println!("Started session {}\nURL:    {}", session.name, session.url);
        if let Some(view_url) = &session.view_url {
            println!("View:   {view_url} (read-only, no credential)");
        }
        if let Some(https_url) = &session.https_url {
            println!("HTTPS:  {https_url} (sign in as {})", crate::login::user());
        }
        if let Some(socket) = &session.http_socket {
            println!(
                "Socket: {} (sign in as {})",
                socket.display(),
                crate::login::user()
            );
        }
        println!(
            "TUI:    omar attach -s {} --tui\nWeb:    omar attach -s {} --web\nStop:   omar down -s {}",
            session.name, session.name, session.name
        );
        return Ok(());
    };
    let paused: Vec<Value> = session_runs(session)
        .into_iter()
        .filter(|run| run["status"] == "paused")
        .collect();
    if json_output {
        let mut value = json!(session);
        value["previous_build"] =
            json!({"version": previous.version, "build_id": previous.build_id});
        value["paused_runs"] = json!(paused);
        return print_value(value);
    }
    let build = if session.build_id == previous.build_id {
        format!(
            "build {} ({})",
            &session.build_id[..12.min(session.build_id.len())],
            session.version
        )
    } else {
        format!(
            "build {} ({}), was {} ({})",
            &session.build_id[..12.min(session.build_id.len())],
            session.version,
            &previous.build_id[..12.min(previous.build_id.len())],
            previous.version
        )
    };
    println!(
        "Restarted session {} on {build}\nURL:    {}",
        session.name, session.url
    );
    if let Some(view_url) = &session.view_url {
        println!("View:   {view_url} (read-only, no credential)");
    }
    if let Some(https_url) = &session.https_url {
        println!("HTTPS:  {https_url} (sign in as {})", crate::login::user());
    }
    if let Some(socket) = &session.http_socket {
        println!(
            "Socket: {} (sign in as {})",
            socket.display(),
            crate::login::user()
        );
    }
    if paused.is_empty() {
        println!("No paused workflows.");
        return Ok(());
    }
    println!("Paused workflows:");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    for run in &paused {
        let team = run["team"].as_str().unwrap_or("?");
        let age = run["finished_at"]
            .as_u64()
            .map(|at| describe_age(now.saturating_sub(at)))
            .unwrap_or_default();
        let checkpoint = run["ea_id"]
            .as_u64()
            .and_then(|ea| {
                crate::checkpoint::Store::new(&crate::deploy::dir_for(
                    &session.directory,
                    ea as u32,
                    team,
                ))
                .resume_point()
                .ok()
                .flatten()
            })
            .map(|manifest| format!(" at checkpoint #{}", manifest.sequence))
            .unwrap_or_default();
        println!("  {team:<20} paused {age}{checkpoint}");
    }
    let first = paused[0]["team"].as_str().unwrap_or("TEAM");
    println!("Resume: omar resume {first} -s {}", session.name);
    Ok(())
}
fn strip_target_args(args: impl Iterator<Item = String>) -> Vec<String> {
    let mut stripped = Vec::new();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            stripped.push(arg);
            stripped.extend(args);
            break;
        }
        if matches!(arg.as_str(), "--session" | "-s" | "--ea") {
            args.next();
            continue;
        }
        if arg == "--json"
            || arg.starts_with("--session=")
            || arg.starts_with("--ea=")
            || (arg.starts_with("-s") && !arg.starts_with("--"))
        {
            continue;
        }
        stripped.push(arg);
    }
    stripped
}
/// Opening the product reuses its workspace. Creating a separate runtime
/// remains explicit through `up -s NAME` (or `up` without --web).
fn open_workspace(cli: &Cli, print_url: bool) -> Result<()> {
    let sessions = discover()?;
    let default_file = home_root().join("default-session.json");
    let remembered = fs::read(&default_file)
        .ok()
        .and_then(|b| serde_json::from_slice::<String>(&b).ok());
    if let Some(name) = &cli.session {
        anyhow::ensure!(
            sessions.iter().any(|session| &session.name == name),
            "unknown session '{name}'"
        );
    }
    let preferred = cli.session.as_deref().or(remembered.as_deref());
    let chosen = preferred
        .and_then(|name| sessions.iter().find(|s| s.name == name))
        .or_else(|| {
            sessions.iter().max_by_key(|s| {
                fs::metadata(s.directory.join("ea/0/chats.json"))
                    .and_then(|m| m.modified())
                    .ok()
            })
        });
    let session = match chosen {
        Some(session) if session.state == "ready" => session.clone(),
        Some(session) => {
            let source = fs::canonicalize(std::env::current_exe()?)?;
            let compiler = executable_on_path(crate::topology::resolve_omarc()).ok();
            relaunch(
                session,
                Some(&source),
                compiler.as_deref(),
                None,
                None,
                None,
                None,
                60,
            )?
        }
        None => {
            launch(
                cli,
                UpOptions {
                    name: Some("default".into()),
                    ..UpOptions::default()
                },
                false,
            )?
            .0
        }
    };
    topology_write_default(&default_file, &session.name)?;
    if print_url || cli.json {
        print_value(json!({"session": session.name, "url": session.url}))?;
    } else {
        println!("Reopened {}: {}", session.name, session.url);
        crate::open_browser(&session.url);
    }
    Ok(())
}
fn topology_write_default(path: &Path, name: &str) -> Result<()> {
    crate::topology::write_json_atomic(path, &name)
}

/// `omar serve` is gone; name the `omar up` that does what was asked.
fn serve_removed(
    name: Option<&String>,
    port: Option<u16>,
    no_ea: bool,
    ui: bool,
    listen: Option<SocketAddr>,
    domain: Option<&str>,
) -> anyhow::Error {
    let mut command = String::from("omar up");
    if let Some(name) = name {
        command += &format!(" -s {name}");
    }
    command += " --fg";
    if no_ea {
        command += " --no-ea";
    }
    if ui {
        command += " --ui";
    }
    match (listen, domain) {
        (Some(listen), Some(domain)) if listen.port() == 443 => {
            command += &format!(" --url https://{domain}")
        }
        (Some(listen), Some(domain)) => {
            command += &format!(" --url https://{domain}:{}", listen.port())
        }
        (Some(listen), None) if listen.ip().is_loopback() && port.is_none() => {
            command += &format!(" --url http://{listen}")
        }
        (Some(_), None) => command += " --url https://ADDRESS",
        (None, _) => {}
    }
    if let Some(port) = port {
        command += &format!(" --port {port}");
    }
    anyhow::anyhow!(
        "omar serve was removed. Use: {command}\n\
         (--fg stays in the foreground; drop it to run in the background. \
         --url https://HOST serves Mission Control with a certificate omar gets itself)"
    )
}

pub async fn dispatch(cli: &Cli) -> Option<Result<()>> {
    if !matches!(
        cli.command,
        None | Some(
            Commands::Open { .. } | Commands::Up(_) | Commands::Serve { .. } | Commands::Run(_)
        )
    ) && (cli.config.is_some() || cli.agent.is_some() || cli.spawn_metrics)
    {
        return Some(Err(anyhow::anyhow!("configuration options apply when creating a session; target an existing session without changing its configuration")));
    }
    if matches!(cli.command, Some(Commands::Attach { tui: true, .. })) {
        return Some(attach_dashboard().await);
    }
    let result = match &cli.command {
        Some(Commands::Serve { name, port, no_ea, ui, listen, domain, .. }) => Err(serve_removed(cli.session.as_ref().or(name.as_ref()), *port, *no_ea, *ui, *listen, domain.as_deref())),
        Some(Commands::SessionDaemon { directory }) => daemon(directory).await,
        Some(Commands::Passwd) => crate::vault::cli::passwd(),
        Some(Commands::Unlock) => target(cli).and_then(|s| crate::vault::cli::unlock(&s)),
        Some(Commands::Secret { action }) => {
            target(cli).and_then(|s| crate::vault::cli::secret(&s, action, cli.json))
        }
        None => Err(anyhow::anyhow!("a command is required; see omar --help")),
        Some(Commands::Open { print_url }) => open_workspace(cli, *print_url),
        Some(Commands::Up(options)) if options.web && options.name.is_none() && cli.session.is_none() && options.workdir.is_none() && options.port == UpOptions::default().port && options.view_address == UpOptions::default().view_address && !options.no_ea && !options.tui && options.startup_timeout == UpOptions::default().startup_timeout && options.url.is_none() && options.http_socket.is_none() && !options.fg && !options.ui && cli.config.is_none() && cli.agent.is_none() && !cli.spawn_metrics => open_workspace(cli, cli.json),
        Some(Commands::Up(options)) if options.fg => launch(cli, options.clone(), true).map(|_| ()),
        Some(Commands::Up(options)) => launch(cli, options.clone(), false).and_then(|(s, previous)| {
            print_started(&s, previous.as_ref(), cli.json)?;
            if options.web { crate::open_browser(&s.url); }
            if options.tui {
                // A fresh process attaches: the dashboard selects its session before Tokio starts.
                let error = Command::new(std::env::current_exe()?).args(["attach", "-s", &s.name, "--tui"]).exec();
                bail!("failed to attach: {error}");
            }
            Ok(())
        }),
        Some(Commands::Upgrade { version, timeout }) => crate::upgrade::run(version.as_deref(), *timeout).await,
        Some(Commands::Ls) => discover().and_then(|sessions| {
            let listed: Vec<(Session, Vec<Value>)> = sessions.into_iter().map(|s| { let runs = session_runs(&s); (s, runs) }).collect();
            if cli.json {
                return print_value(json!(listed.iter().map(|(s, runs)| { let mut v = json!(s); v["runs"] = json!(runs); v }).collect::<Vec<_>>()));
            }
            println!("{:<20} {:<12} {:<22} {:<26} BUILD", "NAME", "STATUS", "WORKFLOWS", "URL");
            for (s, runs) in &listed { println!("{:<20} {:<12} {:<22} {:<26} {} {}",s.name,s.state,runs_summary(s, runs),s.url,s.version,&s.build_id[..12.min(s.build_id.len())]); }
            Ok(())
        }),
        Some(Commands::Info) => target(cli).and_then(|s| {
            if matches!(s.state.as_str(), "stopped" | "failed" | "stale") { Ok(json!({"session":s, "runs": crate::serve::stored_runs(&s.directory)})) }
            else { rpc(&s,json!({"op":"overview"}),Duration::from_secs(5)) }
        }).and_then(print_value),
        Some(Commands::Attach { web: true, print_url, .. }) => target(cli).and_then(|s| {
            rpc(&s,json!({"op":"hello"}),Duration::from_secs(5))?;
            if *print_url { println!("{}",s.url); } else { crate::open_browser(&s.url); }
            Ok(())
        }),
        Some(Commands::Attach { .. }) => Err(anyhow::anyhow!("attach needs --tui or --web")),
        Some(Commands::Logs { follow, tail }) => target(cli).and_then(|s| {
            let mut command = Command::new("tail"); command.arg("-n").arg(tail.to_string());
            if *follow { command.arg("-f"); }
            anyhow::ensure!(command.arg(s.directory.join("logs/runtime.log")).status()?.success(),"reading logs failed"); Ok(())
        }),
        Some(Commands::Rm) => target(cli).and_then(|s| {
            // The destructive command: a running session is killed, not
            // paused, since nothing of it is kept.
            if !matches!(s.state.as_str(), "stopped" | "failed" | "stale") {
                rpc(&s, json!({"op":"down","force":true}), Duration::from_secs(10))?;
                wait_stopped(&s, Duration::from_secs(30))?;
            }
            remove_session(&s)?;
            if cli.json { print_value(json!({"name": s.name, "removed": true})) } else { println!("Removed session {}", s.name); Ok(()) }
        }),
        Some(Commands::Down { force, timeout }) => target(cli).and_then(|s| {
            if s.state == "stopped" { return Ok(()); }
            rpc(&s,json!({"op":"down","force":force}),Duration::from_secs(10))?;
            let saved = wait_stopped(&s, Duration::from_secs(*timeout))?;
            // `stopped` comes just before the process exits; a supervisor
            // running this as its stop command takes the exit as the end.
            let exited = Instant::now() + Duration::from_secs(5);
            while crate::process::pid_alive(saved.pid) && Instant::now() < exited {
                std::thread::sleep(Duration::from_millis(50));
            }
            let runs = crate::serve::stored_runs(&saved.directory);
            if cli.json { let mut v = json!(saved); v["runs"] = json!(runs); return print_value(v); }
            let summary = runs_summary(&saved, &runs);
            let kept = if summary == "-" { String::new() } else { format!(" {summary} workflow(s) kept.") };
            println!("Stopped session {};{kept} omar up -s {} restarts it, omar rm -s {} removes it", s.name, s.name, s.name);
            Ok(())
        }),
        Some(Commands::Run(options)) => (|| {
            // Read before any session is made for it: a bad path or input must
            // not leave one behind.
            for input in &options.inputs { anyhow::ensure!(input.contains('='), "input must be NAME=VALUE"); }
            // The runtime compiles what it is sent, so a program's imports go with it.
            let program = fs::read_to_string(&options.program)?;
            let files = crate::topology::imported_files(&options.program, &program)?;
            // No runtime selected: this run gets a session of its own, removed
            // again after a foreground run ends, or once the run cannot go on.
            let (s, owned) = match target(cli) {
                Ok(s) => {
                    anyhow::ensure!(cli.config.is_none() && cli.agent.is_none() && !cli.spawn_metrics,
                        "configuration options apply only when run creates a session");
                    (s, false)
                }
                Err(_) if cli.session.is_none() && std::env::var_os("OMAR_SESSION_ID").is_none() => {
                    let (s, _) = launch(cli, UpOptions { no_ea: true, ..UpOptions::default() }, false)?;
                    if !cli.json { eprintln!("Started session {}; omar down -s {} stops it", s.name, s.name); }
                    (s, true)
                }
                Err(error) => return Err(error),
            };
            let ea = ea_selector(cli);
            // The file name names a program whose `main` does not.
            let filename = options.program.file_name().map(|name| name.to_string_lossy().into_owned());
            // A local kit directory is named for the runtime, whose cwd differs.
            let template = options.sandbox_template.as_ref().map(|t| match Path::new(t).is_dir() {
                true => fs::canonicalize(t).map(|p| p.to_string_lossy().into_owned()),
                false => Ok(t.clone()),
            }).transpose()?;
            let body=json!({"program":program,"filename":filename,"files":files,"raw_inputs":options.inputs,"replace":options.replace,"retry_seconds":options.retry_seconds,"fast":options.fast,"checkpoint_period":options.checkpoint_period,"keep_workspaces":options.keep_workspaces,"sandbox":options.sandbox,"sandbox_template":template,"no_sandbox":options.no_sandbox});
            // A session made for a run that was never admitted goes with it.
            let discard = |error: anyhow::Error| {
                if owned {
                    let _ = rpc(&s,json!({"op":"down","force":true}),Duration::from_secs(10));
                    let _ = wait_stopped(&s, Duration::from_secs(30)).and_then(|s| remove_session(&s));
                }
                error
            };
            let start = || rpc(&s,json!({"op":"start","ea":ea,"request":body.clone()}),Duration::from_secs(120));
            let mut run = match start() {
                // The program reads the vault and the session has it locked:
                // a person at a terminal types the password, as `omar unlock`
                // asks for it; anything else is told how.
                Err(error) if error.to_string().contains(crate::grants::LOCKED) => {
                    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                        eprintln!("{error}");
                        crate::vault::cli::unlock(&s).and_then(|()| start()).map_err(discard)?
                    } else if owned {
                        return Err(discard(error.context(format!(
                            "this run's new session starts locked: start one with omar up -s NAME, \
                             unlock it with omar unlock -s NAME, then omar run -s NAME {}",
                            options.program.display()
                        ))));
                    } else {
                        return Err(error.context(format!("omar unlock -s {} unlocks it", s.name)));
                    }
                }
                result => result.map_err(discard)?,
            };
            if owned { run["session"] = json!(s.name); }
            for note in run["notes"].as_array().into_iter().flatten().filter_map(Value::as_str) { eprintln!("{note}"); }
            // One structured result: the admission record, or with --fg the terminal record.
            if !options.fg { return print_value(run); }
            let team = run["team"].as_str().unwrap_or("").to_string();
            watch_interrupt();
            let state = loop {
                // Ctrl-C ends the watching, never the run: a foreground run is
                // still the session's, and a reflex should not lose it.
                if INTERRUPTED.load(Ordering::SeqCst) {
                    eprintln!("\nDetached; {team} keeps running in session {}. omar status {team} -s {} shows it, omar stop {team} -s {} stops it", s.name, s.name, s.name);
                    return Ok(());
                }
                let Some(state)=watch(&s,json!(ea),&run["run_id"],Duration::from_secs(5))? else { continue };
                // Any ending, hard_stopped included, not a list that drifts.
                match serde_json::from_value::<crate::serve::RunStatus>(state["status"].clone()) {
                    Ok(status) if !status.is_active() => break state,
                    _ => std::thread::sleep(Duration::from_millis(200)),
                }
            };
            // A paused run is kept, not finished: its session stays up to resume it.
            if owned && state["status"] == "paused" {
                eprintln!("Session {} keeps the paused run; omar resume -s {} {} continues it", s.name, s.name, state["team"].as_str().unwrap_or(""));
            } else if owned {
                // A session made for one run goes with it.
                let _ = rpc(&s,json!({"op":"down","force":false}),Duration::from_secs(10));
                let stopped = wait_stopped(&s, Duration::from_secs(30))?;
                // The daemon publishes "stopped" just before it exits; its
                // directory goes once it has.
                let deadline = Instant::now() + Duration::from_secs(5);
                while daemon_running(stopped.pid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(50)); }
                remove_session(&stopped)?;
            }
            if state["status"] == "failed" { bail!("topology failed: {}", state["error"]); }
            if cli.json { return print_value(state); }
            println!("Topology '{}' {}", state["team"].as_str().unwrap_or(""), state["status"].as_str().unwrap_or(""));
            for (port, value) in state["outputs"].as_object().into_iter().flatten() { println!("Output {port} = {value}"); }
            for (name, value) in state["state"].as_object().into_iter().flatten() { println!("State {name} = {value}"); }
            Ok(())
        })(),
        Some(Commands::Memory) => target(cli).and_then(|s| crate::memory_wizard::run(&s.directory, |key, request|
            rpc(&s, json!({"op":"memory","ea":ea_selector(cli),"key":key,"request":request}), Duration::from_secs(10)))) ,
        Some(Commands::Runs { all_eas }) => target(cli).and_then(|s|rpc(&s,json!({"op":"runs","ea":ea_selector(cli),"all_eas":all_eas}),Duration::from_secs(5))).and_then(print_value),
        Some(Commands::Status { deployment }) => target(cli).and_then(|s|rpc(&s,json!({"op":"status","ea":ea_selector(cli),"run":deployment}),Duration::from_secs(5))).and_then(print_value),
        Some(Commands::Stop { deployment, hard }) => target(cli).and_then(|s|rpc(&s,json!({"op":if *hard {"hard_stop"} else {"stop"},"ea":ea_selector(cli),"run":deployment}),Duration::from_secs(5))).and_then(print_value),
        Some(Commands::Schedule { deployment, action, value }) => target(cli).and_then(|s| {
            // Read by the action's type, as `--input` is; omitted is a signal.
            rpc(&s, json!({"op":"schedule","ea":ea_selector(cli),"run":deployment,"action":action,"text":value}), Duration::from_secs(5))
        }).and_then(print_value),
        Some(Commands::Pause { deployment, wait }) => target(cli).and_then(|s| {
            let ea = ea_selector(cli);
            let mut state = rpc(&s,json!({"op":"pause","ea":ea,"run":deployment}),Duration::from_secs(5))?;
            // Bounded by the run's own invocation timeout: the longest a tag
            // may take to close once the pause is seen.
            let deadline = Instant::now() + Duration::from_secs(420);
            while *wait && state["status"] == "pausing" && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(200));
                if let Some(now) = watch(&s,json!(ea),&state["run_id"],Duration::from_secs(5))? { state = now; }
            }
            if *wait { anyhow::ensure!(state["status"] == "paused", "run ended {} instead of pausing", state["status"]); }
            print_value(state)
        }),
        Some(Commands::Resume { deployment }) => target(cli).and_then(|s|rpc(&s,json!({"op":"resume","ea":ea_selector(cli),"run":deployment}),Duration::from_secs(120))).and_then(print_value),
        Some(Commands::Mutate { deployment, program, dry_run, wait }) => target(cli).and_then(|s| {
            let ea = ea_selector(cli);
            let source = fs::read_to_string(program)?;
            let files = crate::topology::imported_files(program, &source)?;
            let filename = program.file_name().map(|name| name.to_string_lossy().into_owned());
            let request = json!({"program":source,"filename":filename,"files":files,"dry_run":dry_run});
            let mut state = rpc(&s,json!({"op":"mutate","ea":ea,"run":deployment,"request":request}),Duration::from_secs(120))?;
            // As long as a pause may take: the tag in progress closes first.
            let deadline = Instant::now() + Duration::from_secs(420);
            while *wait && state["mutation"]["status"] == "pending" && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(200));
                if let Some(now) = watch(&s,json!(ea),&state["run_id"],Duration::from_secs(5))? { state = now; }
            }
            if *wait && state.get("mutation").is_some() {
                anyhow::ensure!(state["mutation"]["status"] == "applied", "mutation {}: {}", state["mutation"]["status"], state["mutation"]["error"]);
            }
            print_value(state)
        }),
        Some(Commands::Rollback { deployment, checkpoint }) => target(cli).and_then(|s|rpc(&s,json!({"op":"rollback","ea":ea_selector(cli),"run":deployment,"checkpoint":checkpoint}),Duration::from_secs(10))).and_then(print_value),
        Some(Commands::Spawn{..}|Commands::List{..}|Commands::Kill{..}|Commands::Workspace{..}|Commands::Checkpoint{..}|Commands::Ea{action:EaAction::Event{..}}) => target(cli).and_then(|s| {
            let args=strip_target_args(std::env::args().skip(1));
            let value=rpc(&s,json!({"op":"exec","ea":ea_selector(cli),"cwd":std::env::current_dir()?,"args":args}),Duration::from_secs(120))?;
            if cli.json { print_value(value) } else { print!("{}",value["stdout"].as_str().unwrap_or("")); eprint!("{}",value["stderr"].as_str().unwrap_or("")); Ok(()) }
        }),
        Some(Commands::Ea { action }) => target(cli).and_then(|s| {
            let (op, timeout) = match action {
                EaAction::List => (json!({"op":"eas"}), 10),
                EaAction::Create{name,agent} => (json!({"op":"create_ea","name":name,"agent":agent}), 10),
                EaAction::Start{name} => (json!({"op":"manager_start","ea":name}), 120),
                EaAction::Event{..} => unreachable!("forwarded above"),
            };
            rpc(&s,op,Duration::from_secs(timeout))
        }).and_then(print_value),
        _ if cli.session.is_some() => Err(anyhow::anyhow!("this internal/setup command does not accept --session")),
        _ => return None,
    };
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_answer_does_not_end_the_watching_of_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let mut session: Session = serde_json::from_value(json!({
            "name":"s","protocol":PROTOCOL,"incarnation":"i","state":"ready","url":"",
            "pid":std::process::id(),"socket":socket,"directory":dir.path(),"executable":"",
            "source_executable":"","version":"","build_id":"","tmux_server":""
        }))
        .unwrap();
        let daemon = std::thread::spawn(move || {
            // The first question gets no answer; the second does; the third is refused.
            let (unanswered, _) = listener.accept().unwrap();
            for said in [
                json!({"result":{"status":"running"}}),
                json!({"error":"no such run"}),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                read_frame_bytes(&stream).unwrap();
                let mut answer = json!({"id":"s","incarnation":"i"});
                for (key, value) in said.as_object().unwrap() {
                    answer[key] = value.clone();
                }
                stream.write_all(&encode_frame(&answer).unwrap()).unwrap();
            }
            drop(unanswered);
        });
        let ask =
            |session: &Session| watch(session, json!(0), &json!("r"), Duration::from_millis(200));
        // A late answer hands control back, so that Ctrl-C and deadlines still count.
        assert!(ask(&session).unwrap().is_none());
        assert_eq!(ask(&session).unwrap().unwrap()["status"], "running");
        assert!(ask(&session)
            .unwrap_err()
            .to_string()
            .contains("no such run"));
        daemon.join().unwrap();
        // Nobody listens any more, or the session's process is gone.
        assert!(ask(&session).is_err());
        session.pid = u32::MAX / 2;
        let _silent = std::os::unix::net::UnixListener::bind(dir.path().join("t.sock")).unwrap();
        session.socket = dir.path().join("t.sock");
        assert!(ask(&session).is_err());
    }

    #[test]
    fn a_failed_start_shows_this_attempts_last_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("runtime.log");
        let earlier = "Error: an older start\n";
        fs::write(
            &log,
            format!("{earlier}Starting manager agent (OMAR agent 0)...\nError: cannot listen on 0.0.0.0:8080: port 8080 is already in use\n\nCaused by:\n    Address already in use (os error 98)\n"),
        )
        .unwrap();
        assert_eq!(
            startup_error(&log, earlier.len() as u64).unwrap(),
            ": cannot listen on 0.0.0.0:8080: port 8080 is already in use\n\nCaused by:\n    Address already in use (os error 98)"
        );
        let all = fs::metadata(&log).unwrap().len();
        assert_eq!(startup_error(&log, all), None);
    }

    #[test]
    fn a_url_gives_the_address_to_bind_and_the_certificate() {
        let https = |url: &str, host: &str, listen: &str| Endpoint::Https {
            url: url.into(),
            host: host.into(),
            listen: listen.parse().unwrap(),
        };
        for (text, expected) in [
            // A domain: every interface, Let's Encrypt.
            (
                "https://omar.example.com",
                https(
                    "https://omar.example.com",
                    "omar.example.com",
                    "0.0.0.0:443",
                ),
            ),
            (
                "https://Omar.Example.COM/",
                https(
                    "https://omar.example.com",
                    "omar.example.com",
                    "0.0.0.0:443",
                ),
            ),
            (
                "https://omar.example.com:8443",
                https(
                    "https://omar.example.com:8443",
                    "omar.example.com",
                    "0.0.0.0:8443",
                ),
            ),
            (
                "https://omar.example.com:443",
                https(
                    "https://omar.example.com",
                    "omar.example.com",
                    "0.0.0.0:443",
                ),
            ),
            // An IP, perhaps a cloud NAT's, so not on an interface: every one.
            (
                "https://203.0.113.10",
                https("https://203.0.113.10", "203.0.113.10", "0.0.0.0:443"),
            ),
            (
                "https://[2001:db8::1]:8443",
                https("https://[2001:db8::1]:8443", "2001:db8::1", "[::]:8443"),
            ),
            // Loopback stays on loopback.
            (
                "https://127.0.0.1:18443",
                https("https://127.0.0.1:18443", "127.0.0.1", "127.0.0.1:18443"),
            ),
            (
                "https://localhost:18443",
                https("https://localhost:18443", "localhost", "127.0.0.1:18443"),
            ),
            (
                "http://localhost:8080",
                Endpoint::Plain("127.0.0.1:8080".parse().unwrap()),
            ),
            (
                "http://127.0.0.1",
                Endpoint::Plain("127.0.0.1:80".parse().unwrap()),
            ),
            (
                "http://[::1]:8080",
                Endpoint::Plain("[::1]:8080".parse().unwrap()),
            ),
        ] {
            assert_eq!(Endpoint::parse(text).unwrap(), expected, "{text}");
        }
        assert!(matches!(
            certificate("omar.example.com"),
            crate::tls::Source::Acme { .. }
        ));
        for host in ["203.0.113.10", "2001:db8::1", "localhost"] {
            assert!(
                matches!(certificate(host), crate::tls::Source::SelfSigned { .. }),
                "{host}"
            );
        }
    }

    #[test]
    fn a_url_that_is_not_just_an_address_or_is_public_plain_http_is_refused() {
        for (text, reason) in [
            ("http://203.0.113.10:8080", "plain HTTP"),
            ("http://omar.example.com", "plain HTTP"),
            ("http://0.0.0.0:8080", "browsers use"),
            ("https://0.0.0.0", "browsers use"),
            ("https://[::]:443", "browsers use"),
            ("https://omar.example.com/mc", "only scheme"),
            ("https://omar.example.com/?a=1", "only scheme"),
            ("https://omar.example.com#top", "only scheme"),
            ("https://root@omar.example.com", "only scheme"),
            ("https://", "only scheme"),
            ("omar.example.com", "must start with"),
            ("ftp://omar.example.com", "must start with"),
            ("https://omar.example.com:0", "bad port"),
            ("https://omar.example.com:99999", "bad port"),
            ("https://omar.example.com:", "bad port"),
            ("https://do..ai", "bad host"),
            ("https://omar_example.com", "bad host"),
            ("https://[not-v6]", "bad IPv6"),
        ] {
            let error = Endpoint::parse(text).unwrap_err().to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
    }

    #[test]
    fn https_saved_by_serve_listen_restarts_as_a_url() {
        let legacy = |json: &str| serde_json::from_str::<LegacyHttps>(json).unwrap().url();
        assert_eq!(
            legacy(r#"{"listen":"0.0.0.0:443","domain":"omar.example.com"}"#).unwrap(),
            "https://omar.example.com"
        );
        assert_eq!(
            legacy(r#"{"listen":"0.0.0.0:8443","domain":"omar.example.com"}"#).unwrap(),
            "https://omar.example.com:8443"
        );
        // Its own certificate files are no longer taken: the IP gets a self-signed one.
        assert_eq!(
            legacy(r#"{"listen":"10.0.1.5:8443","cert":"/c.pem","key":"/k.pem"}"#).unwrap(),
            "https://10.0.1.5:8443"
        );
        // On every interface, no URL says which name browsers used.
        let error = legacy(r#"{"listen":"0.0.0.0:443","cert":"/c.pem","key":"/k.pem"}"#);
        assert!(error.unwrap_err().to_string().contains("--url https://"));
    }

    #[test]
    fn serve_names_the_up_that_replaces_it() {
        let name = "old".to_string();
        let said = |listen: Option<&str>, domain| {
            serve_removed(
                Some(&name),
                None,
                true,
                false,
                listen.map(|l| l.parse().unwrap()),
                domain,
            )
            .to_string()
        };
        assert!(said(None, None).contains("Use: omar up -s old --fg --no-ea\n"));
        assert!(said(Some("0.0.0.0:443"), Some("omar.example.com"))
            .contains("omar up -s old --fg --no-ea --url https://omar.example.com\n"));
        assert!(said(Some("0.0.0.0:8443"), Some("omar.example.com"))
            .contains("--url https://omar.example.com:8443\n"));
        assert!(said(Some("127.0.0.1:8080"), None).contains("--url http://127.0.0.1:8080\n"));
        assert!(said(Some("0.0.0.0:443"), None).contains("--url https://ADDRESS\n"));
    }

    #[test]
    fn adapter_settings_survive_new_sessions_but_runtime_identity_does_not() {
        for name in [
            "OMAR_JEV_MODEL",
            "OMAR_JEV_ON_ERROR",
            "TYPESAFE_API_KEY",
            "OMAR_SBX_BIN",
            "OMAR_MANAGED_CONFIG",
            "OMAR_UPGRADE_SERVICE_CONFIG",
            "OMAR_PROVIDED_KEYS",
            "PATH",
        ] {
            assert!(
                !runtime_environment_key(std::ffi::OsStr::new(name)),
                "{name}"
            );
        }
        for name in [
            "OMAR_HOME",
            "OMAR_SESSION_ID",
            "OMAR_STATE_DIR",
            "OMARC_BIN",
            "TMUX",
            "TMUX_PANE",
        ] {
            assert!(
                runtime_environment_key(std::ffi::OsStr::new(name)),
                "{name}"
            );
        }
    }

    /// How an upgrade service tells a build that could ask it for the next
    /// upgrade from one that could not: keep the name in the help.
    #[test]
    fn upgrade_help_names_the_service_config() {
        let help = Cli::try_parse_from(["omar", "upgrade", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("OMAR_UPGRADE_SERVICE_CONFIG"), "{help}");
    }

    #[test]
    fn help_is_hierarchical_without_session_resolution() {
        for (group, children) in [
            ("workspace", vec!["list", "show", "snapshot", "restore"]),
            ("ea", vec!["create", "list", "start", "event"]),
        ] {
            let error = Cli::try_parse_from(["omar", group, "--help"])
                .err()
                .unwrap();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            for child in children {
                assert!(error.to_string().contains(child));
            }
            assert!(Cli::try_parse_from(["omar", group]).is_err());
        }
        let help = Cli::try_parse_from(["omar", "ea", "event", "schedule", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("--session"));
        assert!(help.contains("--ea"));
        assert!(help.contains("--receiver"));
    }

    #[test]
    fn forwarding_removes_target_flags_but_preserves_literal_payload() {
        let args = [
            "-souter",
            "--ea=2",
            "--json",
            "spawn",
            "worker",
            "--",
            "--session=payload",
        ];
        assert_eq!(
            strip_target_args(args.into_iter().map(String::from)),
            ["spawn", "worker", "--", "--session=payload"]
        );
    }

    #[test]
    fn a_fragmented_schema_bundle_survives_a_nonblocking_accepted_socket() {
        let (receiver, mut sender) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        let files = json!({"schemas/decision.json": "x".repeat(65536)});
        let operation = json!({"op":"start", "request":{"files": files}});
        let frame = serde_json::to_vec(&Request {
            protocol: PROTOCOL,
            id: "test".into(),
            incarnation: "test".into(),
            operation: operation.clone(),
        })
        .unwrap();
        let writer = std::thread::spawn(move || {
            sender.write_all(&frame[..128]).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            sender.write_all(&frame[128..]).unwrap();
            sender.write_all(b"\n").unwrap();
        });
        let (request, _) = read_control_request(&receiver).unwrap();
        writer.join().unwrap();
        assert_eq!(request.operation, operation);
    }

    #[test]
    fn control_frames_are_bounded_and_complete() {
        assert!(read_frame(&b"{}"[..]).is_err());
        assert_eq!(read_frame(&b"{}\n"[..]).unwrap(), json!({}));
        assert!(read_frame(vec![b'x'; MAX_FRAME as usize + 1].as_slice()).is_err());
    }

    #[test]
    fn vault_secrets_stay_in_the_wiped_frame_never_in_a_value() {
        let request = |operation: Value| {
            encode_frame(&json!({"protocol": PROTOCOL, "id": "s", "incarnation": "i", "operation": operation}))
                .unwrap()
        };
        let frame = request(json!({"op": "secret_set", "name": "k", "value": "U0VOVElORUw="}));
        assert_eq!(frame.capacity(), frame.len());
        assert_eq!(*frame.last().unwrap(), b'\n');
        let parsed = parse_request(&read_frame_bytes(frame.as_slice()).unwrap()).unwrap();
        assert_eq!(parsed.operation, json!({"op": "secret_set"}));
        let other = parse_request(&request(json!({"op": "hello", "x": 1}))).unwrap();
        assert_eq!(other.operation, json!({"op": "hello", "x": 1}));
        // Frames longer than one read grow without loss; reading stops at the newline.
        let big = request(json!({"op": "hello", "pad": "x".repeat(20_000)}));
        let mut two = big.to_vec();
        two.extend_from_slice(b"{}\n");
        assert_eq!(
            read_frame_bytes(two.as_slice()).unwrap().as_slice(),
            big.as_slice()
        );
    }
}
