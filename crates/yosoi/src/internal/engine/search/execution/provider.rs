use crate::registry::Registry as RuntimeRegistry;

use crate::internal::engine::search::{
    ProviderOutcome, ProviderResult, SearchFailure, SearchIssueKind, SearchProfileFacts,
};
use crate::internal::engine::{
    Response,
    request::{execution::AttemptOutcome, new as new_request},
};
use crate::internal::policy::Policy;
use crate::internal::policy::policy::{DocumentRequest, ProfileSelectionKind, search::Provider};
use crate::internal::web_capture::RequestedWebTarget;
use tokio_util::sync::CancellationToken;

use super::prepare::ProviderJob;
use super::response::{
    ProviderResponseLimits, provider_result_from_response, request_error_result,
};

pub(super) async fn execute_provider(
    job: ProviderJob,
    cancellation: &CancellationToken,
    diagnostic_capture: bool,
) -> ProviderResult {
    #[cfg(feature = "browser")]
    if let Some(tab) = job.duckduckgo.clone() {
        return super::duckduckgo::start(job, tab, cancellation, diagnostic_capture).await;
    }
    let (response, profile) = match send_provider_request(&job, cancellation).await {
        Ok(sent) => sent,
        Err(failed) => return *failed,
    };
    let mut job = job;
    if let Ok(actual) = RequestedWebTarget::parse(response.requested_target()) {
        job.provider_target = actual;
    }
    let result = if job.provider == Provider::Google {
        interpret_google(&job, response, profile, cancellation, diagnostic_capture).await
    } else {
        interpret_standard(&job, response, profile, cancellation, diagnostic_capture).await
    };
    #[cfg(feature = "browser")]
    if let Some(tab) = &job.link_tab
        && !result.attempts().is_empty()
        && !matches!(&result.outcome, ProviderOutcome::Results(page) if page.has_next_page())
        && !(job.brave_verification
            && matches!(
                result.outcome,
                ProviderOutcome::Failed(SearchFailure::Challenge | SearchFailure::RateLimited)
            ))
    {
        let _ = tab.close_at(&job.provider_target).await;
    }
    result
}

async fn send_provider_request(
    job: &ProviderJob,
    cancellation: &CancellationToken,
) -> Result<(Response, SearchProfileFacts), Box<ProviderResult>> {
    let profile = job.profile;
    #[cfg(feature = "browser")]
    if let Some(tab) = &job.link_tab {
        if let Ok(response) = tab
            .send(
                job.provider,
                job.request.clone(),
                &job.policy,
                job.continuation,
                cancellation,
            )
            .await
        {
            let mut profile = profile;
            profile.effective_request_policy = Some(response.policy_snapshot().identity());
            return Ok((response.into_internal(), profile));
        }
        let mut failed = super::failed_provider(&job.route, SearchFailure::TransportFailure);
        failed.profile = profile;
        if cancellation.is_cancelled() {
            failed.outcome = ProviderOutcome::Cancelled;
        }
        return Err(Box::new(failed));
    }

    let bound = job.request.clone().bind(&job.policy);
    let bound = match &job.registry {
        Some(registry) => bound.with_registry(registry),
        None => bound,
    };
    let bound = match &job.initial_operation {
        Some(operation) => bound.with_initial_operation(operation.clone()),
        None => bound,
    };
    bound
        .send_cancellable(cancellation)
        .await
        .map(|response| (response, profile))
        .map_err(|error| Box::new(request_error_result(&job.route, profile, &error)))
}

