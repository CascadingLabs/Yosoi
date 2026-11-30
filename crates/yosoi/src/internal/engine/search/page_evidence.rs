use std::{collections::HashSet, num::NonZeroU16};

use url::Url;

use crate::internal::{
    documents::{LocateOutcome, Plan, ProjectedValue, css, output},
    engine::Document,
    policy::{Policy, policy::search::Provider},
    web_capture::RequestedWebTarget,
};

use super::{FeatureCoverage, ProviderOutcome, SearchFeature, SearchResultUrl};

pub(super) fn enrich(
    outcome: &mut ProviderOutcome,
    provider: Provider,
    document: &Document,
    policy: &Policy,
    page_url: &str,
    output_limit: usize,
) {
    let ProviderOutcome::Results(page) = outcome else {
        return;
    };
    let Ok(base) = Url::parse(page_url) else {
        return;
    };
    if !page.has_next_page() {
        page.set_continuation(next_target(provider, document, policy, &base));
    }
    if !page
        .features()
        .iter()
        .any(|feature| matches!(feature, SearchFeature::Answer { .. }))
        && let Some(answer) = ai_overview(provider, document, policy, &base, output_limit)
    {
        page.push_feature(answer, FeatureCoverage::Partial, output_limit);
    }
}

fn next_target(
    provider: Provider,
    document: &Document,
    policy: &Policy,
    base: &Url,
) -> Option<RequestedWebTarget> {
    find_next_link(provider, document, policy, base).map(|(target, _, _)| target)
}

