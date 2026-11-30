use crate::policy::AcquisitionKind as TrafficAcquisitionKind;
use crate::policy::respectfulness::RespectfulnessError as TrafficError;
use crate::registry::Registry as RuntimeRegistry;

use std::{cmp::min, fmt, sync::Arc};

use crate::internal::policy::{
    Policy, PolicyError, PolicySnapshot,
    policy::{
        AddressableByteLimit,
        search::{EffectiveProviderRoute, Routing, Search},
    },
};
use thiserror::Error;

use crate::internal::web_capture::RequestedWebTarget;
use crate::policy::search::Provider;

use super::{BoundSearchRequest, SearchExecutionSetupError, SearchRequestId};

/// A structural or setup failure before any provider Requests begin.
#[derive(Debug, Error)]
pub enum SearchSendError {
    /// Required traffic enforcement is unavailable before any provider starts.
    #[error(transparent)]
    Respectfulness(#[from] TrafficError),
    /// The resolved search policy selects no providers, so no provider Request can start.
    #[error("Search policy has no selected providers")]
    NoProviderConfigured,
    /// Complete policy validation or provider-default resolution failed before execution.
    #[error("Search policy is invalid")]
    Policy(#[source] PolicyError),
    /// The previous response belongs to another request or effective policy.
    #[error("Search continuation belongs to another request or policy")]
    ForeignContinuation,
    /// Adapter setup or shared output-budget preparation failed before a response.
    #[error(transparent)]
    Execution(#[from] SearchExecutionSetupError),
}

/// Immutable query intent and one fully resolved Policy snapshot.
pub struct PreparedSearch {
    #[cfg(feature = "browser")]
    pub(super) link_tabs: Option<super::execution::link_tab::LinkTabs>,
    #[cfg(feature = "browser")]
    pub(super) duckduckgo: Option<super::execution::duckduckgo::ManagedTab>,
    pub(super) published: Option<Arc<super::result::PublishedPage>>,
    pub(super) continuation: Option<(Provider, RequestedWebTarget)>,
    pub(crate) registry: Option<RuntimeRegistry>,
    request_id: SearchRequestId,
    query: String,
    policy_snapshot: PolicySnapshot,
}

impl PreparedSearch {
    #[cfg(feature = "browser")]
    pub(super) fn with_managed_continuations(mut self) -> Self {
        self.link_tabs = Some(super::execution::link_tab::LinkTabs::default());
        self.duckduckgo = Some(super::execution::duckduckgo::ManagedTab::default());
        self
    }

    pub const fn request_id(&self) -> SearchRequestId {
        self.request_id
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub const fn policy_snapshot(&self) -> &PolicySnapshot {
        &self.policy_snapshot
    }

    /// Resolved provider routes in the order authored by Search policy.
    pub fn providers(&self) -> &[EffectiveProviderRoute] {
        self.policy_snapshot.effective_policy().search.providers()
    }

    /// Derives the complete Policy for one child Request. The Search section
    /// is disabled in the child; the parent snapshot retains the overall plan.
    pub(in crate::internal::engine) fn request_policy_for(
        &self,
        route: &EffectiveProviderRoute,
        output_limit: AddressableByteLimit,
    ) -> Option<Policy> {
        let profile = route.profile()?;
        let mut policy = self.policy_snapshot.policy().clone();
        policy.page = profile.page().clone();
        policy.request = *profile.request();
        policy.documents = *profile.documents();
        policy.locators.max_output_bytes = min(policy.locators.max_output_bytes, output_limit);
        policy.search = Search::disabled();
        Some(policy)
    }
}

impl fmt::Debug for PreparedSearch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedSearch")
            .field("registry_bound", &self.registry.is_some())
            .field("request_id", &self.request_id)
            .field("query", &"<redacted>")
            .field("policy_identity", &self.policy_snapshot.identity())
            .field("provider_count", &self.providers().len())
            .finish_non_exhaustive()
    }
}

impl BoundSearchRequest<'_> {
    /// Validates the complete Policy and resolves provider defaults once.
    /// Provider-specific unavailable capabilities remain visible routes;
    /// execution gives them a NotStarted outcome rather than erasing them.
    pub fn prepare(&self) -> Result<PreparedSearch, SearchSendError> {
        let policy_snapshot =
            PolicySnapshot::from_policy(self.policy()).map_err(SearchSendError::Policy)?;
        if policy_snapshot
            .effective_policy()
            .search
            .providers()
            .is_empty()
        {
            return Err(SearchSendError::NoProviderConfigured);
        }
        if self.policy().search.routing != Routing::Auto
            && self.policy().respectfulness.is_some()
            && policy_snapshot
                .effective_policy()
                .search
                .providers()
                .iter()
                .filter_map(|route| route.page())
                .any(|page| {
                    page.acquisitions.iter().any(|acquisition| {
                        matches!(acquisition.kind(), TrafficAcquisitionKind::Browser { .. })
                    })
                })
        {
            return Err(SearchSendError::Respectfulness(
                TrafficError::UnsupportedBrowser,
            ));
        }
        Ok(PreparedSearch {
            #[cfg(feature = "browser")]
            link_tabs: None,
            #[cfg(feature = "browser")]
            duckduckgo: None,
            published: None,
            continuation: None,
            registry: self.registry().cloned(),
            request_id: self.request().id(),
            query: self.request().query().to_owned(),
            policy_snapshot,
        })
    }
}

#[cfg(test)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions report child-policy preparation regressions after fallible setup"
)]
mod tests {
    use std::error::Error;

    use crate::internal::policy::{
        Documents, Policy,
        policy::{
            AddressableByteLimit, Page, Request,
            search::{Provider, ProviderRequestProfile, ProviderSelection, Search},
        },
    };

    use super::super::new;

    #[test]
    fn child_request_uses_one_profile_and_capped_locator_output() -> Result<(), Box<dyn Error>> {
        let profile =
            ProviderRequestProfile::new(Page::default(), Request::default(), Documents::default())?;
        let search = Search {
            providers: vec![ProviderSelection::exact(Provider::Brave, profile)],
            max_retained_content_bytes: AddressableByteLimit::try_from(64_u64)?,
            ..Search::default()
        };
        let policy = Policy {
            search,
            ..Policy::default()
        };

        let query = new("rust")?;
        let prepared = query.bind(&policy).prepare()?;
        let route = prepared
            .providers()
            .first()
            .ok_or("missing prepared Brave route")?;
        let child = prepared
            .request_policy_for(route, AddressableByteLimit::try_from(64_u64)?)
            .ok_or("missing exact child Request policy")?;
        drop(prepared);
        assert_eq!(child.locators.max_output_bytes.get(), 64);
        assert_eq!(child.search.providers().len(), 0);
        assert_eq!(child.page, Page::default());
        Ok(())
    }
}
