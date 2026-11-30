use std::iter::successors;
use std::{collections::HashSet, fmt, num::NonZeroU16, sync::Arc};

use super::SearchResultUrl;
use crate::internal::engine::search::SearchFailure;
use crate::internal::web_capture::RequestedWebTarget;

use super::{
    FeatureCoverage, SearchCoverage, SearchFeature, SearchHit, SearchIssue, SearchIssueKind,
    WebCoverage,
};

const REPEATED_DESTINATIONS: SearchIssue = SearchIssue {
    placement_index: None,
    kind: SearchIssueKind::DuplicateDestination,
};

// Append-only result identities. Page history shares earlier allocations.
#[derive(Eq, PartialEq)]
pub(in crate::internal::engine::search) struct PublishedPage {
    previous: Option<Arc<Self>>,
    destinations: Vec<String>,
}

impl PublishedPage {
    pub(in crate::internal::engine::search) fn destinations(&self) -> HashSet<&str> {
        successors(Some(self), |page| page.previous.as_deref())
            .flat_map(|page| page.destinations.iter().map(String::as_str))
            .collect()
    }
}

/// One normalized result page for a provider, possibly filled from several captures.
#[derive(Clone, Eq, PartialEq, serde::Serialize)]
pub struct SearchPage {
    hits: Vec<SearchHit>,
    features: Vec<SearchFeature>,
    coverage: SearchCoverage,
    issues: Vec<SearchIssue>,
    #[serde(skip)]
    continuation: Option<Box<RequestedWebTarget>>,
    #[serde(skip)]
    buffered_hits: Vec<SearchHit>,
    #[serde(skip)]
    published: Option<Arc<PublishedPage>>,
    #[cfg(feature = "browser")]
    #[serde(skip)]
    browser_cursor: Option<u64>,
    #[cfg(feature = "browser")]
    #[serde(skip)]
    browser_observations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation_failure: Option<SearchFailure>,
}

impl SearchPage {
    pub(in crate::internal::engine) const fn new(
        hits: Vec<SearchHit>,
        features: Vec<SearchFeature>,
        coverage: SearchCoverage,
        issues: Vec<SearchIssue>,
    ) -> Self {
        Self {
            hits,
            features,
            coverage,
            issues,
            continuation: None,
            buffered_hits: Vec::new(),
            published: None,
            #[cfg(feature = "browser")]
            browser_cursor: None,
            #[cfg(feature = "browser")]
            browser_observations: Vec::new(),
            continuation_failure: None,
        }
    }

    /// Borrows accepted organic results in provider order; ranks can contain gaps.
    pub fn hits(&self) -> &[SearchHit] {
        &self.hits
    }

    /// Borrows supported rich placements, which never consume an organic rank.
    /// An empty slice does not imply absence when coverage is not collected or partial.
    pub fn features(&self) -> &[SearchFeature] {
        &self.features
    }

    /// Returns independent organic and rich-feature extraction coverage claims.
    pub const fn coverage(&self) -> SearchCoverage {
        self.coverage
    }

    /// Borrows nonfatal extraction and relevance issues; configured budgets can bound their count.
    pub fn issues(&self) -> &[SearchIssue] {
        &self.issues
    }

    /// Reports whether the captured page exposed an eligible continuation.
    /// Use the original bound request to execute that continuation.
    pub const fn has_next_page(&self) -> bool {
        let captured = self.continuation.is_some() || !self.buffered_hits.is_empty();
        #[cfg(feature = "browser")]
        return captured || self.browser_cursor.is_some();
        #[cfg(not(feature = "browser"))]
        captured
    }

    #[cfg(feature = "browser")]
    pub(in crate::internal::engine::search) const fn browser_cursor(&self) -> Option<u64> {
        self.browser_cursor
    }

    #[cfg(feature = "browser")]
    pub(crate) fn browser_observations(&self) -> &[String] {
        &self.browser_observations
    }