#[cfg(feature = "browser")]
pub(super) fn visible_next_link(
    provider: Provider,
    document: &Document,
    policy: &Policy,
    recorded: &Url,
    observed: &Url,
) -> Option<(RequestedWebTarget, String)> {
    if !same_search_page(provider, recorded, observed) {
        return None;
    }
    let (target, selector, href) = find_next_link(provider, document, policy, observed)?;
    if href.chars().any(char::is_control)
        || checked_next_target(provider, recorded, target.as_str()).is_none()
    {
        return None;
    }
    let mut quoted = String::with_capacity(href.len());
    for c in href.chars() {
        if matches!(c, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    Some((target, format!(r#"{selector}[href="{quoted}"]"#)))
}

#[cfg(feature = "browser")]
pub(super) fn same_search_page(provider: Provider, recorded: &Url, observed: &Url) -> bool {
    if recorded == observed {
        return true;
    }
    if !same_search_query(recorded, observed) {
        return false;
    }
    let Some((key, initial)) = offset_key(provider) else {
        return false;
    };
    let (Ok(recorded), Ok(observed)) = (page_offset(recorded, key), page_offset(observed, key))
    else {
        return false;
    };
    recorded.unwrap_or(initial) == observed.unwrap_or(initial)
}

fn find_next_link(
    provider: Provider,
    document: &Document,
    policy: &Policy,
    base: &Url,
) -> Option<(RequestedWebTarget, &'static str, String)> {
    let selectors: &[&str] = match provider {
        Provider::Google => &["a#pnnext", "a[rel=\"next\"]"],
        Provider::Bing => &["a.sb_pagN", "a[rel=\"next\"]"],
        Provider::Brave => &["#pagination-snippet a.icon-end[href]", "a[rel=\"next\"]"],
        Provider::DuckDuckGo => &["a[rel=\"next\"]"],
    };
    let mut repeated_bing_next = false;
    for &selector in selectors {
        let locator = css(selector).ok()?.attribute("href").ok()?;
        let plan = Plan::new([output("search_next", locator).ok()?]).ok()?;
        let LocateOutcome::Matched { result } = document.bind(policy).locate(&plan) else {
            continue;
        };
        if let [finding] = result.findings()
            && let ProjectedValue::Attribute { value, .. } = finding.value()
        {
            if let Some(target) = checked_next_target(provider, base, value) {
                return Some((target, selector, value.clone()));
            }
            if provider == Provider::Bing
                && let Ok(link) = base.join(value)
                && same_search_query(base, &link)
                && let Ok(Some(offset)) = page_offset(base, "first")
            {
                repeated_bing_next |= page_offset(&link, "first") == Ok(Some(offset));
            }
        }
    }
    if repeated_bing_next {
        return bing_numbered_next(document, policy, base);
    }
    None
}

fn bing_numbered_next(
    document: &Document,
    policy: &Policy,
    base: &Url,
) -> Option<(RequestedWebTarget, &'static str, String)> {
    const SELECTOR: &str = ".b_pag nav a.b_widePag[aria-label][href]";
    let locator = css(SELECTOR).ok()?.attribute("href").ok()?;
    let plan = Plan::new([output("search_next", locator).ok()?]).ok()?;
    let LocateOutcome::Matched { result } = document.bind(policy).locate(&plan) else {
        return None;
    };
    // Bing can serve the same results and offer the offset we just visited.
    // Use the nearest advancing link already offered by that same footer.
    result
        .findings()
        .iter()
        .filter_map(|finding| {
            let ProjectedValue::Attribute { value, .. } = finding.value() else {
                return None;
            };
            let target = checked_next_target(Provider::Bing, base, value)?;
            let offset = page_offset(&Url::parse(target.as_str()).ok()?, "first").ok()??;
            Some((offset, target, value))
        })
        .min_by_key(|(offset, _, _)| *offset)
        .map(|(_, target, href)| (target, SELECTOR, href.clone()))
}

pub(super) fn checked_next_target(
    provider: Provider,
    base: &Url,
    value: &str,
) -> Option<RequestedWebTarget> {
    let url = base.join(value).ok()?;
    if !same_search_query(base, &url)
        || url.fragment().is_some()
        || &url == base
        || url.as_str().len() > 8192
        || !advances_offset(provider, base, &url)
    {
        return None;
    }
    RequestedWebTarget::parse(url.as_str()).ok()
}

fn same_search_query(base: &Url, target: &Url) -> bool {
    if target.origin() != base.origin()
        || target.path() != base.path()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return false;
    }
    let mut base_query = base.query_pairs().filter(|(key, _)| key == "q");
    let mut target_query = target.query_pairs().filter(|(key, _)| key == "q");
    matches!((base_query.next(), target_query.next()),
        (Some((_, base)), Some((_, target))) if base == target)
        && base_query.next().is_none()
        && target_query.next().is_none()
}

const fn offset_key(provider: Provider) -> Option<(&'static str, u64)> {
    match provider {
        Provider::Bing => Some(("first", 1)),
        Provider::Brave => Some(("offset", 0)),
        Provider::Google => Some(("start", 0)),
        Provider::DuckDuckGo => None,
    }
}

fn advances_offset(provider: Provider, base: &Url, next: &Url) -> bool {
    let Some((key, initial)) = offset_key(provider) else {
        return true;
    };
    let (Ok(before), Ok(after)) = (page_offset(base, key), page_offset(next, key)) else {
        return false;
    };
    match (before, after) {
        (None, None) => true,
        (before, Some(after)) => after > before.unwrap_or(initial),
        (Some(_), None) => false,
    }
}

fn page_offset(url: &Url, key: &str) -> Result<Option<u64>, ()> {
    let mut offsets = url.query_pairs().filter(|(name, _)| name == key);
    let Some((_, value)) = offsets.next() else {
        return Ok(None);
    };
    if offsets.next().is_some() {
        return Err(());
    }
    value.parse().map(Some).map_err(|_| ())
}

fn ai_overview(
    provider: Provider,
    document: &Document,
    policy: &Policy,
    base: &Url,
    output_limit: usize,
) -> Option<SearchFeature> {
    let label = match provider {
        Provider::Google => "AI Overview",
        Provider::Bing => "Copilot Search",
        Provider::Brave => "Answer with AI",
        Provider::DuckDuckGo => "Search Assist",
    };
    let region = format!("[role=\"region\"][aria-label=\"{label}\"]");
    let text_id = "ai_overview_text";
    let link_id = "ai_overview_link";
    let heading_id = "ai_overview_heading";
    let plan = Plan::new([
        output(text_id, css(&region).ok()?.text()).ok()?,
        output(
            link_id,
            css(format!("{region} a[href]"))
                .ok()?
                .attribute("href")
                .ok()?,
        )
        .ok()?,
    ])
    .ok()?;
    if let Some(feature) = locate_answer(document, policy, base, output_limit, &plan, label, false)
    {
        return Some(feature);
    }

    if provider != Provider::Google {
        return None;
    }
    // Google's rendered results use a separate answer column and source cards.
    // Require the observed heading before interpreting the surrounding layout.
    let plan = Plan::new([
        output(
            heading_id,
            css(r#"section.bzXtMb [role="heading"] strong"#)
                .ok()?
                .text(),
        )
        .ok()?,
        output(
            text_id,
            css(r#"section.bzXtMb [data-container-id="main-col"]"#)
                .ok()?
                .text(),
        )
        .ok()?,
        output(
            link_id,
            css(r#"section.bzXtMb [data-container-id="rhs-col"] a.vIWmYe[href]"#)
                .ok()?
                .attribute("href")
                .ok()?,
        )
        .ok()?,
    ])
    .ok()?;
    locate_answer(document, policy, base, output_limit, &plan, label, true)
}

fn locate_answer(
    document: &Document,
    policy: &Policy,
    base: &Url,
    output_limit: usize,
    plan: &Plan,
    label: &str,
    google_cards: bool,
) -> Option<SearchFeature> {
    let LocateOutcome::Matched { result } = document.bind(policy).locate(plan) else {
        return None;
    };
    if google_cards && !result.findings().iter().any(|finding| {
        finding.output_id().as_str() == "ai_overview_heading"
            && matches!(finding.value(), ProjectedValue::Text(heading) if heading.trim() == label)
    }) {
        return None;
    }
    let mut texts = result
        .findings()
        .iter()
        .filter(|finding| finding.output_id().as_str() == "ai_overview_text")
        .filter_map(|finding| match finding.value() {
            ProjectedValue::Text(text) if !text.trim().is_empty() => Some(text),
            _ => None,
        });
    let text = texts.next()?;
    if texts.next().is_some() || text.trim() == label || text.len() > output_limit {
        return None;
    }
    let mut retained = text.len();
    let mut seen = HashSet::new();
    let mut citations = Vec::new();
    for finding in result.findings() {
        let ProjectedValue::Attribute { value, .. } = finding.value() else {
            continue;
        };
        let Some(url) = base
            .join(value)
            .ok()
            .filter(|url| url.origin() != base.origin() || (google_cards && url.path() == "/goto"))
        else {
            continue;
        };
        let Ok(citation) = SearchResultUrl::parse(url.as_str()) else {
            continue;
        };
        if !seen.insert(citation.as_str().to_owned()) {
            continue;
        }
        let Some(next) = retained
            .checked_add(citation.as_str().len())
            .filter(|next| *next <= output_limit)
        else {
            break;
        };
        retained = next;
        citations.push(citation);
    }
    Some(SearchFeature::Answer {
        placement_index: NonZeroU16::MIN,
        text: text.clone(),
        citations,
    })
}

#[cfg(test)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions report extraction regressions"
)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn search_next_uses_one_provider_link_for_the_same_query() -> Result<(), Box<dyn Error>> {
        let base = Url::parse("https://www.google.com/search?q=rust+book")?;
        let policy = Policy::default();
        let markup = r#"<a id="pnnext" href="/search?q=rust%20book&amp;start=10">Next</a>"#;
        let document = Document::html("next-link", markup.as_bytes().to_vec())?;
        let next = next_target(Provider::Google, &document, &policy, &base);
        assert_eq!(
            next.as_ref().map(RequestedWebTarget::as_str),
            Some("https://www.google.com/search?q=rust%20book&start=10")
        );
        for invalid in [
            "https://example.org/search?q=rust+book&start=10",
            "/other?q=rust+book&start=10",
            "/search?q=other&start=10",
            "/search?q=rust+book&q=other&start=10",
            "/search?q=rust+book",
        ] {
            assert!(
                checked_next_target(Provider::Google, &base, invalid).is_none(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn search_same_or_backward_bing_offset_does_not_offer_next() -> Result<(), Box<dyn Error>> {
        let base = Url::parse("https://www.bing.com/search?q=sky&first=11&FORM=PORE")?;
        for invalid in [
            "/search?q=sky&first=11&FORM=RERE",
            "/search?q=sky&first=1",
            "/search?q=sky&source=next",
            "/search?q=sky&first=21&first=31",
            "/search?q=sky&first=unknown",
        ] {
            assert!(
                checked_next_target(Provider::Bing, &base, invalid).is_none(),
                "{invalid}"
            );
        }
        assert!(checked_next_target(Provider::Bing, &base, "/search?q=sky&first=21").is_some());
        Ok(())
    }

    #[test]
    fn search_bing_uses_the_nearest_footer_page_after_next_repeats() -> Result<(), Box<dyn Error>> {
        let first = Url::parse("https://www.bing.com/search?q=sky")?;
        let repeated = first.join("/search?q=sky&first=11&FORM=PORE")?;
        let policy = Policy::default();
        let markup =
            br#"<a class="b_widePag" aria-label="Page 3" href="/search?q=sky&amp;first=12">Outside the footer</a>
          <li class="b_pag"><nav>
            <a class="b_widePag" aria-label="Page 2" href="/search?q=sky&amp;first=11">2</a>
            <a class="b_widePag" aria-label="Page 3" href="/search?q=rain&amp;first=16">Different query</a>
            <a class="b_widePag" aria-label="Page 4" href="/search?q=sky&amp;first=31">4</a>
            <a class="b_widePag" aria-label="Page 3" href="/search?q=sky&amp;first=21">3</a>
            <a class="sb_pagN b_widePag" aria-label="Next page" href="/search?q=sky&amp;first=11&amp;FORM=REPEAT">Next</a>
          </nav></li>"#;
        let document = Document::html("bing-numbered-next", markup.to_vec())?;

        let expected_next = "https://www.bing.com/search?q=sky&first=11&FORM=REPEAT";
        let expected_numbered = "https://www.bing.com/search?q=sky&first=21";
        for (base, expected) in [(&first, expected_next), (&repeated, expected_numbered)] {
            assert_eq!(
                next_target(Provider::Bing, &document, &policy, base)
                    .as_ref()
                    .map(RequestedWebTarget::as_str),
                Some(expected)
            );
        }
        #[cfg(feature = "browser")]
        {
            let (target, selector) =
                visible_next_link(Provider::Bing, &document, &policy, &repeated, &repeated)
                    .ok_or("missing visible numbered link")?;
            assert_eq!(target.as_str(), expected_numbered);
            assert!(selector.ends_with(r#"[href="/search?q=sky&first=21"]"#));
        }
        Ok(())
    }

    #[test]
    fn search_ai_overview_keeps_text_and_region_links_for_each_provider()
    -> Result<(), Box<dyn Error>> {
        let policy = Policy::default();
        for (provider, label, url) in [
            (
                Provider::Google,
                "AI Overview",
                "https://www.google.com/search?q=test",
            ),
            (
                Provider::Bing,
                "Copilot Search",
                "https://www.bing.com/search?q=test",
            ),
            (
                Provider::DuckDuckGo,
                "Search Assist",
                "https://duckduckgo.com/?q=test",
            ),
            (
                Provider::Brave,
                "Answer with AI",
                "https://search.brave.com/search?q=test",
            ),
        ] {
            let html = format!(
                r#"<a href="https://unrelated.example/">Unrelated</a>
                <div role="region" aria-label="{label}">
                  <p>A provider answer.</p><a href="https://source.example/">Source</a>
                  <a href="https://source.example/">Repeated source</a>
                </div>"#
            );
            let document = Document::observed_dom("ai-overview", 1, html.into_bytes(), &policy)?;
            let base = Url::parse(url)?;
            let Some(SearchFeature::Answer {
                text, citations, ..
            }) = ai_overview(provider, &document, &policy, &base, 4096)
            else {
                return Err(format!("missing answer for {label}").into());
            };
            assert!(text.contains("A provider answer."));
            assert_eq!(citations.len(), 1);
            assert_eq!(
                citations.first().map(SearchResultUrl::as_str),
                Some("https://source.example/")
            );
        }
        Ok(())
    }
    #[test]
    fn search_google_overview_retains_source_card_links_from_observed_layout()
    -> Result<(), Box<dyn Error>> {
        let policy = Policy::default();
        let base = Url::parse("https://www.google.com/search?q=rust")?;
        let markup = br#"<section class="bzXtMb">
            <div role="heading"><strong>AI Overview</strong></div>
            <div data-container-id="main-col"><p>Captured answer text.</p></div>
            <div data-container-id="rhs-col">
                <a class="vIWmYe" href="/goto?url=opaque">Provider source</a>
            </div>
            <a href="https://unrelated.example/">Unrelated</a>
        </section>"#;
        let document = Document::observed_dom("google-ai-overview", 1, markup.to_vec(), &policy)?;
        let Some(SearchFeature::Answer {
            text, citations, ..
        }) = ai_overview(Provider::Google, &document, &policy, &base, 4096)
        else {
            return Err("missing Google AI Overview".into());
        };
        assert_eq!(text, "Captured answer text.");
        assert_eq!(citations.len(), 1);
        assert_eq!(
            citations.first().map(SearchResultUrl::as_str),
            Some("https://www.google.com/goto?url=opaque")
        );
        Ok(())
    }
}
