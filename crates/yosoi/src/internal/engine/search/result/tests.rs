use std::{error::Error, num::NonZeroU16};

use crate::internal::engine::search::{
    FeatureCoverage, SearchCoverage, SearchIssue, SearchIssueKind, SearchPage, WebCoverage,
};

#[test]
fn recovery_issue_stays_within_the_per_provider_issue_limit() {
    let page = SearchPage::new(
        Vec::new(),
        Vec::new(),
        SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected),
        vec![SearchIssue {
            placement_index: None,
            kind: SearchIssueKind::InvalidDestination,
        }],
    );
    let page = page.with_query_relaxation(1);
    assert_eq!(page.coverage().web(), WebCoverage::Partial);
    assert_eq!(page.issues().len(), 1);
    assert_eq!(
        page.issues().first().map(|issue| issue.kind),
        Some(SearchIssueKind::QueryRelaxed)
    );
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions check buffered page boundaries"
)]
fn search_fill_keeps_overlap_out_and_buffers_surplus_for_the_next_page()
-> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};

    let hit = |path, rank| -> Result<SearchHit, Box<dyn Error>> {
        let rank = NonZeroU16::new(rank).ok_or("rank")?;
        Ok(SearchHit::new(
            SearchResultUrl::parse(&format!("https://example.com/{path}"))?,
            rank,
            rank,
        ))
    };
    let coverage = SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected);
    let mut first = SearchPage::new(vec![hit("one", 1)?], vec![], coverage, vec![]);
    let mut next = SearchPage::new(
        vec![hit("one", 1)?, hit("two", 2)?, hit("three", 3)?],
        vec![],
        coverage,
        vec![],
    );
    assert!(first.fill_hits(&mut next, 2, 4096, 1));
    assert_eq!(first.hits().len(), 2);
    assert!(first.has_next_page());
    let buffered = first.buffered_page(2).ok_or("overflow lost")?;
    assert_eq!(
        buffered.hits().first().map(|hit| hit.url().as_str()),
        Some("https://example.com/three")
    );
    assert!(!buffered.has_next_page());
    Ok(())
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions verify the short page keeps its original rows and reports its output limit"
)]
fn search_fill_reports_a_merge_that_exceeds_the_byte_limit() -> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};

    let coverage = SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected);
    let hit = |url| {
        SearchResultUrl::parse(url).map(|url| SearchHit::new(url, NonZeroU16::MIN, NonZeroU16::MIN))
    };
    let mut page = SearchPage::new(
        vec![hit("https://example.com/alpha")?],
        vec![],
        coverage,
        vec![],
    );
    let mut next = SearchPage::new(
        vec![hit("https://example.com/bravo")?],
        vec![],
        coverage,
        vec![],
    );
    let bytes = page.retained_string_bytes().ok_or("missing byte count")?;
    assert_eq!(next.retained_string_bytes(), Some(bytes));
    assert!(!page.fill_hits(&mut next, 2, bytes, 1));
    assert_eq!(page.hits().len(), 1);
    assert_eq!(page.coverage().web(), WebCoverage::Partial);
    assert!(!page.has_next_page());
    assert!(matches!(
        page.issues(),
        [SearchIssue { placement_index: Some(placement), kind: SearchIssueKind::OutputLimit }]
            if placement.get() == 2
    ));
    Ok(())
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions verify answer retention when adding rows from a continuation"
)]
fn search_fill_preserves_the_first_captured_answer() -> Result<(), Box<dyn Error>> {
    use super::{SearchFeature, SearchHit, SearchResultUrl};

    let coverage = SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected);
    let hit = |url: &str| -> Result<SearchHit, Box<dyn Error>> {
        Ok(SearchHit::new(
            SearchResultUrl::parse(url)?,
            NonZeroU16::MIN,
            NonZeroU16::MIN,
        ))
    };
    let citation = SearchResultUrl::parse("https://example.com/citation")?;
    let answer = |text: &str| SearchFeature::Answer {
        placement_index: NonZeroU16::MIN,
        text: text.into(),
        citations: vec![citation.clone()],
    };
    let mut first = SearchPage::new(
        vec![hit("https://example.com/first")?],
        vec![],
        coverage,
        vec![],
    );
    let mut next = SearchPage::new(
        vec![hit("https://example.com/second")?],
        vec![answer("Captured answer")],
        coverage,
        vec![],
    );
    assert!(first.fill_hits(&mut next, 3, 4_096, 1));
    let mut last = SearchPage::new(
        vec![hit("https://example.com/third")?],
        vec![answer("Later answer")],
        coverage,
        vec![],
    );
    assert!(first.fill_hits(&mut last, 3, 4_096, 2));
    assert_eq!(first.hits().len(), 3);
    assert!(matches!(
        first.features(),
        [SearchFeature::Answer { placement_index, text, citations }]
            if placement_index.get() == 2 && text == "Captured answer" && citations == &[citation]
    ));
    assert_eq!(first.coverage().rich_features(), FeatureCoverage::Partial);
    Ok(())
}