    #[cfg(feature = "browser")]
    pub(in crate::internal::engine::search) fn retain_unseen_managed_hits(
        &mut self,
        seen: &HashSet<SearchResultUrl>,
        remaining: usize,
    ) {
        self.hits.retain(|hit| !seen.contains(hit.url()));
        self.hits.truncate(remaining);
    }

    #[cfg(feature = "browser")]
    pub(in crate::internal::engine::search) fn prepare_managed_page(
        &mut self,
        limit: usize,
        cursor: Option<u64>,
        observation: Option<String>,
    ) {
        self.buffered_hits = self.hits.split_off(self.hits.len().min(limit));
        self.browser_cursor = cursor;
        if let Some(observation) = observation {
            self.browser_observations.push(observation);
            self.features.clear();
            self.issues.retain(|issue| {
                issue
                    .placement_index
                    .is_some_and(|index| self.hits.iter().any(|hit| hit.placement_index() == index))
            });
        }
    }

    pub(in crate::internal::engine::search) fn published(&self) -> Option<Arc<PublishedPage>> {
        self.published.clone()
    }

    pub(in crate::internal::engine::search) fn remember_published(
        &mut self,
        previous: Option<Arc<PublishedPage>>,
    ) {
        self.published = if self.hits.is_empty() {
            previous
        } else {
            Some(Arc::new(PublishedPage {
                previous,
                destinations: self
                    .hits
                    .iter()
                    .map(|hit| hit.url().destination_key().into_owned())
                    .collect(),
            }))
        };
    }

    pub(in crate::internal::engine::search) fn exclude_published(
        &mut self,
        seen: &HashSet<&str>,
        issue_limit: usize,
    ) {
        self.exclude_destinations(|key| seen.contains(key), issue_limit);
    }

    fn exclude_destinations(&mut self, contains: impl Fn(&str) -> bool, issue_limit: usize) {
        let original = self.hits.len().saturating_add(self.buffered_hits.len());
        self.hits
            .retain(|hit| !contains(hit.url().destination_key().as_ref()));
        self.buffered_hits
            .retain(|hit| !contains(hit.url().destination_key().as_ref()));
        if self.hits.len().saturating_add(self.buffered_hits.len()) != original {
            self.note_repeated_destinations(issue_limit);
        }
    }

    fn note_repeated_destinations(&mut self, issue_limit: usize) {
        self.coverage = SearchCoverage::new(WebCoverage::Partial, self.coverage.rich_features());
        if issue_limit > 0 && !self.issues.contains(&REPEATED_DESTINATIONS) {
            self.issues.truncate(issue_limit.saturating_sub(1));
            self.issues.push(REPEATED_DESTINATIONS);
        }
    }

    /// Returns the provider failure observed while filling this page, if any.
    /// Previously captured results remain usable.
    pub const fn continuation_failure(&self) -> Option<SearchFailure> {
        self.continuation_failure
    }

    pub(in crate::internal::engine::search) fn fail_continuation(
        &mut self,
        failure: SearchFailure,
    ) {
        self.continuation_failure = Some(failure);
        self.coverage = SearchCoverage::new(WebCoverage::Partial, self.coverage.rich_features());
        if matches!(
            failure,
            SearchFailure::Challenge | SearchFailure::RateLimited | SearchFailure::TransportFailure
        ) {
            self.stop_continuation();
        }
    }

    pub(in crate::internal::engine::search) fn continuation(&self) -> Option<&RequestedWebTarget> {
        self.continuation.as_deref()
    }

    pub(in crate::internal::engine::search) fn stop_continuation(&mut self) {
        self.continuation = None;
        #[cfg(feature = "browser")]
        {
            self.browser_cursor = None;
        }
    }

    pub(in crate::internal::engine::search) fn set_continuation(
        &mut self,
        target: Option<RequestedWebTarget>,
    ) {
        self.continuation = target.map(Box::new);
    }

