//! Bounded execution for policy-selected Search providers.

use crate::internal::respectfulness::{Operation as RespectOperation, resolve_registry};
use crate::policy::{
    respectfulness::{Event as TrafficEvent, EventKind, RespectfulnessError},
    search::{EffectiveProviderRoute, Provider, Routing},
};
use std::{collections::VecDeque, time::Duration};

use crate::internal::policy::policy::AddressableByteLimit;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::internal::engine::search::{
    AutoRotationSkip, AutoRotationTrace, BoundSearchRequest, ProviderOutcome, ProviderResult,
    SearchFailure, SearchResponse, SearchTermination, SearchUnavailableReason,
};

mod auto;
#[cfg(feature = "browser")]
pub(super) mod duckduckgo;
mod fill;
mod google_redirect;
#[cfg(feature = "browser")]
pub(super) mod link_tab;
mod output;
#[cfg(feature = "browser")]
mod paging_browser;
mod prepare;
mod provider;
mod response;
mod scheduler;
#[cfg(test)]
mod tests;

use output::cap_global_output;
pub use prepare::SearchExecutionSetupError;
use prepare::{ProviderJob, job_uses_browser, per_provider_output_quota, prepare_provider_job};
use provider::execute_provider;
use response::failed_provider;
use scheduler::{ScheduledJob, SchedulerStopReason, SchedulerTermination, run_scheduler};

