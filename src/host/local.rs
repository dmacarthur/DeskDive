use futures::future::BoxFuture;
use image::codecs::jpeg::JpegEncoder;

use super::{Host, HostError, HostObservation, Rejection, SubmissionOutcome};
use crate::{
    control::{
        ControlError, ControlHandle, ControlStatus, Envelope, GrantOwner, ResultMsg,
        SessionResetOutcome, SessionResetReason, SessionState, Update,
    },
    desktop::{CaptureRequest, Observation, Rect},
};

#[derive(Clone, Debug)]
pub struct LocalHost {
    control: ControlHandle,
    pub(crate) monitor_id: Option<String>,
}

impl LocalHost {
    pub fn new(control: ControlHandle) -> Self {
        Self {
            control,
            monitor_id: None,
        }
    }

    pub fn with_monitor(mut self, monitor_id: Option<String>) -> Self {
        self.monitor_id = monitor_id;
        self
    }

    /// Preserve native geometry and pixels for local consumers (pointer checks,
    /// differential capture). Validate the crop before publishing its frame ID.
    pub async fn capture(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, HostError> {
        request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
        match roi {
            Some(roi) => self.control.observe_roi(request, roi).await,
            None => self.control.observe(request).await,
        }
        .map_err(host_error)
    }

    /// Capture through the HUD owner for a benchmark. The frame is not
    /// published as the client's or the session's current observation.
    pub async fn bench_capture(
        &self,
        mut request: CaptureRequest,
    ) -> Result<HostObservation, HostError> {
        request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
        let obs = self
            .control
            .bench_capture(request)
            .await
            .map_err(host_error)?;
        host_observation(obs).await
    }

    pub fn control(&self) -> &ControlHandle {
        &self.control
    }
}

fn host_error(error: ControlError) -> HostError {
    match error {
        ControlError::Blocked(state) => HostError::Blocked(state),
        other => HostError::Control(other),
    }
}

async fn host_observation(obs: Observation) -> Result<HostObservation, HostError> {
    let image = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        JpegEncoder::new(&mut bytes)
            .encode_image(obs.frame.as_ref())
            .map(|_| bytes)
    })
    .await
    .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
    .map_err(|e| HostError::Unavailable(e.to_string()))?;
    Ok(HostObservation {
        observation_id: obs.observation_id,
        captured_at: obs.captured_at,
        bounds: obs.bounds,
        image,
        monitors: obs.monitors,
        active_window: obs.active_window,
        pointer: obs.pointer,
    })
}

impl Host for LocalHost {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.control.client_status().await?) })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let obs = self.capture(request, roi).await?;
            host_observation(obs).await
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            // An omitted wire owner must never bypass the execution grant.
            let res = self
                .control
                .submit_with_owner(owner.unwrap_or(GrantOwner::Cli), envelope, update)
                .await;
            match res {
                Err(ControlError::Busy(holder)) => Err(HostError::Busy(holder)),
                Err(ControlError::Blocked(state)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Blocked(state)))
                }
                Err(ControlError::Desktop(crate::desktop::DesktopError::Unavailable(reason))) => {
                    Err(HostError::Unavailable(reason))
                }
                Err(ControlError::InvalidRequest(msg)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Invalid(msg)))
                }
                Err(ControlError::InvalidRoi { .. }) => Ok(SubmissionOutcome::Rejected(
                    Rejection::Invalid("invalid roi".into()),
                )),
                Err(err) => Ok(SubmissionOutcome::Rejected(Rejection::Failed(
                    err.to_string(),
                ))),
                Ok(msg) => {
                    let (pending, state) = if matches!(msg, ResultMsg::Nack { .. }) {
                        let st = self.control.client_status().await?;
                        (st.review_id, st.state)
                    } else {
                        (None, SessionState::Ready)
                    };
                    Ok(SubmissionOutcome::from_result(msg, pending, state))
                }
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.pause().await?) })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.resume().await?) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.stop().await?) })
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            Ok(self
                .control
                .reset_session(SessionResetReason::UserRequested)
                .await?)
        })
    }
}
