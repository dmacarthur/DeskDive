use std::{io, sync::Arc};

use futures::{TryFutureExt, future::BoxFuture};

use super::{Host, HostError, HostObservation, IPC_PROTOCOL_VERSION, SubmissionOutcome};
use crate::{
    control::{CommandOutcome, ControlStatus, Envelope, GrantOwner, SessionResetOutcome, Update},
    daemon::{DaemonIpc, DaemonStatus, IpcRequest, IpcResponse},
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
};

#[derive(Clone)]
pub struct IpcHost {
    ipc: Arc<dyn DaemonIpc>,
}

impl IpcHost {
    pub fn new(ipc: Arc<dyn DaemonIpc>) -> Self {
        Self { ipc }
    }

    /// Only an absent listener permits starting a standalone owner.
    pub async fn attach(ipc: Arc<dyn DaemonIpc>) -> Result<Option<Self>, HostError> {
        let host = Self::new(ipc);
        match host.status().await {
            Ok(_) => Ok(Some(host)),
            Err(HostError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn request(&self, request: IpcRequest) -> Result<IpcResponse, HostError> {
        let response = self.ipc.request(request).await.map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                HostError::Unavailable(
                    "IPC request timed out. Outcome unknown. Check status before retrying.".into(),
                )
            } else {
                HostError::Io(e)
            }
        })?;
        match response {
            IpcResponse::Busy { owner } => Err(HostError::Busy(owner)),
            IpcResponse::Error { code, message } => Err(match code.as_str() {
                "protocol_mismatch" => HostError::ProtocolMismatch(message),
                "invalid_request" | "invalid_data" => HostError::Invalid(message),
                "blocked" => {
                    // A read-only status query is safe even after a failed mutation.
                    match self.ipc.request(IpcRequest::Status).await? {
                        IpcResponse::Status(status) => HostError::Blocked(status.session.state),
                        _ => HostError::Unavailable(message),
                    }
                }
                _ => HostError::Unavailable(message),
            }),
            reply => Ok(reply),
        }
    }

    /// Full status of the resident daemon, including whether its HUD is
    /// excluded from screen capture.
    pub async fn resident_status(&self) -> Result<DaemonStatus, HostError> {
        match self.request(IpcRequest::Status).await? {
            IpcResponse::Status(status) => {
                if status
                    .instance
                    .as_ref()
                    .is_none_or(|i| i.protocol_version != IPC_PROTOCOL_VERSION)
                {
                    return Err(HostError::ProtocolMismatch(format!(
                        "Upgrade daemon to IPC v{IPC_PROTOCOL_VERSION}"
                    )));
                }
                Ok(status)
            }
            _ => Err(HostError::Unavailable(
                "Unexpected IPC status response".into(),
            )),
        }
    }

    /// Capture through the resident HUD owner for a benchmark. Unlike
    /// `observe`, this does not replace the client's action frame.
    pub async fn bench_observe(
        &self,
        request: CaptureRequest,
    ) -> Result<HostObservation, HostError> {
        match self.request(IpcRequest::BenchCapture(request)).await? {
            IpcResponse::Observation {
                observation_id,
                bounds,
                image,
                captured_at_ms,
                monitors,
                active_window,
                pointer,
            } => Ok(observation(
                observation_id,
                bounds,
                image,
                captured_at_ms,
                monitors,
                active_window,
                pointer,
            )),
            _ => Err(HostError::Unavailable(
                "Unexpected IPC observation response".into(),
            )),
        }
    }

    /// Session controls and older v2 daemons only acknowledge acceptance.
    pub async fn command(&self, request: IpcRequest) -> Result<Option<CommandOutcome>, HostError> {
        if !matches!(
            request,
            IpcRequest::Prompt { .. } | IpcRequest::Pause | IpcRequest::Resume | IpcRequest::Stop
        ) {
            return Err(HostError::Invalid("Expected session command".into()));
        }
        match self.request(request).await? {
            IpcResponse::CommandOutcome(outcome) => Ok(Some(outcome)),
            IpcResponse::Accepted => Ok(None),
            _ => Err(HostError::Unavailable(
                "Unexpected IPC command response".into(),
            )),
        }
    }
}

fn observation(
    observation_id: u64,
    bounds: Rect,
    image: Vec<u8>,
    captured_at_ms: Option<u64>,
    monitors: Vec<MonitorInfo>,
    active_window: Option<WindowInfo>,
    pointer: Option<PointerState>,
) -> HostObservation {
    HostObservation {
        observation_id,
        captured_at: crate::host::captured_at_from_wall_ms(captured_at_ms),
        bounds,
        image,
        monitors,
        active_window,
        pointer,
    }
}

impl Host for IpcHost {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.resident_status().await?.session) })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let req = match roi {
                Some(roi) => IpcRequest::ObserveRoi { request, roi },
                None => IpcRequest::Observe(request),
            };
            match self.request(req).await? {
                IpcResponse::Observation {
                    observation_id,
                    bounds,
                    image,
                    captured_at_ms,
                    monitors,
                    active_window,
                    pointer,
                } => Ok(observation(
                    observation_id,
                    bounds,
                    image,
                    captured_at_ms,
                    monitors,
                    active_window,
                    pointer,
                )),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC observation response".into(),
                )),
            }
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            match self
                .request(IpcRequest::Submit {
                    envelope,
                    update,
                    owner,
                })
                .await?
            {
                IpcResponse::Submitted(outcome) => Ok(outcome),
                _ => Err(HostError::ProtocolMismatch(
                    "Expected a typed IPC v2 submission outcome".into(),
                )),
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Pause).map_ok(drop))
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Resume).map_ok(drop))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Stop).map_ok(drop))
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            match self.request(IpcRequest::ResetSession).await? {
                IpcResponse::Reset(outcome) => Ok(outcome),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC reset response".into(),
                )),
            }
        })
    }
}
