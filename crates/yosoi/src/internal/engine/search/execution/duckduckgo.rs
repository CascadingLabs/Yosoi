//! DuckDuckGo's visible, same-tab More Results continuation.
use std::{collections::HashSet, sync::Arc};

use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    automation_record::OperationStatus,
    flow::Condition,
    internal::{
        documents::{LocateOutcome, Plan, css, output},
        engine::{
            Document,
            request::execution::AttemptOutcome,
            search::{
                ProviderOutcome, ProviderResult, SearchFailure, SearchPage, SearchResultUrl,
                parse_document,
            },
        },
        policy::policy::DocumentRequest,
        web_capture::RequestedWebTarget,
    },
    policy::{Policy, search::Provider},
    session::{self, ActionKind},
};

use super::{
    failed_provider,
    paging_browser::PagingBrowser,
    prepare::ProviderJob,
    response::{ProviderResponseLimits, provider_result_from_response},
};

const ROWS: &str = r#"article[data-testid="result"], article[data-testid="ad"]"#;
const MORE: &str = "button#more-results";
pub(super) const MAX_ROWS: usize = 512;
const WAIT_MS: u64 = 8_000;

#[derive(Clone, Default)]
pub(in crate::internal::engine::search) struct ManagedTab(Arc<Mutex<Option<Driver>>>);

struct Driver {
    browser: PagingBrowser,
    policy: Policy,
    target: RequestedWebTarget,
    seen: HashSet<SearchResultUrl>,
    generation: u64,
}

pub(super) async fn start(
    job: ProviderJob,
    tab: ManagedTab,
    cancellation: &CancellationToken,
    diagnostic_capture: bool,
) -> ProviderResult {
    let Ok(browser) = PagingBrowser::acquire(
        &job.policy,
        vec![ActionKind::Navigate, ActionKind::Click, ActionKind::Wait],
        cancellation,
    )
    .await
    else {
        return managed_start_failure(&job, cancellation);
    };
    let Ok(response) = browser
        .send(job.request, &job.policy, cancellation, None)
        .await
    else {
        let _ = browser.close().await;
        let mut failed = failed_provider(&job.route, SearchFailure::TransportFailure);
        if cancellation.is_cancelled() {
            failed.outcome = ProviderOutcome::Cancelled;
        }
        return failed;
    };
    let mut profile = job.profile;
    profile.effective_request_policy = Some(response.policy_snapshot().identity());
    let mut result = provider_result_from_response(
        Provider::DuckDuckGo,
        &job.policy,
        &job.provider_target,
        ProviderResponseLimits {
            results: MAX_ROWS,
            output_bytes: job.output_limit,
            capture_bytes: diagnostic_capture.then_some(job.output_limit),
        },
        profile,
        response.as_internal(),
    );
    let ProviderOutcome::Results(page) = &mut result.outcome else {
        let _ = browser.close().await;
        return result;
    };
    let layout = response
        .as_internal()
        .attempts()
        .iter()
        .find_map(|attempt| {
            let AttemptOutcome::Completed(capture) = attempt else {
                return None;
            };
            capture
                .documents()
                .iter()
                .find(|doc| doc.requested() == DocumentRequest::RenderedDom)
                .and_then(|doc| doc.outcome().document())
                .and_then(|document| layout(document, &job.policy))
        });
    let cursor = layout.filter(|(count, more)| *more && usize::from(*count) < MAX_ROWS);
    let seen = page.hits().iter().map(|hit| hit.url().clone()).collect();
    page.prepare_managed_page(job.result_limit, cursor.map(|_| 1), None);
    if cursor.is_some() {
        *tab.0.lock().await = Some(Driver {
            browser,
            policy: job.policy,
            target: job.provider_target,
            seen,
            generation: 1,
        });
    } else {
        let _ = browser.close().await;
    }
    result
}

fn managed_start_failure(job: &ProviderJob, cancellation: &CancellationToken) -> ProviderResult {
    let mut result = failed_provider(&job.route, SearchFailure::TransportFailure);
    if cancellation.is_cancelled() {
        result.outcome = ProviderOutcome::Cancelled;
    }
    result
}

