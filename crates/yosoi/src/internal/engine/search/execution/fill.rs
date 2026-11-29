use std::{collections::HashSet, num::NonZeroU16};

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "browser")]
use crate::internal::engine::search::SearchFailure;
use crate::internal::engine::search::{
    PreparedSearch, ProviderOutcome, ProviderResult, SearchCaptureRetention, SearchPage,
    SearchResponse, SearchSendError, SearchTermination, SearchUnavailableReason,
};
use crate::policy::search::{Provider, Routing};

use super::SearchExecutionSetupError;
use super::{cap_global_output, execute_prepared, finish_rotation, per_provider_output_quota};

const MAX_FILL_REQUESTS: usize = 3;

pub(super) async fn fill_response(
    response: &mut SearchResponse,
    prepared: &mut PreparedSearch,
    deadline: Instant,
    cancellation: &CancellationToken,
    diagnostic_capture: bool,
) -> Result<(), SearchSendError> {
    let search = &prepared.policy_snapshot().effective_policy().search;
    let result_limit = usize::from(search.max_results_per_provider().get());
    let total_results = usize::try_from(search.max_total_results().get()).unwrap_or(usize::MAX);
    let total_bytes = search
        .max_retained_content_bytes()
        .as_usize()
        .map_err(|_| SearchExecutionSetupError::OutputBudgetTooSmall)?;
    let byte_limit = per_provider_output_quota(
        total_bytes,
        if search.routing == Routing::Auto {
            1
        } else {
            prepared.providers().len()
        },
    )?;
    response.fill_pages = true;
    let previous = prepared.published.clone();
    let seen = previous
        .as_deref()
        .map_or_else(HashSet::new, |page| page.destinations());
    for result in &mut response.providers {
        exclude_published(result, &seen, result_limit);
        if let ProviderOutcome::Results(page) = &mut result.outcome {
            page.take_buffered_hits(result_limit);
        }
        let mut seen_targets = HashSet::new();
        for _ in 0..MAX_FILL_REQUESTS {
            if cancellation.is_cancelled() {
                break;
            }
            let ProviderOutcome::Results(page) = &result.outcome else {
                break;
            };
            if page.hits().len() >= result_limit || !page.has_next_page() {
                break;
            }
            if Instant::now() >= deadline {
                if response.termination == SearchTermination::Completed {
                    response.termination = SearchTermination::DeadlineReached;
                }
                break;
            }
            #[cfg(feature = "browser")]
            if let Some(generation) = page.browser_cursor() {
                let Some(tab) = &prepared.duckduckgo else {
                    break;
                };
                let Some(mut next) = Box::pin(tab.advance(
                    result,
                    generation,
                    result_limit,
                    byte_limit,
                    deadline,
                    cancellation,
                ))
                .await
                else {
                    if Instant::now() >= deadline
                        && response.termination == SearchTermination::Completed
                    {
                        response.termination = SearchTermination::DeadlineReached;
                    }
                    break;
                };
                if matches!(
                    next.outcome,
                    ProviderOutcome::Failed(SearchFailure::BudgetExhausted)
                ) && Instant::now() >= deadline
                    && response.termination == SearchTermination::Completed
                {
                    response.termination = SearchTermination::DeadlineReached;
                }
                exclude_published(&mut next, &seen, result_limit);
                if !merge_page(result, next, result_limit, byte_limit) {
                    break;
                }
                continue;
            }
            let Some(target) = page.continuation().cloned() else {
                break;
            };
            if !seen_targets.insert(target.clone()) {
                break;
            }
            prepared.continuation = Some((result.provider(), target));
            let SearchResponse {
                termination,
                providers,
                ..
            } = execute_prepared(prepared, deadline, cancellation, diagnostic_capture).await?;
            if response.termination == SearchTermination::Completed {
                response.termination = termination;
            }
            let Some(mut next) = providers
                .into_iter()
                .find(|item| item.provider() == result.provider())
            else {
                break;
            };
            exclude_published(&mut next, &seen, result_limit);
            if !merge_page(result, next, result_limit, byte_limit) {
                break;
            }
        }
    }
    cap_global_output(&mut response.providers, total_results, total_bytes);
    for result in &mut response.providers {
        if response.selected_provider == Some(result.provider())
            && let ProviderOutcome::Results(page) = &mut result.outcome
        {
            page.remember_published(previous.clone());
        }
    }
    if cancellation.is_cancelled() {
        response.termination = SearchTermination::Cancelled;
    }
    finish_rotation(&mut response.rotation, &response.providers)?;
    Ok(())
}

fn exclude_published(result: &mut ProviderResult, seen: &HashSet<&str>, issue_limit: usize) {
    if !seen.is_empty()
        && let ProviderOutcome::Results(page) = &mut result.outcome
    {
        page.exclude_published(seen, issue_limit);
    }
}

fn merge_page(
    result: &mut ProviderResult,
    mut next: ProviderResult,
    limit: usize,
    byte_limit: usize,
) -> bool {
    let ProviderOutcome::Results(page) = &result.outcome else {
        return false;
    };
    let placement_offset = result
        .attempts
        .iter()
        .filter_map(|attempt| attempt.resolution_placement)
        .map(NonZeroU16::get)
        .max()
        .unwrap_or_default()
        .max(page.last_placement());
    for attempt in &mut next.attempts {
        attempt.resolution_placement = attempt
            .resolution_placement
            .and_then(|index| index.checked_add(placement_offset));
    }
    retain_captures(result, &mut next, byte_limit);
    result.attempts.append(&mut next.attempts);
    result.respectfulness.append(&mut next.respectfulness);
    let ProviderOutcome::Results(page) = &mut result.outcome else {
        return false;
    };
    let ProviderOutcome::Results(next_page) = &mut next.outcome else {
        match next.outcome {
            ProviderOutcome::Empty => page.stop_continuation(),
            ProviderOutcome::Failed(failure) => {
                #[cfg(feature = "browser")]
                if page.browser_cursor().is_some() {
                    page.stop_continuation();
                }
                page.fail_continuation(failure);
            }
            _ => {}
        }
        return false;
    };
    page.fill_hits(next_page, limit, byte_limit, placement_offset)
}