async fn interpret_standard(
    job: &ProviderJob,
    response: Response,
    profile: SearchProfileFacts,
    cancellation: &CancellationToken,
    diagnostic_capture: bool,
) -> ProviderResult {
    let ProviderJob {
        registry,
        route,
        provider,
        policy,
        provider_target,
        query,
        result_limit,
        output_limit,
        ..
    } = job;
    let (provider, result_limit, output_limit) = (*provider, *result_limit, *output_limit);
    let result = provider_result_from_response(
        provider,
        policy,
        provider_target,
        ProviderResponseLimits {
            results: result_limit,
            output_bytes: output_limit,
            capture_bytes: diagnostic_capture.then_some(output_limit),
        },
        profile,
        &response,
    );
    if provider_target.as_str()
        != super::super::target::provider_target(provider, query)
            .ok()
            .as_ref()
            .map_or("", RequestedWebTarget::as_str)
        || !should_attempt_bing_recovery(
            provider,
            route.profile_selection_kind(),
            &result.outcome,
            query,
            cancellation.is_cancelled(),
        )
    {
        return result;
    }
    let Some(shorter_query) = super::super::provider::bing::recovery_query(query) else {
        return result;
    };
    let Ok(recovery_target) = super::super::target::provider_target(Provider::Bing, &shorter_query)
    else {
        return result;
    };
    execute_bing_recovery(
        result,
        policy,
        profile,
        provider_target,
        query,
        recovery_target.as_str(),
        &recovery_target,
        shorter_query,
        result_limit,
        output_limit,
        diagnostic_capture,
        registry.as_ref(),
        cancellation,
    )
    .await
}