impl ManagedTab {
    pub(in crate::internal::engine::search) async fn close(
        &self,
    ) -> Result<(), session::SessionError> {
        let driver = {
            let mut state = self.0.lock().await;
            state.take()
        };
        if let Some(driver) = driver {
            driver.close().await
        } else {
            Ok(())
        }
    }

    pub(super) async fn advance(
        &self,
        prior: &ProviderResult,
        generation: u64,
        limit: usize,
        output_limit: usize,
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> Option<ProviderResult> {
        let mut state = tokio::select! {
            acquired = timeout_at(deadline, self.0.lock()) => acquired.ok()?,
            () = cancellation.cancelled() => return None,
        };
        let outcome = {
            let driver = state.as_mut()?;
            if driver.generation != generation {
                return None;
            }
            match timeout_at(
                deadline,
                Box::pin(session::with_cancellation(
                    cancellation,
                    driver.advance_inner(limit, output_limit),
                )),
            )
            .await
            {
                _ if cancellation.is_cancelled() => ProviderOutcome::Cancelled,
                Ok(Ok(outcome)) => outcome,
                Ok(Err(failure)) => ProviderOutcome::Failed(failure),
                Err(_) => ProviderOutcome::Failed(SearchFailure::BudgetExhausted),
            }
        };
        if matches!(&outcome, ProviderOutcome::Results(page) if page.browser_cursor().is_some()) {
            drop(state);
        } else {
            let finished = state.take();
            drop(state);
            if let Some(finished) = finished {
                let _ = finished.close().await;
            }
        }
        Some(ProviderResult {
            identity: prior.identity,
            profile: prior.profile,
            request_id: None,
            recovery_query: None,
            attempts: Vec::new(),
            captures: Vec::new(),
            respectfulness: Vec::new(),
            outcome,
            charge: prior.charge.clone(),
        })
    }
}

impl Driver {
    async fn close(self) -> Result<(), session::SessionError> {
        self.browser.close().await
    }

    async fn advance_inner(
        &mut self,
        limit: usize,
        output_limit: usize,
    ) -> Result<ProviderOutcome, SearchFailure> {
        let (current, observation) = self.observe().await?;
        let parsed = self.classify(&current, output_limit);
        let ProviderOutcome::Results(page) = parsed else {
            return Ok(parsed);
        };
        let Some((rows, more)) = layout(&current, &self.policy) else {
            return Err(SearchFailure::MalformedResponse);
        };
        let can_click = more && usize::from(rows) < MAX_ROWS;
        // Rows can mount between two captures. Consume that evidence before
        // dispatching another provider action.
        if let Some(page) = self.retain_new(page, limit, can_click, observation)? {
            return Ok(ProviderOutcome::Results(page));
        }
        if !can_click {
            return Ok(ProviderOutcome::Empty);
        }
        let click = self
            .browser
            .work
            .click(MORE)
            .await
            .map_err(|_| SearchFailure::TransportFailure)?;
        if click.status != OperationStatus::Observed {
            return Err(SearchFailure::TransportFailure);
        }
        let waited = self
            .browser
            .work
            .wait_until(
                &Condition::CountAtLeast {
                    selector: ROWS.to_owned(),
                    count: u64::from(rows).saturating_add(1),
                },
                WAIT_MS,
            )
            .await;
        let (document, observation) = self.observe().await?;
        let parsed = self.classify(&document, output_limit);
        let ProviderOutcome::Results(page) = parsed else {
            return Ok(parsed);
        };
        let Some((updated_rows, more)) = layout(&document, &self.policy) else {
            return Err(SearchFailure::MalformedResponse);
        };
        if updated_rows <= rows
            || !waited.is_ok_and(|receipt| receipt.status == OperationStatus::Observed)
        {
            return Err(SearchFailure::TransportFailure);
        }
        let can_click = more && usize::from(updated_rows) < MAX_ROWS;
        Ok(self
            .retain_new(page, limit, can_click, observation)?
            .map_or(ProviderOutcome::Empty, ProviderOutcome::Results))
    }

    fn retain_new(
        &mut self,
        mut page: SearchPage,
        limit: usize,
        more: bool,
        observation: String,
    ) -> Result<Option<SearchPage>, SearchFailure> {
        page.retain_unseen_managed_hits(&self.seen, MAX_ROWS.saturating_sub(self.seen.len()));
        if page.hits().is_empty() {
            return Ok(None);
        }
        self.seen
            .extend(page.hits().iter().map(|hit| hit.url().clone()));
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(SearchFailure::BudgetExhausted)?;
        let cursor = (more && self.seen.len() < MAX_ROWS).then_some(self.generation);
        page.prepare_managed_page(limit, cursor, Some(observation));
        Ok(Some(page))
    }

