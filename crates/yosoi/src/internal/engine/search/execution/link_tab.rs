//! Retain browser context across navigation to observed pagination links.
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    browser::BrowserEngine,
    internal::{
        engine::{Document, PageRequest, request::new as new_request},
        web_capture::RequestedWebTarget,
    },
    policy::{Policy, search::Provider},
    request::Response,
    session::{ActionKind, SessionError, SessionRequestError},
};

use super::{
    super::page_evidence::{checked_next_target, same_search_page, visible_next_link},
    paging_browser::PagingBrowser,
};

#[derive(Clone, Default)]
pub(in crate::internal::engine::search) struct LinkTab(Arc<Mutex<Option<State>>>);

struct State {
    browser: PagingBrowser,
    target: Url,
}

impl LinkTab {
    pub(super) async fn observed_brave_page(&self) -> Option<(Document, Url)> {
        let (observation, url) = {
            let state = self.0.lock().await;
            let observation = state.as_ref()?.browser.work.observe().await.ok()?;
            let url = Url::parse(observation.url.as_deref()?).ok()?;
            if !same_search_page(Provider::Brave, &state.as_ref()?.target, &url) {
                return None;
            }
            (observation, url)
        };
        let document = Document::html(observation.id, observation.html?.into_bytes()).ok()?;
        Some((document, url))
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "The borrowed tab records its target after dispatch. The state guard is dropped in both branches."
    )]
    pub(super) async fn send(
        &self,
        provider: Provider,
        request: PageRequest,
        policy: &Policy,
        continuation: bool,
        cancellation: &CancellationToken,
    ) -> Result<Response, SessionRequestError> {
        let mut target =
            Url::parse(request.target().as_str()).map_err(|_| SessionError::InvalidInput)?;
        let mut request = request;
        let mut state = tokio::select! {
            () = cancellation.cancelled() => return Err(SessionError::Cancelled.into()),
            guard = self.0.lock() => guard,
        };
        if !continuation && state.is_none() {
            let mut actions = vec![ActionKind::Navigate];
            if provider != Provider::Bing {
                actions.push(ActionKind::Click);
            }
            let browser = PagingBrowser::acquire(policy, actions, cancellation).await?;
            *state = Some(State {
                browser,
                target: target.clone(),
            });
        }
        let current = state.as_mut().ok_or(SessionError::Closed)?;
        if continuation && checked_next_target(provider, &current.target, target.as_str()).is_none()
        {
            return Err(SessionError::InvalidInput.into());
        }
        // Bing's captured footer URLs work in the same tab even when the
        // corresponding control has disappeared from the rendered page.
        let link_selector = if continuation
            && provider != Provider::Bing
            && policy.browser.engine == BrowserEngine::Chrome
        {
            let observed = current.browser.work.observe().await?;
            let base = Url::parse(
                observed
                    .url
                    .as_deref()
                    .ok_or(SessionError::EvidenceUnavailable)?,
            )
            .map_err(|_| SessionError::InvalidInput)?;
            // The control lookup needs the live markup, not a second
            // rendered-document wire normalization of the entire page.
            let document = Document::html(
                observed.id,
                observed
                    .html
                    .ok_or(SessionError::EvidenceUnavailable)?
                    .into_bytes(),
            )
            .map_err(|_| SessionError::EvidenceUnavailable)?;
            let (live_target, selector) =
                visible_next_link(provider, &document, policy, &current.target, &base)
                    .ok_or(SessionError::InputTargetLost)?;
            if live_target.as_str() != target.as_str() {
                target =
                    Url::parse(live_target.as_str()).map_err(|_| SessionError::InvalidInput)?;
                request = new_request(live_target.as_str());
            }
            Some(selector)
        } else {
            None
        };
        let response = current
            .browser
            .send(request, policy, cancellation, link_selector)
            .await;
        if response.is_ok() {
            current.target = target;
            drop(state);
        } else {
            let finished = state.take();
            drop(state);
            if let Some(finished) = finished {
                let _ = finished.browser.close().await;
            }
        }
        response
    }

    pub(super) async fn close_at(&self, target: &RequestedWebTarget) -> Result<(), SessionError> {
        let finished = {
            let mut state = self.0.lock().await;
            if state
                .as_ref()
                .is_some_and(|state| state.target.as_str() == target.as_str())
            {
                state.take()
            } else {
                None
            }
        };
        if let Some(finished) = finished {
            finished.browser.close().await
        } else {
            Ok(())
        }
    }

    pub(in crate::internal::engine::search) async fn close(&self) -> Result<(), SessionError> {
        let state = {
            let mut state = self.0.lock().await;
            state.take()
        };
        if let Some(state) = state {
            state.browser.close().await
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Default)]
pub(in crate::internal::engine::search) struct LinkTabs {
    pub(super) brave_verification: bool,
    bing: LinkTab,
    brave: LinkTab,
    google: LinkTab,
}

