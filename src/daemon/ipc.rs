use std::{io, path::PathBuf, time::Duration};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    task::{JoinHandle, JoinSet},
};
use uuid::Uuid;

use super::{
    DaemonServer, DaemonStatus, GrantOwner, InstanceMetadata, JobRef, PromptReceipt,
    RuntimeSettings, RuntimeSettingsPatch, UplinkInfo,
};
#[cfg(unix)]
#[path = "ipc/unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "ipc/windows.rs"]
mod transport;
use crate::{
    config::{MemoryProfileId, MemoryRevision},
    control::{Envelope, SessionResetOutcome, Update},
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
};

pub const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpcWireRequest {
    pub protocol_version: u32,
    pub request: IpcRequest,
}

/// Closed request set. Approvals and credential access stay local.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum IpcRequest {
    Status,
    Prompt {
        text: String,
    },
    Observe(CaptureRequest),
    ObserveRoi {
        request: CaptureRequest,
        roi: Rect,
    },
    /// Capture through the HUD owner for a benchmark. Unlike `Observe`, this
    /// does not replace the client's or the session's current observation.
    BenchCapture(CaptureRequest),
    Submit {
        envelope: Envelope,
        update: Update,
        #[serde(default)]
        owner: Option<GrantOwner>,
    },
    Pause,
    Resume,
    Stop,
    ResetSession,
    UpdateSettings(RuntimeSettingsPatch),
    ReplayHistory {
        session_id: Uuid,
        #[serde(default)]
        timestamp_ms: Option<u64>,
    },
    MemoryRead {
        profile: Option<MemoryProfileId>,
    },
    MemoryAppend {
        profile: Option<MemoryProfileId>,
        entry: String,
    },
    MemoryForget {
        profile: Option<MemoryProfileId>,
        #[serde(default)]
        revision: Option<MemoryRevision>,
        index: usize,
    },
    MemoryReload,
    UplinkList,
    UplinkPrompt {
        name: String,
        text: String,
    },
    UplinkCancel {
        job_ref: JobRef,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcResponse {
    Status(DaemonStatus),
    Accepted,
    CommandOutcome(crate::control::CommandOutcome),
    Submitted(crate::host::SubmissionOutcome),
    Planned {
        #[serde(default)]
        observation_id: Option<u64>,
        #[serde(default)]
        planned_steps: Option<usize>,
    },
    Busy {
        owner: GrantOwner,
    },
    Observation {
        observation_id: u64,
        bounds: Rect,
        image: Vec<u8>,
        /// Wall-clock capture time in milliseconds since the Unix epoch.
        #[serde(default)]
        captured_at_ms: Option<u64>,
        #[serde(default)]
        monitors: Vec<MonitorInfo>,
        #[serde(default)]
        active_window: Option<WindowInfo>,
        #[serde(default)]
        pointer: Option<PointerState>,
    },
    Settings(RuntimeSettings),
    Reset(SessionResetOutcome),
    Memory {
        profile: MemoryProfileId,
        revision: MemoryRevision,
        entries: Vec<String>,
    },
    Uplinks(Vec<UplinkInfo>),
    Prompted(PromptReceipt),
    Error {
        code: String,
        message: String,
    },
}

pub trait DaemonIpc: Send + Sync {
    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>>;
}

pub fn default_ipc_endpoint() -> PathBuf {
    #[cfg(unix)]
    {
        crate::config::default_config_dir()
            .map(|dir| transport::resolve_endpoint(dir.join("run").join("deskdive.sock")))
            .unwrap_or_else(|| {
                PathBuf::from(format!("/tmp/deskdive-{}/deskdive.sock", transport::uid()))
            })
    }
    #[cfg(windows)]
    {
        let user = transport::user_sid().unwrap_or_default();
        PathBuf::from(format!(r"\\.\pipe\deskdive-ipc-{user}"))
    }
}

#[derive(Clone, Debug)]
pub struct LocalIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
}

impl LocalIpcClient {
    pub fn new(endpoint: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: IPC_CLIENT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn connect_default() -> Self {
        Self::new(default_ipc_endpoint())
    }

    pub fn endpoint(&self) -> &std::path::Path {
        &self.endpoint
    }
}

impl DaemonIpc for LocalIpcClient {
    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async move {
            tokio::time::timeout(self.timeout, async {
                let mut stream = transport::connect(&self.endpoint).await?;
                let wire = IpcWireRequest {
                    protocol_version: crate::host::IPC_PROTOCOL_VERSION,
                    request,
                };
                send(&mut stream, &wire, MAX_REQUEST).await?;
                receive(&mut stream, MAX_RESPONSE).await
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC request timed out"))?
        })
    }
}

// One big-endian u32 length and one MessagePack object per direction. Only
// responses carry screenshots. Bound the length before allocating the frame.
const MAX_REQUEST: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 64 * 1024 * 1024;

async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let bytes = rmp_serde::to_vec_named(value).map_err(io::Error::other)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC frame too large",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

async fn receive_bytes(stream: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame too large",
        ));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn receive<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> io::Result<T> {
    let bytes = receive_bytes(stream, limit).await?;
    rmp_serde::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Bind synchronously so a successful return means this instance owns the endpoint.
pub fn spawn_ipc_server(
    endpoint: impl Into<PathBuf>,
    server: DaemonServer,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let mut listener = transport::Listener::bind(endpoint.into(), server.instance())?;
    let cancel = server.cancellation_token();
    let guard = cancel.clone().drop_guard();
    let background = server.run_background();
    Ok(tokio::spawn(async move {
        let _guard = guard;
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    clients.abort_all();
                    background.await.map_err(io::Error::other)?;
                    return Ok(());
                },
                Some(_) = clients.join_next() => {},
                stream = listener.accept() => {
                    let stream = stream?;
                    clients.spawn(serve(stream, server.clone()));
                }
            }
        }
    }))
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    server: DaemonServer,
) -> io::Result<()> {
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        receive_bytes(&mut stream, MAX_REQUEST),
    )
    .await??;
    let request = match rmp_serde::from_slice::<IpcWireRequest>(&bytes) {
        Ok(wire) => {
            if wire.protocol_version == crate::host::IPC_PROTOCOL_VERSION
                || matches!(wire.request, IpcRequest::Status)
            {
                wire.request
            } else {
                let response = IpcResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "IPC protocol v{} required",
                        crate::host::IPC_PROTOCOL_VERSION
                    ),
                };
                return send(&mut stream, &response, MAX_RESPONSE).await;
            }
        }
        Err(_) => match rmp_serde::from_slice::<IpcRequest>(&bytes) {
            Ok(IpcRequest::Status) => IpcRequest::Status,
            Ok(_) => {
                let response = IpcResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "IPC protocol v{} required",
                        crate::host::IPC_PROTOCOL_VERSION
                    ),
                };
                return send(&mut stream, &response, MAX_RESPONSE).await;
            }
            Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
        },
    };
    let shutdown = matches!(request, IpcRequest::Shutdown);
    let response = server.request(request).await;
    let result = send(&mut stream, &response, MAX_RESPONSE).await;
    if shutdown && response == IpcResponse::Accepted {
        server.cancellation_token().cancel();
    }
    result
}