    async fn observe(&self) -> Result<(Document, String), SearchFailure> {
        let observation = self
            .browser
            .work
            .observe()
            .await
            .map_err(|_| SearchFailure::TransportFailure)?;
        let url = observation
            .url
            .as_deref()
            .ok_or(SearchFailure::MalformedResponse)?;
        if !matches_target(self.target.as_str(), url) {
            return Err(SearchFailure::MalformedResponse);
        }
        let id = observation.id;
        let html = observation.html.ok_or(SearchFailure::MalformedResponse)?;
        let document = Document::observed_dom(
            id.clone(),
            observation.document_epoch,
            html.into_bytes(),
            &self.policy,
        )
        .map_err(|_| SearchFailure::MalformedResponse)?;
        Ok((document, id))
    }

    fn classify(&self, document: &Document, output_limit: usize) -> ProviderOutcome {
        parse_document(
            Provider::DuckDuckGo,
            document,
            &self.policy,
            self.target.as_str(),
            MAX_ROWS,
            output_limit,
        )
        .outcome
    }
}

fn layout(document: &Document, policy: &Policy) -> Option<(u16, bool)> {
    let plan = Plan::new([
        output("row", css(ROWS).ok()?.attribute("data-testid").ok()?).ok()?,
        output("more", css(MORE).ok()?.attribute("id").ok()?).ok()?,
    ])
    .ok()?;
    let LocateOutcome::Matched { result } = document.bind(policy).locate(&plan) else {
        return None;
    };
    let mut rows = 0_u16;
    let mut buttons = 0_u16;
    for finding in result.findings() {
        match finding.output_id().as_str() {
            "row" => rows = rows.checked_add(1)?,
            "more" => buttons = buttons.checked_add(1)?,
            _ => {}
        }
    }
    (rows > 0).then_some((rows, buttons == 1))
}

fn matches_target(expected: &str, observed: &str) -> bool {
    let (Ok(expected), Ok(observed)) = (Url::parse(expected), Url::parse(observed)) else {
        return false;
    };
    if expected.origin() != observed.origin()
        || expected.path() != observed.path()
        || !observed.username().is_empty()
        || observed.password().is_some()
    {
        return false;
    }
    let mut expected = expected
        .query_pairs()
        .filter(|(key, _)| key == "q")
        .map(|(_, value)| value);
    let mut observed = observed
        .query_pairs()
        .filter(|(key, _)| key == "q")
        .map(|(_, value)| value);
    matches!((expected.next(), observed.next()), (Some(expected), Some(observed)) if expected == observed)
        && expected.next().is_none()
        && observed.next().is_none()
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn continuation_keeps_the_same_provider_query() {
        let original = "https://duckduckgo.com/?q=rust+book";
        assert!(matches_target(
            original,
            "https://duckduckgo.com/?q=rust%20book&t=ffab"
        ));
        for changed in [
            "https://example.org/?q=rust+book",
            "https://duckduckgo.com/?q=rust",
            "https://duckduckgo.com/?q=rust+book&q=other",
            "https://duckduckgo.com/settings?q=rust+book",
        ] {
            assert!(!matches_target(original, changed), "{changed}");
        }
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "assertions verify the rendered row boundary"
    )]
    fn layout_counts_organic_and_ad_placements_and_requires_one_button()
    -> Result<(), Box<dyn Error>> {
        let policy = Policy::default();
        let markup = r#"<article data-testid="ad"></article>
           <article data-testid="result"></article>
           <button id="more-results">More Results</button>"#;
        let document =
            Document::observed_dom("ddg-layout", 1, markup.as_bytes().to_vec(), &policy)?;
        assert_eq!(layout(&document, &policy), Some((2, true)));
        let duplicate = format!("{markup}<button id=\"more-results\">More Results</button>");
        let document = Document::observed_dom("ddg-ambiguous", 1, duplicate.into_bytes(), &policy)?;
        assert_eq!(layout(&document, &policy), Some((2, false)));
        Ok(())
    }
}