impl BoundSearchRequest<'_> {
    /// Executes one provider Request for each usable selected provider.
    pub async fn send(&self) -> Result<SearchResponse, super::SearchSendError> {
        let cancellation = CancellationToken::new();
        self.send_cancellable(&cancellation).await
    }

    /// Executes with caller cancellation and one absolute Search deadline.
    pub async fn send_cancellable(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<SearchResponse, super::SearchSendError> {
        let prepared = self.prepare()?;
        self.send_prepared(prepared, cancellation, false).await
    }

    pub async fn send_filled(
        &self,
        cancellation: &CancellationToken,
        brave_verification: bool,
    ) -> Result<SearchResponse, super::SearchSendError> {
        let prepared = self.prepare()?;
        #[cfg(feature = "browser")]
        let prepared = {
            let mut prepared = prepared.with_managed_continuations();
            if let Some(tabs) = &mut prepared.link_tabs {
                tabs.brave_verification = brave_verification;
            }
            prepared
        };
        #[cfg(not(feature = "browser"))]
        let _ = brave_verification;
        self.send_prepared(prepared, cancellation, true).await
    }

    #[cfg(feature = "browser")]
    pub async fn capture_verified_brave(
        &self,
        response: &mut SearchResponse,
        previous: Option<&SearchResponse>,
    ) -> Result<bool, super::SearchSendError> {
        let prepared = self.prepare()?;
        if response.request_id() != prepared.request_id()
            || response.policy_identity() != prepared.policy_snapshot().identity()
        {
            return Err(super::SearchSendError::ForeignContinuation);
        }
        if response.selected_provider() != Some(Provider::Brave) {
            return Ok(false);
        }
        if previous.is_some_and(|page| {
            page.request_id() != response.request_id()
                || page.policy_identity() != response.policy_identity()
                || page.selected_provider() != Some(Provider::Brave)
        }) {
            return Err(super::SearchSendError::ForeignContinuation);
        }
        let published = previous
            .and_then(|response| {
                response
                    .providers()
                    .iter()
                    .find(|item| item.provider() == Provider::Brave)
            })
            .and_then(|item| match item.outcome() {
                ProviderOutcome::Results(page) => page.published(),
                _ => None,
            });
        let Some(tab) = response
            .link_tabs
            .as_ref()
            .filter(|tabs| tabs.brave_verification)
            .and_then(|tabs| tabs.get(Provider::Brave))
        else {
            return Ok(false);
        };
        let Some(result) = response
            .providers
            .iter_mut()
            .find(|item| item.provider() == Provider::Brave)
        else {
            return Ok(false);
        };
        if !matches!(
            result.outcome,
            ProviderOutcome::Failed(SearchFailure::Challenge | SearchFailure::RateLimited)
        ) {
            return Ok(false);
        }
        let search = &prepared.policy_snapshot().effective_policy().search;
        let limit = usize::from(search.max_results_per_provider().get());
        let output_limit = search.max_retained_content_bytes();
        let bytes = output_limit
            .as_usize()
            .map_err(|_| SearchExecutionSetupError::OutputBudgetTooSmall)?;
        let Some(policy) = prepared
            .providers()
            .iter()
            .find(|route| route.provider() == Provider::Brave)
            .and_then(|route| prepared.request_policy_for(route, output_limit))
        else {
            return Ok(false);
        };
        drop(prepared);
        let Some((document, url)) = tab.observed_brave_page().await else {
            return Ok(false);
        };
        let ProviderOutcome::Results(mut page) = super::parse_document(
            Provider::Brave,
            &document,
            &policy,
            url.as_str(),
            limit,
            bytes,
        )
        .outcome
        else {
            return Ok(false);
        };
        if let Some(published) = &published {
            page.exclude_published(&published.destinations(), limit);
            page.take_buffered_hits(limit);
        }
        if page.hits().is_empty() {
            return Ok(false);
        }
        page.remember_published(published);
        result.outcome = ProviderOutcome::Results(page);
        Ok(true)
    }

    pub async fn send_next(
        &self,
        previous: &SearchResponse,
        cancellation: &CancellationToken,
    ) -> Result<Option<SearchResponse>, super::SearchSendError> {
        let mut prepared = self.prepare()?;
        if previous.request_id() != prepared.request_id()
            || previous.policy_identity() != prepared.policy_snapshot().identity()
        {
            return Err(super::SearchSendError::ForeignContinuation);
        }
        let Some(provider) = previous.selected_provider() else {
            return Ok(None);
        };
        let Some(page) = previous
            .providers()
            .iter()
            .find_map(|result| match result.outcome() {
                ProviderOutcome::Results(page) if result.provider() == provider => Some(page),
                _ => None,
            })
        else {
            return Ok(None);
        };
        prepared.published = page.published();
        #[cfg(feature = "browser")]
        {
            prepared.link_tabs.clone_from(&previous.link_tabs);
            prepared.duckduckgo.clone_from(&previous.duckduckgo);
        }
        if let Some(cached) = fill::buffered_response(&prepared, previous, provider, page) {
            return self
                .fill_prepared(cached, prepared, cancellation)
                .await
                .map(Some);
        }
        #[cfg(feature = "browser")]
        if let Some(generation) = page.browser_cursor() {
            let deadline = self.deadline()?;
            let Some(result) = previous
                .providers()
                .iter()
                .find(|result| result.provider() == provider)
            else {
                return Ok(None);
            };
            let search = &prepared.policy_snapshot().effective_policy().search;
            let limit = usize::from(search.max_results_per_provider().get());
            let bytes = search
                .max_retained_content_bytes()
                .as_usize()
                .map_err(|_| SearchExecutionSetupError::OutputBudgetTooSmall)?;
            let Some(tab) = &prepared.duckduckgo else {
                return Ok(None);
            };
            let Some(next) = tab
                .advance(result, generation, limit, bytes, deadline, cancellation)
                .await
            else {
                return Ok(None);
            };
            let mut response = fill::continuation_response(&prepared, previous, provider, next);
            fill::fill_response(
                &mut response,
                &mut prepared,
                deadline,
                cancellation,
                self.diagnostic_capture(),
            )
            .await?;
            return Ok(Some(response));
        }
        let Some(target) = page.continuation() else {
            return Ok(None);
        };
        prepared.continuation = Some((provider, target.clone()));
        self.send_prepared(prepared, cancellation, previous.fill_pages)
            .await
            .map(Some)
    }

    async fn send_prepared(
        &self,
        mut prepared: super::PreparedSearch,
        cancellation: &CancellationToken,
        fill_pages: bool,
    ) -> Result<SearchResponse, super::SearchSendError> {
        let deadline = self.deadline()?;
        self.bind_registry(&mut prepared, cancellation, deadline)
            .await?;
        let mut response =
            execute_prepared(&prepared, deadline, cancellation, self.diagnostic_capture()).await?;
        if fill_pages {
            fill::fill_response(
                &mut response,
                &mut prepared,
                deadline,
                cancellation,
                self.diagnostic_capture(),
            )
            .await?;
        }
        Ok(response)
    }

    async fn fill_prepared(
        &self,
        mut response: SearchResponse,
        mut prepared: super::PreparedSearch,
        cancellation: &CancellationToken,
    ) -> Result<SearchResponse, super::SearchSendError> {
        let deadline = self.deadline()?;
        self.bind_registry(&mut prepared, cancellation, deadline)
            .await?;
        fill::fill_response(
            &mut response,
            &mut prepared,
            deadline,
            cancellation,
            self.diagnostic_capture(),
        )
        .await?;
        Ok(response)
    }

    fn deadline(&self) -> Result<Instant, SearchExecutionSetupError> {
        Instant::now()
            .checked_add(Duration::from_micros(
                self.policy().search.maximum_elapsed().as_microseconds(),
            ))
            .ok_or(SearchExecutionSetupError::DeadlineUnrepresentable)
    }

    async fn bind_registry(
        &self,
        prepared: &mut super::PreparedSearch,
        cancellation: &CancellationToken,
        deadline: Instant,
    ) -> Result<(), super::SearchSendError> {
        if self.policy().respectfulness.is_some() || self.policy().search.routing == Routing::Auto {
            prepared.registry = resolve_registry(
                self.policy().respectfulness.as_ref(),
                self.registry(),
                cancellation,
                Some(deadline),
            )
            .await?;
        }
        Ok(())
    }
}