fn retain_captures(result: &mut ProviderResult, next: &mut ProviderResult, byte_limit: usize) {
    let mut bytes = result.captures.iter().fold(0_usize, |total, capture| {
        total.saturating_add(usize::try_from(capture.document.byte_len()).unwrap_or(usize::MAX))
    });
    for capture in next.captures.drain(..) {
        let size = usize::try_from(capture.document.byte_len()).unwrap_or(usize::MAX);
        if size <= byte_limit.saturating_sub(bytes) {
            bytes = bytes.saturating_add(size);
            result.captures.push(capture);
        } else if let Some(attempt) = next
            .attempts
            .iter_mut()
            .find(|attempt| attempt.capture_id == capture.capture_id)
        {
            attempt.capture_retention = SearchCaptureRetention::ByteLimit;
        }
    }
}

pub(super) fn buffered_response(
    prepared: &PreparedSearch,
    previous: &SearchResponse,
    provider: Provider,
    page: &SearchPage,
) -> Option<SearchResponse> {
    let limit = usize::from(
        prepared
            .policy_snapshot()
            .effective_policy()
            .search
            .max_results_per_provider()
            .get(),
    );
    let buffered = page.buffered_page(limit)?;
    let original = previous
        .providers
        .iter()
        .find(|item| item.provider() == provider)?;
    let next = ProviderResult {
        identity: original.identity,
        profile: original.profile,
        request_id: None,
        recovery_query: None,
        attempts: Vec::new(),
        captures: Vec::new(),
        respectfulness: Vec::new(),
        outcome: ProviderOutcome::Results(buffered),
        charge: original.charge.clone(),
    };
    Some(continuation_response(prepared, previous, provider, next))
}

pub(super) fn continuation_response(
    prepared: &PreparedSearch,
    previous: &SearchResponse,
    provider: Provider,
    next: ProviderResult,
) -> SearchResponse {
    let mut next = Some(next);
    let providers = prepared
        .providers()
        .iter()
        .map(|route| {
            if route.provider() == provider
                && let Some(next) = next.take()
            {
                return next;
            }
            ProviderResult::not_started(route, SearchUnavailableReason::NotSelected)
        })
        .collect();
    SearchResponse {
        #[cfg(feature = "browser")]
        link_tabs: prepared.link_tabs.clone(),
        #[cfg(feature = "browser")]
        duckduckgo: prepared.duckduckgo.clone(),
        fill_pages: true,
        rotation: None,
        routing: previous.routing,
        selected_provider: Some(provider),
        request_id: previous.request_id,
        policy_identity: previous.policy_identity,
        providers,
        termination: SearchTermination::Completed,
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, future::pending, time::Duration};

    use tokio::{net::TcpListener, sync::oneshot};

    use crate::internal::{
        engine::search::{
            self, FeatureCoverage, SearchCoverage, SearchHit, SearchResultUrl, WebCoverage,
        },
        web_capture::RequestedWebTarget,
    };
    use crate::policy::{Policy, search::Search};

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "assertions verify a timed-out continuation preserves the already captured results"
    )]
    async fn search_fill_propagates_a_continuation_deadline() -> Result<(), Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = RequestedWebTarget::parse(&format!("http://{}/next", listener.local_addr()?))?;
        let (accepted, mut connection) = oneshot::channel();
        let server = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                let _ = accepted.send(());
                pending::<()>().await;
            }
        });
        let policy = Policy {
            search: Search::new([Provider::Bing])?,
            ..Policy::default()
        };
        let mut prepared = search::new("deadline fixture")?.bind(&policy).prepare()?;
        let route = prepared.providers().first().ok_or("missing Bing route")?;
        let mut provider = ProviderResult::not_started(route, SearchUnavailableReason::NotSelected);
        let mut page = SearchPage::new(
            vec![SearchHit::new(
                SearchResultUrl::parse("https://example.com/first")?,
                NonZeroU16::MIN,
                NonZeroU16::MIN,
            )],
            vec![],
            SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected),
            vec![],
        );
        page.set_continuation(Some(target));
        provider.outcome = ProviderOutcome::Results(page);
        let mut initial = SearchResponse {
            #[cfg(feature = "browser")]
            link_tabs: None,
            #[cfg(feature = "browser")]
            duckduckgo: None,
            fill_pages: false,
            rotation: None,
            routing: Routing::All,
            selected_provider: None,
            request_id: prepared.request_id(),
            policy_identity: prepared.policy_snapshot().identity(),
            providers: vec![provider],
            termination: SearchTermination::Completed,
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let result = fill_response(
            &mut initial,
            &mut prepared,
            deadline,
            &CancellationToken::new(),
            false,
        )
        .await;
        drop(prepared);
        server.abort();
        result?;
        connection.try_recv()?;
        assert_eq!(initial.termination(), SearchTermination::DeadlineReached);
        let provider = initial
            .providers()
            .first()
            .ok_or("missing provider outcome")?;
        let ProviderOutcome::Results(page) = provider.outcome() else {
            return Err("captured results were discarded".into());
        };
        assert_eq!(page.hits().len(), 1);
        drop(initial);
        Ok(())
    }
}
