//! File-driven startup and authenticated loopback control. SDK callers that use
//! run/run_until keep their existing, non-file-driven lifecycle.
use super::{platform, run_prepared};
use crate::{
    Error, Result,
    config::Config,
    gateway::{Gateway, GatewaySnapshots, Resources},
    plugin::Registry,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const MAX_MESSAGE: u64 = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const RELOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Load and validate a file and its JS exports, without requiring API secrets.
pub async fn load_config(path: impl AsRef<Path>) -> Result<(Config, Registry)> {
    let path = path.as_ref();
    let (config, tools) = crate::server_tools::load_config(path)?;
    let mut registry = Registry::builtins();
    if let Some(tools) = tools {
        registry.register_server_tools(tools)?;
    }
    crate::javascript::install(
        &mut registry,
        &config.javascript,
        path.parent().unwrap_or_else(|| Path::new(".")),
    )
    .await?;
    config.validate(&registry)?;
    crate::token_counting::validate_files(&config.token_counting)?;
    Ok((config, registry))
}

// Canonicalize the directory, not the file: atomic-save/rename and temporarily
// invalid or missing TOML files must still identify the same control endpoint.
fn absolute_config(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let name = absolute
        .file_name()
        .ok_or_else(|| Error::Config("configuration path must name a file".into()))?;
    Ok(absolute
        .parent()
        .expect("absolute file path has a parent")
        .canonicalize()?
        .join(name))
}
fn control_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".control.json");
    name.into()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    pid: u32,
    address: SocketAddr,
    token: String,
}
fn read_endpoint(path: &Path) -> Result<Endpoint> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_MESSAGE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MESSAGE {
        return Err(Error::Config("oversized control file".into()));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    token: String,
    command: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    ok: bool,
    message: String,
}

struct ControlFile {
    path: PathBuf,
    token: String,
}
impl Drop for ControlFile {
    fn drop(&mut self) {
        // Never unlink another instance's/replacement metadata.
        if let Ok(endpoint) = read_endpoint(&self.path)
            && endpoint.token == self.token
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
struct ControlServer {
    listener: TcpListener,
    file: ControlFile,
}
impl ControlServer {
    async fn bind(config_path: &Path) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut random = [0u8; 32];
        getrandom::fill(&mut random)
            .map_err(|_| Error::Config("cannot generate control authentication token".into()))?;
        let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let endpoint = Endpoint {
            pid: std::process::id(),
            address: listener.local_addr()?,
            token: token.clone(),
        };
        let path = control_path(config_path);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options.open(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                Error::Config(format!(
                    "control file {} already exists; another instance may be running. Remove a stale file only after confirming that its process has exited",
                    path.display(),
                ))
            } else { Error::Io(error) }
        })?;
        let bytes = serde_json::to_vec(&endpoint)?;
        // create_new is the ownership claim. On partial publication, only this
        // creator removes the file; no other startup may replace a stale claim.
        if let Err(error) = output.write_all(&bytes).and_then(|_| output.flush()) {
            drop(output);
            let _ = fs::remove_file(&path);
            return Err(error.into());
        }
        drop(output);
        Ok(Self {
            listener,
            file: ControlFile { path, token },
        })
    }
    async fn serve(
        self,
        path: PathBuf,
        snapshots: GatewaySnapshots,
        shutdown: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let commands = async {
            loop {
                let (mut socket, _) = match self.listener.accept().await {
                    Ok(connection) => connection,
                    Err(error) => return Err(Error::Io(error)),
                };
                let result = self.command(&mut socket, &path, &snapshots).await;
                if let Err(error) = result {
                    tracing::warn!(%error, "control request failed");
                }
            }
        };
        tokio::select! {
            biased;
            result = shutdown => result,
            result = commands => result,
        }
    }
    async fn command(
        &self,
        socket: &mut TcpStream,
        path: &Path,
        snapshots: &GatewaySnapshots,
    ) -> Result<()> {
        let command: Command = timeout(IO_TIMEOUT, read_message(&mut *socket))
            .await
            .map_err(|_| Error::Timeout("control request"))??;
        if !same_token(command.token.as_bytes(), self.file.token.as_bytes()) {
            return write_reply(
                socket,
                Reply {
                    ok: false,
                    message: "unauthorized control request".into(),
                },
            )
            .await;
        }
        let result = if command.command == "reload" {
            replace_config(path, snapshots).await
        } else {
            Err(Error::Config("unsupported control command".into()))
        };
        let reply = match result {
            Ok(()) => {
                tracing::info!(config=%path.display(), "configuration reloaded");
                Reply {
                    ok: true,
                    message: "configuration reloaded".into(),
                }
            }
            Err(error) => {
                tracing::warn!(%error, "configuration reload rejected; previous configuration retained");
                Reply {
                    ok: false,
                    message: format!("{error}; previous configuration retained"),
                }
            }
        };
        write_reply(socket, reply).await
    }
}
fn same_token(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}
async fn read_message<T: serde::de::DeserializeOwned>(reader: impl AsyncRead + Unpin) -> Result<T> {
    let mut reader = BufReader::new(reader.take(MAX_MESSAGE + 1));
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    if line.len() as u64 > MAX_MESSAGE || !line.ends_with('\n') {
        return Err(Error::Config("invalid or oversized control message".into()));
    }
    Ok(serde_json::from_str(&line)?)
}
async fn write_reply(socket: &mut TcpStream, reply: Reply) -> Result<()> {
    let mut bytes = serde_json::to_vec(&reply)?;
    // Keep error reports bounded even for very large invalid TOML lines.
    if bytes.len() as u64 >= MAX_MESSAGE {
        bytes = serde_json::to_vec(&Reply {
            ok: false,
            message: "reload failed; previous configuration retained (see server logs)".into(),
        })?;
    }
    bytes.push(b'\n');
    timeout(IO_TIMEOUT, socket.write_all(&bytes))
        .await
        .map_err(|_| Error::Timeout("control reply"))??;
    Ok(())
}

