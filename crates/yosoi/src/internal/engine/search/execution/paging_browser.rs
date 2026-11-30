use tokio_util::sync::CancellationToken;

use crate::{
    automation_record::MAX_OBSERVATION_HTML_BYTES,
    internal::engine::PageRequest,
    policy::{AcquisitionKind, BrowserMode, Policy},
    request::{PageRequest as SdkPageRequest, Response},
    session::{self, ActionKind, Session, SessionPolicy, SessionRequestError, Work},
};

pub(super) struct PagingBrowser {
    pub(super) work: Work,
    session: Session,
}

impl PagingBrowser {
    pub(super) async fn acquire(
        policy: &Policy,
        allowed_actions: Vec<ActionKind>,
        cancellation: &CancellationToken,
    ) -> Result<Self, session::SessionError> {
        let settings = SessionPolicy {
            mode: policy
                .page
                .acquisitions
                .first()
                .and_then(|acquisition| match acquisition.kind() {
                    AcquisitionKind::Browser { mode } => Some(mode),
                    AcquisitionKind::DirectHttp => None,
                })
                .unwrap_or(BrowserMode::Headless),
            execution_concurrency: 1,
            allowed_actions,
            maximum_observation_bytes: MAX_OBSERVATION_HTML_BYTES,
            operation_timeout_ms: policy
                .request
                .maximum_elapsed
                .as_microseconds()
                .saturating_add(999)
                .saturating_div(1000)
                .clamp(1, 60_000),
            ..SessionPolicy::default()
        };
        let session = session::new()
            .bind(policy)
            .configure(settings)
            .acquire_cancellable(cancellation)
            .await?;
        let acquired = tokio::select! {
            () = cancellation.cancelled() => Err(session::SessionError::Cancelled),
            result = session.work() => result,
        };
        match acquired {
            Ok(work) => Ok(Self { work, session }),
            Err(error) => {
                let _ = session.close().await;
                Err(error)
            }
        }
    }

    pub(super) async fn send(
        &self,
        request: PageRequest,
        policy: &Policy,
        cancellation: &CancellationToken,
        link_selector: Option<String>,
    ) -> Result<Response, SessionRequestError> {
        let bound = SdkPageRequest::from_internal(request)
            .with_work(&self.work)
            .bind(policy)
            .with_link_selector(link_selector);
        Box::pin(bound.send_cancellable(cancellation)).await
    }

    pub(super) async fn close(self) -> Result<(), session::SessionError> {
        let release = self.work.release().await;
        let closed = self.session.close().await;
        release.and(closed)
    }
}