async fn route_jobs(
    prepared: &super::PreparedSearch,
    jobs: &mut VecDeque<ScheduledJob<ProviderJob>>,
    slots: &mut [Option<ProviderResult>],
    cancellation: &CancellationToken,
    deadline: Instant,
    rotation: &mut Option<AutoRotationTrace>,
) -> Result<Option<Provider>, super::SearchSendError> {
    let effective_search = &prepared.policy_snapshot().effective_policy().search;
    let provider_count = prepared.providers().len();
    let mut selected_provider = None;
    if effective_search.routing == Routing::Auto
        && !cancellation.is_cancelled()
        && Instant::now() < deadline
    {
        let registry = prepared.registry.clone().ok_or_else(|| {
            super::SearchSendError::Respectfulness(RespectfulnessError::Setup {
                message: "Auto Search has no bound registry".to_owned(),
            })
        })?;
        let mut targets = vec![None; provider_count];
        for job in jobs.iter() {
            let target = targets
                .get_mut(job.slot)
                .ok_or(SearchExecutionSetupError::ProviderTarget)?;
            *target = Some(job.payload.provider_target.as_str().to_owned());
        }
        let mut choice = auto::select(
            prepared
                .providers()
                .iter()
                .map(EffectiveProviderRoute::provider)
                .collect(),
            targets,
            prepared.policy_snapshot().policy().respectfulness.clone(),
            registry,
            cancellation,
            deadline,
            auto::RotationContext {
                request_id: prepared.request_id().to_string(),
                policy_version: prepared.policy_snapshot().identity().version(),
                policy_sha256: prepared.policy_snapshot().identity().digest().to_string(),
            },
        )
        .await?;
        for (slot, error) in choice.rejected {
            let route = prepared
                .providers()
                .get(slot)
                .ok_or(SearchExecutionSetupError::ProviderTarget)?;
            let mut result =
                ProviderResult::not_started(route, SearchUnavailableReason::Respectfulness);
            result.respectfulness.push(TrafficEvent {
                kind: EventKind::Rejected,
                groups: Vec::new(),
                registry_id: None,
                status: None,
                error: Some(error),
            });
            *slots
                .get_mut(slot)
                .ok_or(SearchExecutionSetupError::ProviderTarget)? = Some(result);
        }
        *rotation = choice.rotation.take();
        if choice.slot.is_some() || (!cancellation.is_cancelled() && Instant::now() < deadline) {
            let mut selected_jobs = VecDeque::new();
            while let Some(mut job) = jobs.pop_front() {
                if choice.slot == Some(job.slot) {
                    selected_provider = Some(job.payload.provider);
                    job.payload.initial_operation = choice.permit.take().map(|permit| {
                        RespectOperation::from_permit(
                            permit,
                            job.payload.provider_target.as_str().to_owned(),
                        )
                    });
                    selected_jobs.push_back(job);
                } else {
                    let slot = slots
                        .get_mut(job.slot)
                        .ok_or(SearchExecutionSetupError::ProviderTarget)?;
                    if slot.is_none() {
                        *slot = Some(ProviderResult::not_started(
                            &job.payload.route,
                            SearchUnavailableReason::NotSelected,
                        ));
                    }
                }
            }
            *jobs = selected_jobs;
        }
    }

    if let Some(trace) = rotation.as_mut() {
        trace.skipped = slots
            .iter()
            .filter_map(|slot| slot.as_ref())
            .filter_map(|slot| {
                if let ProviderOutcome::NotStarted(reason) = slot.outcome() {
                    Some(AutoRotationSkip {
                        provider: slot.provider(),
                        reason: *reason,
                        error: slot
                            .respectfulness()
                            .iter()
                            .find_map(|event| event.error.clone()),
                    })
                } else {
                    None
                }
            })
            .collect();
    }
    Ok(selected_provider)
}

pub(super) fn finish_rotation(
    rotation: &mut Option<AutoRotationTrace>,
    providers: &[ProviderResult],
) -> Result<(), RespectfulnessError> {
    if let Some(trace) = rotation.as_mut() {
        for request_id in providers
            .iter()
            .flat_map(|provider| {
                provider
                    .request_id()
                    .into_iter()
                    .chain(provider.attempts().iter().map(|attempt| attempt.request_id))
            })
            .map(|request_id| request_id.to_string())
        {
            if !trace.request_ids.contains(&request_id) {
                trace.request_ids.push(request_id);
            }
        }
        if !trace.validate() {
            return Err(RespectfulnessError::InvalidState);
        }
    }
    Ok(())
}