/// Run a file-backed instance with a reload endpoint beside its configuration.
pub async fn run_config(path: impl AsRef<Path>) -> Result<()> {
    let path = absolute_config(path.as_ref())?;
    let signals = platform::ShutdownSignals::new()?;
    let (config, registry) = load_config(&path).await?;
    config.validate_secrets()?;
    let resources = Resources::new(&config);
    let gateways = (0..config.workers)
        .map(|_| Gateway::prepare(config.clone(), registry.clone(), resources.clone(), None))
        .collect::<Result<Vec<_>>>()?;
    for gateway in &gateways {
        gateway.commit_prepared_state();
    }
    let listener = platform::bind_listener(config.listen)?;
    let snapshots = Arc::new(arc_swap::ArcSwap::from_pointee(gateways));
    let control = ControlServer::bind(&path).await?;
    run_prepared(
        snapshots.clone(),
        listener,
        control.serve(path, snapshots, signals.wait()),
    )
    .await
}
async fn replace_config(path: &Path, snapshots: &GatewaySnapshots) -> Result<()> {
    let (config, registry) = load_config(path).await?;
    config.validate_secrets()?;
    let current = snapshots.load()[0].clone();
    let old = current.config();
    for (name, changed) in [
        ("listen", config.listen != old.listen),
        ("workers", config.workers != old.workers),
        (
            "max_connections",
            config.max_connections != old.max_connections,
        ),
        ("max_inflight", config.max_inflight != old.max_inflight),
        ("max_reading", config.max_reading != old.max_reading),
        (
            "max_buffered_body_bytes",
            config.max_buffered_body_bytes != old.max_buffered_body_bytes,
        ),
    ] {
        if changed {
            return Err(Error::Config(format!(
                "{name} cannot be reloaded; restart required"
            )));
        }
    }
    // Preparation is all-or-nothing. Keep the SAME admission semaphores so old
    // SSE streams continue counting against the new generation's global limits.
    let previous_workers = snapshots.load_full();
    let next = previous_workers
        .iter()
        .map(|previous| {
            Gateway::prepare(
                config.clone(),
                registry.clone(),
                current.resources.clone(),
                Some(previous),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    for gateway in &next {
        gateway.commit_prepared_state();
    }
    let previous = snapshots.swap(Arc::new(next));
    drop(previous);
    Ok(())
}

/// Ask the instance associated with this path to reload, and await its result.
/// The client deliberately does not parse TOML or read upstream secret values.
pub async fn reload_config(path: impl AsRef<Path>) -> Result<()> {
    let path = control_path(&absolute_config(path.as_ref())?);
    let endpoint = read_endpoint(&path).map_err(|error| {
        if matches!(&error, Error::Io(error) if error.kind() == io::ErrorKind::NotFound) {
            Error::Config(format!(
                "no running instance found: {} does not exist",
                path.display()
            ))
        } else {
            error
        }
    })?;
    if !endpoint.address.ip().is_loopback()
        || endpoint.token.len() != 64
        || !endpoint.token.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::Config("invalid local control endpoint".into()));
    }
    timeout(RELOAD_TIMEOUT, async {
        let mut socket = TcpStream::connect(endpoint.address).await.map_err(|error| {
            Error::Config(format!(
                "cannot reach instance PID {} via {}: {error}; check the server and confirm it has exited before removing stale control metadata",
                endpoint.pid, path.display(),
            ))
        })?;
        let mut command = serde_json::to_vec(&Command {
            token: endpoint.token,
            command: "reload".into(),
        })?;
        command.push(b'\n');
        socket.write_all(&command).await?;
        let reply: Reply = read_message(&mut socket).await?;
        if reply.ok {
            Ok(())
        } else {
            Err(Error::Config(reply.message))
        }
    })
    .await
    .map_err(|_| Error::Timeout("reload acknowledgement; check server logs before retrying"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "restai-control-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[tokio::test]
    async fn control_file_is_private_exclusive_and_removed_on_drop() {
        let directory = Directory::new();
        let path = directory.0.join("restai.toml");
        let server = ControlServer::bind(&path).await.unwrap();
        let bytes = fs::read(control_path(&path)).unwrap();
        let endpoint: Endpoint = serde_json::from_slice(&bytes).unwrap();
        assert!(endpoint.address.ip().is_loopback());
        assert_eq!(endpoint.token.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(control_path(&path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(ControlServer::bind(&path).await.is_err());
        assert_eq!(fs::read(control_path(&path)).unwrap(), bytes);
        drop(server);
        assert!(!control_path(&path).exists());
        drop(ControlServer::bind(&path).await.unwrap());
    }
    #[tokio::test]
    async fn control_authentication_and_error_do_not_stop_control_loop() {
        let directory = Directory::new();
        let path = directory.0.join("restai.toml");
        let server = ControlServer::bind(&path).await.unwrap();
        let address = server.listener.local_addr().unwrap();
        let token = server.file.token.clone();
        let stop = tokio_util::sync::CancellationToken::new();
        let signal = stop.clone();
        let snapshots = Arc::new(arc_swap::ArcSwap::from_pointee(Vec::new()));
        let task = tokio::spawn(server.serve(path.clone(), snapshots, async move {
            signal.cancelled().await;
            Ok(())
        }));
        for (token, message) in [
            ("wrong".to_string(), "unauthorized"),
            (token, "unsupported"),
        ] {
            let mut socket = TcpStream::connect(address).await.unwrap();
            let mut bytes = serde_json::to_vec(&Command {
                token,
                command: "unknown".into(),
            })
            .unwrap();
            bytes.push(b'\n');
            socket.write_all(&bytes).await.unwrap();
            let reply: Reply = read_message(&mut socket).await.unwrap();
            assert!(!reply.ok);
            assert!(reply.message.contains(message));
        }
        stop.cancel();
        timeout(IO_TIMEOUT, task).await.unwrap().unwrap().unwrap();
        assert!(!control_path(&path).exists());
    }
    #[tokio::test]
    async fn protocol_rejects_oversized_and_unterminated_messages() {
        for bytes in [vec![b'x'; MAX_MESSAGE as usize + 1], b"{}".to_vec()] {
            assert!(read_message::<Reply>(bytes.as_slice()).await.is_err());
        }
    }
    #[test]
    fn config_identity_survives_file_removal() {
        let directory = Directory::new();
        let path = directory.0.join("restai.toml");
        fs::write(&path, "").unwrap();
        let before = absolute_config(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(before, absolute_config(&before).unwrap());
    }
}