    pub(in crate::internal::engine::search) fn buffered_page(&self, limit: usize) -> Option<Self> {
        if self.buffered_hits.is_empty() {
            return None;
        }
        let mut hits = self.buffered_hits.clone();
        let tail = hits.split_off(limit.min(hits.len()));
        let mut page = Self::new(hits, Vec::new(), self.coverage, Vec::new());
        page.continuation.clone_from(&self.continuation);
        page.buffered_hits = tail;
        #[cfg(feature = "browser")]
        {
            page.browser_cursor = self.browser_cursor;
            page.browser_observations
                .clone_from(&self.browser_observations);
        }
        Some(page)
    }

    pub(in crate::internal::engine::search) fn take_buffered_hits(&mut self, limit: usize) {
        let needed = limit
            .saturating_sub(self.hits.len())
            .min(self.buffered_hits.len());
        self.hits.extend(self.buffered_hits.drain(..needed));
    }

    pub(in crate::internal::engine::search) fn fill_hits(
        &mut self,
        next: &mut Self,
        limit: usize,
        byte_limit: usize,
        placement_offset: u16,
    ) -> bool {
        let seen: HashSet<_> = self
            .hits
            .iter()
            .map(|hit| hit.url().destination_key())
            .collect();
        next.exclude_destinations(|key| seen.contains(key), limit);
        if next.issues.contains(&REPEATED_DESTINATIONS) {
            self.note_repeated_destinations(limit);
        }
        next.take_buffered_hits(limit.saturating_sub(self.hits.len()));
        if next.hits.is_empty() {
            self.continuation = next.continuation.take();
            #[cfg(feature = "browser")]
            {
                self.browser_cursor = next.browser_cursor.take();
            }
            return self.has_next_page();
        }
        let rank = self.hits.last().map_or(0, |hit| hit.organic_rank().get());
        let available = limit.saturating_sub(self.hits.len()).min(next.hits.len());
        self.buffered_hits = next.hits.split_off(available);
        self.buffered_hits.append(&mut next.buffered_hits);
        #[cfg(feature = "browser")]
        let (rank, placement_offset) = if next.browser_observations.is_empty() {
            (rank, placement_offset)
        } else {
            (0, 0)
        };
        for hit in next.hits.drain(..) {
            let Some(hit) = hit.offset(rank, placement_offset) else {
                self.stop_at_output_limit(None, limit);
                return false;
            };
            let placement = hit.placement_index();
            self.hits.push(hit);
            if self
                .retained_string_bytes()
                .is_none_or(|bytes| bytes > byte_limit)
            {
                self.hits.pop();
                self.stop_at_output_limit(Some(placement), limit);
                return false;
            }
        }
        self.continuation = next.continuation.take();
        #[cfg(feature = "browser")]
        {
            self.browser_cursor = next.browser_cursor.take();
            self.browser_observations
                .append(&mut next.browser_observations);
        }
        if next.coverage.web() == WebCoverage::Partial {
            self.coverage =
                SearchCoverage::new(WebCoverage::Partial, self.coverage.rich_features());
        }
        if !self
            .features
            .iter()
            .any(|feature| matches!(feature, SearchFeature::Answer { .. }))
            && let Some(answer) = next.features.iter().find_map(|feature| {
                let SearchFeature::Answer {
                    placement_index,
                    text,
                    citations,
                } = feature
                else {
                    return None;
                };
                Some(SearchFeature::Answer {
                    placement_index: placement_index.checked_add(placement_offset)?,
                    text: text.clone(),
                    citations: citations.clone(),
                })
            })
        {
            self.push_feature(answer, FeatureCoverage::Partial, byte_limit);
        }
        true
    }

    fn stop_at_output_limit(&mut self, placement_index: Option<NonZeroU16>, issue_limit: usize) {
        self.stop_continuation();
        self.buffered_hits.clear();
        self.coverage = SearchCoverage::new(WebCoverage::Partial, self.coverage.rich_features());
        if issue_limit > 0
            && !self
                .issues
                .iter()
                .any(|issue| issue.kind == SearchIssueKind::OutputLimit)
        {
            self.issues.truncate(issue_limit.saturating_sub(1));
            self.issues.push(SearchIssue {
                placement_index,
                kind: SearchIssueKind::OutputLimit,
            });
        }
    }