async fn execute_prepared(
    prepared: &super::PreparedSearch,
    deadline: Instant,
    cancellation: &CancellationToken,
    diagnostic_capture: bool,
) -> Result<SearchResponse, super::SearchSendError> {
    let effective_search = &prepared.policy_snapshot().effective_policy().search;
    let provider_count = prepared.providers().len();
    let total_output_limit = effective_search
        .max_retained_content_bytes()
        .as_usize()
        .map_err(|_| SearchExecutionSetupError::OutputBudgetTooSmall)?;
    let per_provider_output_limit = per_provider_output_quota(
        total_output_limit,
        if effective_search.routing == Routing::Auto {
            1
        } else {
            provider_count
        },
    )?;
    let output_limit = AddressableByteLimit::try_from(
        u64::try_from(per_provider_output_limit)
            .map_err(|_| SearchExecutionSetupError::OutputBudgetTooSmall)?,
    )
    .map_err(|_| SearchExecutionSetupError::OutputBudgetTooSmall)?;

    let mut slots = Vec::with_capacity(provider_count);
    let mut jobs = VecDeque::with_capacity(provider_count);
    for (slot, route) in prepared.providers().iter().enumerate() {
        if let Some((selected, _)) = &prepared.continuation
            && route.provider() != *selected
        {
            slots.push(Some(ProviderResult::not_started(
                route,
                SearchUnavailableReason::NotSelected,
            )));
            continue;
        }
        let (prebuilt, job) = prepare_provider_job(
            prepared,
            route,
            output_limit,
            per_provider_output_limit,
            usize::from(effective_search.max_results_per_provider().get()),
        )?;
        slots.push(prebuilt);
        if let Some(job) = job {
            jobs.push_back(ScheduledJob {
                slot,
                uses_browser: job_uses_browser(&job),
                payload: job,
            });
        }
    }

    let mut rotation = None;
    let selected_provider = if let Some((provider, _)) = &prepared.continuation {
        Some(*provider)
    } else {
        route_jobs(
            prepared,
            &mut jobs,
            &mut slots,
            cancellation,
            deadline,
            &mut rotation,
        )
        .await?
    };

    // Retain ownership even when the scheduler discards a queued provider.
    let initial_operation = jobs
        .iter()
        .find_map(|job| job.payload.initial_operation.clone());
    let worker = move |job: ProviderJob, token: CancellationToken| async move {
        execute_provider(job, &token, diagnostic_capture).await
    };
    let mut scheduled = run_scheduler(
        jobs,
        slots,
        effective_search.max_in_flight().get(),
        effective_search.max_browser_in_flight().get(),
        deadline,
        cancellation,
        worker,
    )
    .await;
    if let Some(operation) = initial_operation {
        operation.finish().await?;
    }

    let mut providers = Vec::with_capacity(provider_count);
    let scheduler_termination = scheduled.termination;
    for (slot, route) in prepared.providers().iter().enumerate() {
        let result = scheduled.slots.get_mut(slot).and_then(Option::take);
        let result = if let Some(mut result) = result {
            if scheduler_termination == SchedulerTermination::DeadlineReached
                && matches!(result.outcome, ProviderOutcome::Cancelled)
            {
                result.outcome = ProviderOutcome::Failed(SearchFailure::BudgetExhausted);
            }
            result
        } else {
            match scheduled.not_started.get(slot).copied().flatten() {
                Some(SchedulerStopReason::Cancelled) => {
                    ProviderResult::not_started(route, SearchUnavailableReason::Cancelled)
                }
                Some(SchedulerStopReason::DeadlineReached) => {
                    ProviderResult::not_started(route, SearchUnavailableReason::DeadlineReached)
                }
                None => failed_provider(route, SearchFailure::TransportFailure),
            }
        };
        providers.push(result);
    }

    let result_limit =
        usize::try_from(effective_search.max_total_results().get()).unwrap_or(usize::MAX);
    cap_global_output(&mut providers, result_limit, total_output_limit);

    let termination = match scheduler_termination {
        SchedulerTermination::Completed => SearchTermination::Completed,
        SchedulerTermination::Cancelled => SearchTermination::Cancelled,
        SchedulerTermination::DeadlineReached => SearchTermination::DeadlineReached,
    };
    finish_rotation(&mut rotation, &providers)?;
    Ok(SearchResponse {
        #[cfg(feature = "browser")]
        link_tabs: prepared.link_tabs.clone(),
        #[cfg(feature = "browser")]
        duckduckgo: prepared.duckduckgo.clone(),
        fill_pages: false,
        rotation,
        routing: effective_search.routing,
        selected_provider,
        request_id: prepared.request_id(),
        policy_identity: prepared.policy_snapshot().identity(),
        providers,
        termination,
    })
}