#[cfg(feature = "browser")]
#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions prove retained browser pages keep their boundaries"
)]
fn search_managed_tab_buffers_rows_before_advancing_the_browser() -> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};

    let rows = (1..=5)
        .map(|position| {
            let rank = NonZeroU16::new(position).ok_or("rank")?;
            Ok(SearchHit::new(
                SearchResultUrl::parse(&format!("https://example.com/{position}"))?,
                rank,
                rank,
            ))
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    let mut page = SearchPage::new(
        rows,
        vec![],
        SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected),
        vec![],
    );
    page.prepare_managed_page(2, Some(1), None);
    let middle = page.buffered_page(2).ok_or("missing second page")?;
    let tail = middle.buffered_page(2).ok_or("missing third page")?;
    assert_eq!(page.hits().len(), 2);
    assert_eq!(middle.hits().len(), 2);
    assert_eq!(tail.hits().len(), 1);
    assert_eq!(tail.browser_cursor(), Some(1));
    assert!(tail.buffered_page(2).is_none());
    Ok(())
}

#[cfg(feature = "browser")]
#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions verify reused browser evidence"
)]
fn search_managed_tab_skips_known_destinations_when_dom_positions_change()
-> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};
    let known = SearchResultUrl::parse("https://example.com/known")?;
    let new = SearchResultUrl::parse("https://example.com/new")?;
    let mut page = SearchPage::new(
        vec![
            SearchHit::new(new.clone(), NonZeroU16::MIN, NonZeroU16::MIN),
            SearchHit::new(
                known.clone(),
                NonZeroU16::MIN.saturating_add(4),
                NonZeroU16::MIN.saturating_add(7),
            ),
        ],
        vec![],
        SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected),
        vec![],
    );
    page.retain_unseen_managed_hits(&[known].into(), 1);
    assert_eq!(page.hits().len(), 1);
    assert_eq!(page.hits().first().map(SearchHit::url), Some(&new));
    Ok(())
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions verify retained paging state"
)]
fn search_fill_excludes_previously_shown_destinations_across_page_boundaries()
-> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};
    use crate::internal::web_capture::RequestedWebTarget;

    let coverage = SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected);
    let page = |names: &[&str]| -> Result<SearchPage, Box<dyn Error>> {
        let hits = names
            .iter()
            .enumerate()
            .map(|(position, name)| {
                let rank = u16::try_from(position)
                    .ok()
                    .and_then(|number| NonZeroU16::MIN.checked_add(number))
                    .ok_or("rank")?;
                Ok(SearchHit::new(
                    SearchResultUrl::parse(&format!("https://example.com/{name}"))?,
                    rank,
                    rank,
                ))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        Ok(SearchPage::new(hits, vec![], coverage, vec![]))
    };

    let mut first = page(&["a", "b", "c"])?;
    first.remember_published(None);
    let history = first.published().ok_or("first page not recorded")?;
    let mut second = page(&["b", "d"])?;
    let seen = history.destinations();
    second.exclude_published(&seen, 3);

    let mut repeats = page(&["a", "c", "d"])?;
    repeats.set_continuation(Some(RequestedWebTarget::parse(
        "https://example.com/?q=sample&first=31",
    )?));
    repeats.exclude_published(&seen, 3);
    assert!(second.fill_hits(&mut repeats, 3, 8192, 3));
    assert_eq!(second.hits().len(), 1);
    assert!(second.has_next_page());

    let mut next = page(&["c", "e", "f", "g"])?;
    next.exclude_published(&seen, 3);
    assert!(second.fill_hits(&mut next, 3, 8192, 3));
    let urls: Vec<_> = second.hits().iter().map(|hit| hit.url().as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://example.com/d",
            "https://example.com/e",
            "https://example.com/f"
        ]
    );
    second.remember_published(Some(history.clone()));
    let published = second.published().ok_or("second page not recorded")?;
    assert_eq!(published.destinations().len(), 6);
    let buffered = second
        .buffered_page(3)
        .ok_or("buffered seventh destination lost")?;
    assert_eq!(
        buffered.hits().first().map(|hit| hit.url().as_str()),
        Some("https://example.com/g")
    );
    Ok(())
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions verify the visible result remains available"
)]
fn search_transport_failure_removes_unusable_continuation_and_retains_hits()
-> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};
    use crate::internal::engine::search::SearchFailure;
    use crate::internal::web_capture::RequestedWebTarget;

    let hit = SearchHit::new(
        SearchResultUrl::parse("https://example.com/result")?,
        NonZeroU16::MIN,
        NonZeroU16::MIN,
    );
    let mut page = SearchPage::new(
        vec![hit],
        vec![],
        SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected),
        vec![],
    );
    page.set_continuation(Some(RequestedWebTarget::parse(
        "https://example.com/?q=query&first=11",
    )?));
    page.fail_continuation(SearchFailure::TransportFailure);
    assert_eq!(page.hits().len(), 1);
    assert!(!page.has_next_page());
    assert_eq!(
        page.continuation_failure(),
        Some(SearchFailure::TransportFailure)
    );
    Ok(())
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions verify the repeated-page outcome"
)]
fn search_fill_reports_an_upstream_page_that_repeats_current_destinations()
-> Result<(), Box<dyn Error>> {
    use super::{SearchHit, SearchResultUrl};

    let hit = SearchHit::new(
        SearchResultUrl::parse("https://example.com/one")?,
        NonZeroU16::MIN,
        NonZeroU16::MIN,
    );
    let mut page = SearchPage::new(
        vec![hit],
        vec![],
        SearchCoverage::new(WebCoverage::Complete, FeatureCoverage::NotCollected),
        vec![],
    );
    let mut repeated = page.clone();
    assert!(!page.fill_hits(&mut repeated, 10, 8192, 1));
    assert_eq!(page.hits().len(), 1);
    assert_eq!(page.coverage().web(), WebCoverage::Partial);
    assert_eq!(
        page.issues(),
        [SearchIssue {
            placement_index: None,
            kind: SearchIssueKind::DuplicateDestination
        }]
    );
    Ok(())
}

#[test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions report search destination identity regressions"
)]
fn search_video_identity_ignores_observed_bing_tracking_and_preserves_playback_parameters()
-> Result<(), Box<dyn Error>> {
    use super::SearchResultUrl;
    let plain = SearchResultUrl::parse("https://www.youtube.com/watch?v=MnKP5jLIgOU")?;
    let tracked = SearchResultUrl::parse(
        "https://www.youtube.com/watch?v=MnKP5jLIgOU&ntb=1&msockid=5e2014a3ec3211f1a2a20e33b953cabf",
    )?;
    assert_eq!(plain.destination_key(), tracked.destination_key());
    assert_ne!(plain.as_str(), tracked.as_str());
    let timestamp =
        SearchResultUrl::parse("https://www.youtube.com/watch?v=MnKP5jLIgOU&t=42&ntb=1")?;
    assert_eq!(
        timestamp.destination_key(),
        "https://www.youtube.com/watch?v=MnKP5jLIgOU&t=42"
    );
    let other = SearchResultUrl::parse("https://example.com/watch?v=other&ntb=1")?;
    assert_eq!(other.destination_key(), other.as_str());
    Ok(())
}