    pub(in crate::internal::engine::search) fn last_placement(&self) -> u16 {
        self.hits
            .iter()
            .map(SearchHit::placement_index)
            .chain(self.issues.iter().filter_map(|issue| issue.placement_index))
            .chain(self.features.iter().map(SearchFeature::placement))
            .map(NonZeroU16::get)
            .max()
            .unwrap_or_default()
    }

    pub(in crate::internal::engine::search) fn push_feature(
        &mut self,
        feature: SearchFeature,
        coverage: FeatureCoverage,
        limit: usize,
    ) {
        self.features.push(feature);
        if self
            .retained_string_bytes()
            .is_none_or(|bytes| bytes > limit)
        {
            self.features.pop();
        }
        self.coverage = SearchCoverage::new(self.coverage.web(), coverage);
    }

    pub(in crate::internal::engine) fn with_query_relaxation(
        mut self,
        maximum_issues: usize,
    ) -> Self {
        self.continuation = None;
        self.coverage = SearchCoverage::new(WebCoverage::Partial, self.coverage.rich_features());
        if maximum_issues > 0 {
            if self.issues.len() >= maximum_issues {
                self.issues.truncate(maximum_issues.saturating_sub(1));
            }
            self.issues.push(SearchIssue {
                placement_index: None,
                kind: SearchIssueKind::QueryRelaxed,
            });
        }
        self
    }

    /// Checked retained URL and text bytes for the Search scheduler's shared
    /// output budget. Record framing and JSON escaping are separate concerns.
    pub(in crate::internal::engine) fn retained_string_bytes(&self) -> Option<usize> {
        let mut total = 0_usize;
        for hit in &self.hits {
            add_bytes(&mut total, hit.url().as_str())?;
            for value in [
                hit.title(),
                hit.snippet(),
                hit.display_url(),
                hit.publisher(),
                hit.published_at(),
            ]
            .into_iter()
            .flatten()
            {
                add_bytes(&mut total, value)?;
            }
            if let Some(thumbnail) = hit.thumbnail_url() {
                add_bytes(&mut total, thumbnail.as_str())?;
            }
        }
        for feature in &self.features {
            match feature {
                SearchFeature::Sponsored {
                    destination, label, ..
                } => {
                    add_bytes(&mut total, destination.as_str())?;
                    if let Some(label) = label {
                        add_bytes(&mut total, label)?;
                    }
                }
                SearchFeature::Answer {
                    text, citations, ..
                } => {
                    add_bytes(&mut total, text)?;
                    for citation in citations {
                        add_bytes(&mut total, citation.as_str())?;
                    }
                }
                SearchFeature::ImageGallery { images, .. } => {
                    for image in images {
                        add_bytes(&mut total, image.image_url.as_str())?;
                        add_bytes(&mut total, image.source_page_url.as_str())?;
                    }
                }
                SearchFeature::LocalPack {
                    places, map_url, ..
                } => {
                    for place in places {
                        add_bytes(&mut total, &place.name)?;
                        add_bytes(&mut total, place.place_url.as_str())?;
                    }
                    if let Some(map_url) = map_url {
                        add_bytes(&mut total, map_url.as_str())?;
                    }
                }
            }
        }
        Some(total)
    }
}

fn add_bytes(total: &mut usize, value: &str) -> Option<()> {
    *total = total.checked_add(value.len())?;
    Some(())
}

impl fmt::Debug for SearchPage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SearchPage")
            .field("hit_count", &self.hits.len())
            .field("feature_count", &self.features.len())
            .field("issue_count", &self.issues.len())
            .field("coverage", &self.coverage)
            .finish_non_exhaustive()
    }
}