impl LinkTabs {
    pub(super) fn get(&self, provider: Provider) -> Option<LinkTab> {
        match provider {
            Provider::Bing => Some(self.bing.clone()),
            Provider::Brave => Some(self.brave.clone()),
            Provider::Google => Some(self.google.clone()),
            Provider::DuckDuckGo => None,
        }
    }

    pub(in crate::internal::engine::search) async fn close(&self) -> Result<(), SessionError> {
        let bing = self.bing.close().await;
        let brave = self.brave.close().await;
        let google = self.google.close().await;
        bing.and(brave).and(google)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        internal::test_support::direct_http_fixture::{
            FixtureService, Protocol, Response as FixtureResponse,
        },
        internal::{
            documents::{LocateOutcome, Plan, css, output},
            engine::request::new as request,
        },
        policy::{Acquisition, BrowserMode, DocumentRequest, Page},
        request::{Attempt, DocumentOutcome},
    };
    use std::{error::Error, io, str::from_utf8, time::Duration};
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
        time::timeout,
    };

    #[tokio::test]
    #[ignore = "requires an installed regular Stable Chrome or Chromium and a display"]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "assertions verify observing a changed live page without dispatching a request"
    )]
    async fn link_tab_reads_the_page_after_a_manual_brave_handoff() -> Result<(), Box<dyn Error>> {
        let path = "/search?q=sky";
        let fixture = FixtureService::start(
            Protocol::Http,
            [(
                path.to_owned(),
                FixtureResponse::bytes(
                    429,
                    Some("text/html"),
                    br#"<!doctype html><button id="fixture-continue"
onclick="document.querySelector('main').id='ready'">Continue</button><main>Fixture results</main>"#,
                ),
            )],
        )
        .await;
        let policy = Policy {
            page: Page::new(vec![Acquisition::Browser(BrowserMode::Headful).documents(
                [
                    DocumentRequest::ResponseDocument,
                    DocumentRequest::RenderedDom,
                ],
            )])?,
            ..Policy::default()
        };
        let tab = LinkTab::default();
        let response = tab
            .send(
                Provider::Brave,
                request(fixture.url(path)),
                &policy,
                false,
                &CancellationToken::new(),
            )
            .await?;
        assert_eq!(
            response.attempts().next().and_then(Attempt::status),
            Some(429)
        );
        let plan = Plan::new([output("fixture_results", css("main#ready")?.text())?])?;
        let (blocked, _) = tab
            .observed_brave_page()
            .await
            .ok_or("missing blocked tab")?;
        assert!(matches!(
            blocked.bind(&policy).locate(&plan),
            LocateOutcome::NoMatch { .. }
        ));
        {
            let state = tab.0.lock().await;
            let current = state.as_ref().ok_or("missing fixture tab")?;
            current.browser.work.click("#fixture-continue").await?;
        }
        let (results, url) = tab
            .observed_brave_page()
            .await
            .ok_or("missing updated tab")?;
        assert_eq!(url.as_str(), fixture.url(path));
        assert!(matches!(
            results.bind(&policy).locate(&plan),
            LocateOutcome::Matched { .. }
        ));
        assert_eq!(
            fixture
                .requests()
                .await
                .iter()
                .filter(|request| request.path == path)
                .count(),
            1
        );
        tab.close().await?;
        drop(tab);
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an installed regular Stable Chrome or Chromium"]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "assertions verify navigating a captured Bing control within the retained tab"
    )]
    async fn link_tab_follows_captured_bing_footer_missing_from_live_dom()
    -> Result<(), Box<dyn Error>> {
        let mut first = FixtureResponse::bytes(
            200,
            Some("text/html"),
            br#"<!doctype html><a class="sb_pagN" id="fixture-footer" href="/search?q=sky&amp;first=11">Next</a>
<script>document.getElementById('fixture-footer').remove();</script>"#,
        );
        first
            .raw_headers
            .push(b"Set-Cookie: pagination_fixture=retained; Path=/".to_vec());
        let next = FixtureResponse::bytes(
            200,
            Some("text/html"),
            br#"<!doctype html><body>Second page</body>
<script>if (document.cookie.includes('pagination_fixture=retained')) document.body.dataset.retained = 'true';</script>"#,
        );
        let fixture = FixtureService::start(
            Protocol::Http,
            [
                ("/search?q=sky".to_owned(), first),
                ("/search?q=sky&first=11".to_owned(), next),
            ],
        )
        .await;
        let policy = Policy {
            page: Page::new(vec![Acquisition::Browser(BrowserMode::Headless).documents(
                [
                    DocumentRequest::ResponseDocument,
                    DocumentRequest::RenderedDom,
                ],
            )])?,
            ..Policy::default()
        };
        let tab = LinkTab::default();
        let cancellation = CancellationToken::new();
        let opening = tab
            .send(
                Provider::Bing,
                request(fixture.url("/search?q=sky")),
                &policy,
                false,
                &cancellation,
            )
            .await?;
        let footer = Plan::new([output("next_text", css("a#fixture-footer")?.text())?])?;
        for class in [
            DocumentRequest::ResponseDocument,
            DocumentRequest::RenderedDom,
        ] {
            let document = opening
                .attempts()
                .flat_map(Attempt::documents)
                .find(|document| document.requested() == class)
                .and_then(|document| document.outcome().document())
                .ok_or("missing opening document")?;
            assert!(matches!(
                (class, document.locate(&footer)),
                (
                    DocumentRequest::ResponseDocument,
                    LocateOutcome::Matched { .. }
                ) | (DocumentRequest::RenderedDom, LocateOutcome::NoMatch { .. })
            ));
        }
        let continuation = tab
            .send(
                Provider::Bing,
                request(fixture.url("/search?q=sky&first=11")),
                &policy,
                true,
                &cancellation,
            )
            .await?;
        let requests = fixture.requests().await;
        assert_eq!(
            continuation.attempts().next().and_then(Attempt::status),
            Some(200),
            "captured Bing footer request did not return a response; fixture requests: {requests:?}"
        );
        let rendered = continuation
            .attempts()
            .flat_map(Attempt::documents)
            .find(|document| document.requested() == DocumentRequest::RenderedDom)
            .ok_or("missing rendered document slot")?;
        let DocumentOutcome::Produced(rendered) = rendered.outcome() else {
            return Err(format!(
                "Bing fixture did not produce rendered DOM: {:?}",
                rendered.outcome()
            )
            .into());
        };
        let retained = Plan::new([output(
            "retained_tab",
            css(r#"body[data-retained="true"]"#)?.text(),
        )?])?;
        assert!(matches!(
            rendered.locate(&retained),
            LocateOutcome::Matched { .. }
        ));
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path == "/search?q=sky&first=11")
                .count(),
            1
        );
        tab.close().await?;
        drop(tab);
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an installed regular Stable Chrome or Chromium"]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "assertions verify normal browser state continuity"
    )]
    async fn link_tab_keeps_browser_state_for_the_captured_next_request()
    -> Result<(), Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let mut clicked = None;
            let mut dom_ready = false;
            let mut waiting_script = None;
            const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
            for _ in 0..12 {
                let (mut stream, _) = listener.accept().await?;
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    if header.len() >= 8192 {
                        return Err(io::Error::other("fixture header exceeded its bound"));
                    }
                    header.push(stream.read_u8().await?);
                }
                let header = String::from_utf8_lossy(&header);
                let line = header.lines().next().unwrap_or_default();
                let response = if line.starts_with("GET /search?q=sky&start=10&view=live ") {
                    let has_cookie = header.lines().any(|line| {
                        line.to_ascii_lowercase().starts_with("cookie:")
                            && line.contains("page_session=fixture")
                            && line.contains("clicked=fixture")
                    });
                    let status = if has_cookie {
                        "200 OK"
                    } else {
                        "400 Bad Request"
                    };
                    clicked = Some(has_cookie);
                    let body = r#"<!doctype html><title>Second page</title>
<script>document.addEventListener('DOMContentLoaded', () => fetch('/dom-ready'));</script>
<script async src="/rows.js"></script><main id="results"></main>"#;
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if line.starts_with("GET /rows.js ") {
                    if dom_ready {
                        send_results_script(stream).await?;
                        return clicked.ok_or_else(|| io::Error::other("next request missing"));
                    }
                    waiting_script = Some(stream);
                    continue;
                } else if line.starts_with("GET /dom-ready ") {
                    dom_ready = true;
                    stream.write_all(NO_CONTENT.as_bytes()).await?;
                    if let Some(waiting) = waiting_script.take() {
                        send_results_script(waiting).await?;
                        return clicked.ok_or_else(|| io::Error::other("next request missing"));
                    }
                    continue;
                } else if line.starts_with("GET /search?q=sky ") {
                    let body = r#"<!doctype html><title>First page</title><div style="height:4500px"></div><a id="pnnext" href="/search?q=sky&amp;start=10" onclick="document.cookie='clicked=fixture; Path=/'">Next</a><script>document.getElementById('pnnext').href='/search?q=sky&start=10&view=live';</script>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nSet-Cookie: page_session=fixture; Path=/; HttpOnly\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    NO_CONTENT.into()
                };
                stream.write_all(response.as_bytes()).await?;
            }
            Err(io::Error::other("captured next request did not arrive"))
        });
        let policy = Policy {
            page: Page::new(vec![Acquisition::Browser(BrowserMode::Headless).documents(
                [
                    DocumentRequest::ResponseDocument,
                    DocumentRequest::RenderedDom,
                ],
            )])?,
            ..Policy::default()
        };
        let tab = LinkTab::default();
        let cancellation = CancellationToken::new();
        let first = tab
            .send(
                Provider::Google,
                request(format!("{base}/search?q=sky")),
                &policy,
                false,
                &cancellation,
            )
            .await?;
        assert_eq!(first.attempts().next().and_then(Attempt::status), Some(200));
        let next = tab
            .send(
                Provider::Google,
                request(format!("{base}/search?q=sky&start=10")),
                &policy,
                true,
                &cancellation,
            )
            .await?;
        assert_eq!(next.attempts().next().and_then(Attempt::status), Some(200));
        let rendered = next
            .attempts()
            .flat_map(Attempt::documents)
            .find_map(|document| match document.outcome() {
                DocumentOutcome::Produced(value)
                    if document.requested() == DocumentRequest::RenderedDom =>
                {
                    Some(value)
                }
                _ => None,
            })
            .ok_or("rendered next document missing")?;
        assert!(from_utf8(rendered.bytes())?.contains("rows-ready-fixture"));
        assert!(timeout(Duration::from_secs(5), server).await???);
        tab.close().await?;
        drop(tab);
        Ok(())
    }

    async fn send_results_script(mut stream: TcpStream) -> io::Result<()> {
        let script = r#"document.getElementById('results').textContent = 'rows-ready-fixture';"#;
        stream.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{script}", script.len()).as_bytes(),
        ).await
    }
}