pub(super) fn should_attempt_bing_recovery(
    provider: Provider,
    selection: ProfileSelectionKind,
    outcome: &ProviderOutcome,
    query: &str,
    cancelled: bool,
) -> bool {
    if provider != Provider::Bing || selection != ProfileSelectionKind::Current || cancelled {
        return false;
    }
    match outcome {
        ProviderOutcome::Failed(SearchFailure::QueryMismatch) => true,
        ProviderOutcome::Results(page) => {
            page.issues()
                .iter()
                .any(|issue| issue.kind == SearchIssueKind::QueryRelevanceUnknown)
                && super::super::provider::bing::has_clear_topic_loss(page.hits(), query)
        }
        ProviderOutcome::Empty
        | ProviderOutcome::Failed(_)
        | ProviderOutcome::Cancelled
        | ProviderOutcome::NotStarted(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_bing_recovery(
    mut result: ProviderResult,
    policy: &Policy,
    profile: SearchProfileFacts,
    original_provider_target: &RequestedWebTarget,
    original_query: &str,
    recovery_request_target: &str,
    recovery_provider_target: &RequestedWebTarget,
    recovery_query: String,
    result_limit: usize,
    output_limit: usize,
    diagnostic_capture: bool,
    registry: Option<&RuntimeRegistry>,
    cancellation: &CancellationToken,
) -> ProviderResult {
    let original_has_results = matches!(result.outcome, ProviderOutcome::Results(_));
    result.recovery_query = Some(recovery_query);
    let recovery_request = new_request(recovery_request_target);
    let bound = recovery_request.bind(policy);
    let bound = match registry {
        Some(registry) => bound.with_registry(registry),
        None => bound,
    };
    let Ok(recovery_response) = bound.send_cancellable(cancellation).await else {
        return result;
    };
    let retained_bytes = result
        .captures
        .iter()
        .try_fold(0_usize, |total, capture| {
            usize::try_from(capture.document.byte_len())
                .ok()
                .and_then(|bytes| total.checked_add(bytes))
        })
        .unwrap_or(output_limit);
    let mut recovered = provider_result_from_response(
        Provider::Bing,
        policy,
        recovery_provider_target,
        ProviderResponseLimits {
            results: result_limit,
            output_bytes: output_limit,
            capture_bytes: diagnostic_capture
                .then_some(output_limit.saturating_sub(retained_bytes)),
        },
        profile,
        &recovery_response,
    );
    for capture in &mut recovered.captures {
        original_provider_target
            .as_str()
            .clone_into(&mut capture.original_provider_page_url);
    }
    result.captures.extend(recovered.captures);
    result.respectfulness.extend(recovered.respectfulness);
    result.attempts.extend(recovered.attempts);
    match recovered.outcome {
        ProviderOutcome::Results(page)
            if !page
                .issues()
                .iter()
                .any(|issue| issue.kind == SearchIssueKind::QueryRelevanceUnknown)
                && super::super::provider::bing::recovered_page_matches_query(
                    &page,
                    original_query,
                ) =>
        {
            result.outcome = ProviderOutcome::Results(page.with_query_relaxation(result_limit));
        }
        ProviderOutcome::Failed(
            failure @ (SearchFailure::RateLimited | SearchFailure::Challenge),
        ) if !original_has_results => {
            result.outcome = ProviderOutcome::Failed(failure);
        }
        ProviderOutcome::Cancelled if !original_has_results => {
            result.outcome = ProviderOutcome::Cancelled;
        }
        _ => {}
    }
    result
}

async fn interpret_google(
    job: &ProviderJob,
    response: Response,
    profile: SearchProfileFacts,
    cancellation: &CancellationToken,
    diagnostic_capture: bool,
) -> ProviderResult {
    let ProviderJob {
        registry,
        policy,
        provider_target,
        result_limit,
        output_limit,
        ..
    } = job;
    let (result_limit, output_limit) = (*result_limit, *output_limit);
    let mut result = provider_result_from_response(
        Provider::Google,
        policy,
        provider_target,
        ProviderResponseLimits {
            results: result_limit,
            output_bytes: output_limit,
            capture_bytes: diagnostic_capture.then_some(output_limit),
        },
        profile,
        &response,
    );
    match &result.outcome {
        ProviderOutcome::Results(_) | ProviderOutcome::Failed(SearchFailure::MalformedResponse) => {
        }
        ProviderOutcome::Empty
        | ProviderOutcome::Failed(_)
        | ProviderOutcome::Cancelled
        | ProviderOutcome::NotStarted(_) => return result,
    }

    let Some(document) = response
        .attempts()
        .iter()
        .find_map(|attempt| match attempt {
            AttemptOutcome::Completed(result) => result
                .documents()
                .iter()
                .find(|document| document.requested() == DocumentRequest::RenderedDom)
                .and_then(|document| document.outcome().document()),
            AttemptOutcome::Failed(_) | AttemptOutcome::NotStarted(_) => None,
        })
    else {
        return result;
    };
    let parsed = match super::super::provider::google::parse_rows(
        document,
        policy,
        provider_target.as_str(),
        result_limit,
    ) {
        Ok(super::super::provider::google::GoogleParsedDocument::Challenge) => {
            result.outcome = ProviderOutcome::Failed(SearchFailure::Challenge);
            return result;
        }
        Ok(super::super::provider::google::GoogleParsedDocument::Results(page)) => page,
        Err(error) => {
            result.outcome = ProviderOutcome::Failed(match error {
                super::super::provider::google::GoogleParseError::OutputLimit => {
                    SearchFailure::BudgetExhausted
                }
                _ => SearchFailure::MalformedResponse,
            });
            return result;
        }
    };
    // The managed tab needs its request budget for the provider pages.
    // Preserve opaque links for the caller without probing them while paging.
    #[cfg(feature = "browser")]
    let redirect_limit = if job.link_tab.is_some() {
        0
    } else {
        result_limit
    };
    #[cfg(not(feature = "browser"))]
    let redirect_limit = result_limit;
    let resolution = super::google_redirect::resolve(
        &parsed,
        policy,
        registry.as_ref(),
        redirect_limit,
        cancellation,
    )
    .await;
    let mut result =
        super::google_redirect::apply(result, parsed, resolution, result_limit, output_limit);
    super::super::page_evidence::enrich(
        &mut result.outcome,
        Provider::Google,
        document,
        policy,
        provider_target.as_str(),
        output_limit,
    );
    result
}
