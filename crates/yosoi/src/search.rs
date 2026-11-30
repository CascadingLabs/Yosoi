//! Find candidate URLs and inspect each provider's bounded, typed outcome.

use crate::registry::Registry as RuntimeRegistry;

#[path = "search/diagnostics.rs"]
mod diagnostics;
#[path = "search/rotation.rs"]
mod rotation;
pub use diagnostics::{SearchReplay, SearchReplayError, replay_document};
pub use rotation::{AutoRotationRef, SearchEvidence};

use crate::internal::engine::search as implementation;
use crate::policy::Policy;
use crate::request::CancellationToken;

pub use implementation::{
    AutoRotationSkip, AutoRotationTrace, FeatureCoverage, ImageResult, LocalPlace, ProviderCharge,
    ProviderIdentity, ProviderOutcome, ProviderResult, RequestAttemptSummary,
    RequestAttemptTerminal, SearchAttemptDiagnostic, SearchCapture, SearchCaptureRetention,
    SearchCoverage, SearchFailure, SearchFeature, SearchHit, SearchHitMetadata, SearchIssue,
    SearchIssueKind, SearchPage, SearchParserDecision, SearchParserDiagnostic, SearchParserStatus,
    SearchProfileFacts, SearchQueryError, SearchReplayPolicy, SearchReplayResult, SearchRequestId,
    SearchResponse, SearchResultUrl, SearchSendError, SearchTermination, SearchUnavailableReason,
    WebCoverage,
};

/// Creates query intent without selecting a provider or performing I/O.
pub fn new(query: impl Into<String>) -> Result<SearchRequest, SearchQueryError> {
    SearchRequest::new(query)
}

/// A query authored independently of provider routing and policy budgets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchRequest {
    inner: implementation::SearchRequest,
}

impl SearchRequest {
    /// Rejects empty or oversized queries before any provider I/O.
    pub fn new(query: impl Into<String>) -> Result<Self, SearchQueryError> {
        implementation::new(query).map(|inner| Self { inner })
    }

    /// Returns the correlation identity for this query.
    pub const fn id(&self) -> SearchRequestId {
        self.inner.id()
    }

    /// Returns the query as authored.
    pub fn query(&self) -> &str {
        self.inner.query()
    }

    /// Borrows a complete policy for provider selection and bounded execution.
    pub fn bind(self, policy: &Policy) -> BoundSearchRequest<'_> {
        BoundSearchRequest {
            inner: self.inner.bind(policy),
        }
    }
}

/// Search intent bound to the caller's policy; execution internals stay private.
#[derive(Debug)]
pub struct BoundSearchRequest<'policy> {
    inner: implementation::BoundSearchRequest<'policy>,
}

impl BoundSearchRequest<'_> {
    /// Shares traffic state across provider work and other Request/Search callers.
    /// The runtime handle remains separate from the portable Policy snapshot.
    pub fn with_registry(mut self, registry: &RuntimeRegistry) -> Self {
        self.inner = self.inner.with_registry(registry);
        self
    }

    /// Returns the query correlation identity.
    pub const fn id(&self) -> SearchRequestId {
        self.inner.request().id()
    }

    /// Returns the query as authored.
    pub fn query(&self) -> &str {
        self.inner.request().query()
    }

    /// Returns the borrowed policy.
    pub const fn policy(&self) -> &Policy {
        self.inner.policy()
    }

    /// Resolves the policy without contacting a provider.
    pub fn validate(&self) -> Result<(), SearchSendError> {
        self.inner.prepare().map(|_| ())
    }

    /// Explicitly retains bounded original and recovery documents for offline replay.
    ///
    /// Captures can contain query/page content. Their total bytes are limited by the
    /// Search retained-content quota, separately from normalized output. Inspect
    /// attempt retention states for omitted or unavailable evidence.
    pub fn with_diagnostic_capture(self) -> Self {
        Self {
            inner: self.inner.with_diagnostic_capture(),
        }
    }

    /// Executes through the package's standard provider adapters.
    pub async fn send(&self) -> Result<SearchResponse, SearchSendError> {
        self.inner.send().await
    }

    /// Executes with caller-controlled cancellation.
    pub async fn send_cancellable(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<SearchResponse, SearchSendError> {
        self.inner.send_cancellable(cancellation).await
    }
    /// Collects up to the configured result limit per provider. Short results
    /// can consume additional captured continuations under the same deadline.
    /// Auto keeps its original selection, and overlapping destinations count once.
    /// Inspect the response for shortfalls and the underlying request attempts.
    /// Button-driven continuations can keep an owned browser tab until the
    /// response is dropped or its continuation is explicitly closed.
    pub async fn send_filled(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<SearchResponse, SearchSendError> {
        self.inner.send_filled(cancellation, false).await
    }

    /// Collects results using a visible browser for the managed Brave route.
    /// If Brave blocks a page request, an owned tab remains available so the
    /// caller can ask a person to complete the provider's verification.
    /// The original request deadline still bounds the opening acquisition.
    #[cfg(feature = "browser")]
    pub async fn send_with_brave_verification(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<SearchResponse, SearchSendError> {
        self.inner.send_filled(cancellation, true).await
    }

    /// Reads the existing Brave tab after a person has verified in the browser.
    /// Returns true when it replaces the failure with results for the same
    /// query and page, retaining the original attempt record. Pass the last
    /// successful response when a later page was blocked to exclude results
    /// already shown. This makes no navigation or input request. A foreign
    /// response returns an error.
    #[cfg(feature = "browser")]
    pub async fn capture_verified_brave(
        &self,
        response: &mut SearchResponse,
        previous: Option<&SearchResponse>,
    ) -> Result<bool, SearchSendError> {
        self.inner.capture_verified_brave(response, previous).await
    }

    /// Advances the selected Auto provider through its captured continuation
    /// under a fresh deadline and the original policy. Next can return buffered
    /// results, follow a provider link, or advance a retained browser tab.
    /// Returns `None` when no continuation is available. A response from a
    /// different query or effective policy is rejected before dispatch.
    pub async fn send_next(
        &self,
        previous: &SearchResponse,
        cancellation: &CancellationToken,
    ) -> Result<Option<SearchResponse>, SearchSendError> {
        self.inner.send_next(previous, cancellation).await
    }
}
