//! The accept loop discards connection errors. Exercise its actual handler on
//! accepted sockets so neither a failed connect nor an arbitrary EOF can pass.

use super::*;
use crate::client::{IpcClient, IpcClientConfig, IpcClientError};
use crate::unix_sec::current_euid;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as BlockingStream;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

const OWNER: u32 = 20001;
const FOREIGN: u32 = 20002;
const SOCKET: &str = "/fixture/peer.sock";

struct Service(AtomicUsize);

impl IpcServiceHandler for Service {
    fn handle_rpc<'a>(
        &'a self,
        request: ClientRequest,
        version: u32,
        _: bool,
    ) -> Pin<Box<dyn Future<Output = ServerAnswer> + Send + 'a>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(version, PROTOCOL_VERSION_V2);
        assert_eq!(request.args, ["list-monitors"]);
        Box::pin(async { ServerAnswer::ok("accepted", "fixture") })
    }

    fn initial_subscribe_events<'a>(
        &'a self,
        _: &'a [ServerEventType],
    ) -> Pin<Box<dyn Future<Output = Vec<ServerEvent>> + Send + 'a>> {
        panic!("unexpected subscription")
    }
}

fn rpc(path: PathBuf) -> Result<ServerAnswer, IpcClientError> {
    let mut config = IpcClientConfig::new(path);
    config.session_token = Some("fixture-only".into());
    config.require_session_token = true;
    IpcClient::new(config).send_request(&ClientRequest::new(
        vec!["list-monitors".into()],
        String::new(),
        None,
        None,
    ))
}

fn mismatch(error: &io::Error, local: u32, remote: u32) {
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        error.to_string(),
        format!("IPC peer UID mismatch: expected {local}, got {remote}")
    );
}

fn foreign() -> io::Result<()> {
    assert_eq!(current_euid(), FOREIGN);
    match rpc(SOCKET.into()) {
        Err(IpcClientError::PeerAuth(error)) => mismatch(&error, FOREIGN, OWNER),
        other => panic!("expected client peer rejection, got {other:?}"),
    }
    // Bypass client-side authentication only for this second, silent probe.
    let mut stream = BlockingStream::connect(SOCKET)?;
    stream.set_read_timeout(Some(IPC_IO_TIMEOUT))?;
    assert_eq!(stream.read(&mut [0])?, 0);
    println!("foreign: client UID rejection and silent server close verified");
    Ok(())
}

async fn owner(path: &Path, cross_uid: bool) -> io::Result<()> {
    // A standalone fixture, never a production HardenedSocketDir or token.
    let listener = UnixListener::bind(path)?;
    if cross_uid {
        fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    }
    let service = Arc::new(Service(AtomicUsize::new(0)));
    let mut config = IpcServerConfig::new(path.into(), "fixture");
    config.require_session_token = true;
    let state = Arc::new(ServerShared {
        io_timeout: config.io_timeout,
        require_session_token: config.require_session_token,
        read_only: config.read_only,
        server_version_and_hash: config.server_version_and_hash,
        session_token: Some("fixture-only".into()),
        hub: SubscriberHub::new(),
        rpc_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_RPCS)),
        handler: service.clone(),
    });
    let address = path.to_owned();
    let client = tokio::task::spawn_blocking(move || rpc(address));
    let (stream, _) = listener.accept().await?;
    handle_connection(stream, state.clone()).await?;
    let answer = client.await?.map_err(io::Error::other)?;
    assert_eq!(answer.exit_code, 0);
    assert_eq!(answer.stdout, "accepted");
    assert_eq!(service.0.load(Ordering::SeqCst), 1);

    if cross_uid {
        fs::File::create_new("/fixture/ready")?;
        // Keep the first socket open to observe EOF independently of server auth.
        let (mut passive, _) = listener.accept().await?;
        assert_eq!(passive.peer_cred()?.uid(), FOREIGN);
        assert_eq!(passive.read(&mut [0]).await?, 0);
        let (silent, _) = listener.accept().await?;
        assert_eq!(silent.peer_cred()?.uid(), FOREIGN);
        match handle_connection(silent, state).await {
            Err(error) => mismatch(&error, OWNER, FOREIGN),
            Ok(()) => panic!("foreign connection accepted"),
        }
        assert_eq!(service.0.load(Ordering::SeqCst), 1);
        println!("owner: same-UID RPC, zero client bytes and server UID rejection verified");
    }
    Ok(())
}

#[tokio::test]
async fn mutual_uid() -> io::Result<()> {
    let role = std::env::var_os("AERO_PEER_FIXTURE");
    let tmp;
    let path = match role.as_deref().and_then(|s| s.to_str()) {
        Some("foreign") => return foreign(),
        Some("owner") => {
            assert_eq!(current_euid(), OWNER);
            PathBuf::from(SOCKET)
        }
        None if role.is_none() => {
            tmp = tempfile::tempdir()?;
            tmp.path().join("peer.sock")
        }
        _ => panic!("unknown fixture role"),
    };
    tokio::time::timeout(Duration::from_secs(30), owner(&path, role.is_some())).await?
}
