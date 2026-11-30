use std::{
    future::pending,
    io::{self, Write as _},
};

use anyhow::{Context as _, Result};
use crossterm::{
    event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    terminal::{disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use yosoi::{
    CancellationToken,
    policy::{AcquisitionKind, BrowserMode, search::Provider},
    search::{
        BoundSearchRequest, ProviderOutcome, ProviderResult, SearchFailure, SearchIssueKind,
        SearchPage, SearchResponse,
    },
    surface::{Budget, Entry, Page, Session, SessionPolicy, Surface},
};

use crate::{
    presentation::Theme,
    progress::Spinner,
    surface_command::{command_input, interruption},
};

use super::view::names::{failure_name, provider_name, unavailable_name};

const PAGE_BUDGET: Budget = Budget {
    items: 10,
    bytes: 16_384,
};

struct HistoryPage {
    surface: Page,
    terminal_entries: Vec<Entry>,
    search: SearchPage,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Current,
    Next,
    Previous,
    Quit,
    #[serde(skip)]
    Interrupt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    #[serde(default)]
    id: Value,
    op: Operation,
}

struct RawTerminal;

impl RawTerminal {
    fn enable() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

enum Input {
    Machine(Receiver<io::Result<Vec<u8>>>),
    Terminal {
        events: EventStream,
        _raw: RawTerminal,
    },
}

impl Input {
    fn open(machine: bool) -> Result<Self> {
        if machine {
            return Ok(Self::Machine(command_input()?));
        }
        let raw = RawTerminal::enable().context("could not enable immediate key input")?;
        Ok(Self::Terminal {
            events: EventStream::new(),
            _raw: raw,
        })
    }

    async fn next(&mut self) -> Result<Option<Command>> {
        match self {
            Self::Machine(input) => {
                while let Some(line) = input.recv().await {
                    let line = line?;
                    if line.is_empty() {
                        break;
                    }
                    anyhow::ensure!(line.len() <= 65_536, "Search command input is too long");
                    if let Ok(command) = serde_json::from_slice(&line) {
                        return Ok(Some(command));
                    }
                    notice(
                        true,
                        &Value::Null,
                        "Expected current, next, previous, or quit.",
                    )?;
                }
                Ok(None)
            }
            Self::Terminal { events, .. } => Ok(next_key(events).await?.map(|op| Command {
                id: Value::Null,
                op,
            })),
        }
    }

    async fn cancel_loading(&mut self) -> Result<Operation> {
        let Self::Terminal { events, .. } = self else {
            return pending().await;
        };
        loop {
            match next_key(events).await? {
                Some(Operation::Interrupt) => return Ok(Operation::Interrupt),
                Some(Operation::Quit) | None => return Ok(Operation::Quit),
                _ => {}
            }
        }
    }
}

async fn next_key(events: &mut EventStream) -> io::Result<Option<Operation>> {
    while let Some(event) = events.next().await {
        if let Event::Key(key) = event?
            && let Some(operation) = key_operation(key)
        {
            return Ok(Some(operation));
        }
    }
    Ok(None)
}

fn key_operation(key: KeyEvent) -> Option<Operation> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    if key.modifiers == KeyModifiers::CONTROL {
        return match key.code {
            KeyCode::Char('c' | 'C') => Some(Operation::Interrupt),
            KeyCode::Char('d' | 'D') => Some(Operation::Quit),
            _ => None,
        };
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return None;
    }
    match key.code {
        KeyCode::Char('n' | 'N') => Some(Operation::Next),
        KeyCode::Char('p' | 'P') => Some(Operation::Previous),
        KeyCode::Char('q' | 'Q') | KeyCode::Esc => Some(Operation::Quit),
        _ => None,
    }
}

pub(super) fn selected_result(response: &SearchResponse) -> Option<&ProviderResult> {
    let selected = response.selected_provider()?;
    response
        .providers()
        .iter()
        .find(|result| result.provider() == selected)
}

pub(super) fn brave_verification_pending(response: &SearchResponse) -> bool {
    selected_result(response).is_some_and(|provider| {
        provider.provider() == Provider::Brave
            && matches!(
                provider.profile().acquisition,
                Some(AcquisitionKind::Browser {
                    mode: BrowserMode::Headful
                })
            )
            && matches!(
                provider.outcome(),
                ProviderOutcome::Failed(SearchFailure::Challenge | SearchFailure::RateLimited)
            )
    })
}

pub(super) async fn wait_for_brave_verification(
    request: &BoundSearchRequest<'_>,
    response: &mut SearchResponse,
) -> Result<bool> {
    let _raw = RawTerminal::enable().context("could not enable immediate key input")?;
    let mut events = EventStream::new();
    verify_brave_in_tab(request, response, None, &mut events).await
}

async fn verify_brave_in_tab(
    request: &BoundSearchRequest<'_>,
    response: &mut SearchResponse,
    previous: Option<&SearchResponse>,
    events: &mut EventStream,
) -> Result<bool> {
    let url = super::docker_browser::open_viewer().await?;
    let result = wait_for_brave_results(request, response, previous, events, &url).await;
    let closed = super::docker_browser::close_viewer().await;
    let interrupted = result?;
    closed?;
    Ok(interrupted)
}

async fn wait_for_brave_results(
    request: &BoundSearchRequest<'_>,
    response: &mut SearchResponse,
    previous: Option<&SearchResponse>,
    events: &mut EventStream,
    viewer_url: &str,
) -> Result<bool> {
    let interrupted = interruption();
    tokio::pin!(interrupted);
    notice(
        false,
        &Value::Null,
        "Brave blocked this page. If the viewer shows Verify, complete it there. Once results appear, press Enter here, or q to quit.",
    )?;
    {
        let mut output = io::stdout().lock();
        write!(output, "{viewer_url}\r\n")?;
        output.flush()?;
    }
    loop {
        let event = tokio::select! {
            event = events.next() => event,
            result = &mut interrupted => {
                result.context("could not listen for terminal interruption")?;
                return Ok(true);
            }
        };
        let Some(event) = event.transpose()? else {
            return Ok(false);
        };
        let Event::Key(key) = event else {
            continue;
        };
        match key_operation(key) {
            Some(Operation::Interrupt) => return Ok(true),
            Some(Operation::Quit) => return Ok(false),
            _ if key.code == KeyCode::Enter && key.kind == KeyEventKind::Press => {
                if request.capture_verified_brave(response, previous).await? {
                    return Ok(false);
                }
                notice(
                    false,
                    &Value::Null,
                    "Waiting for Brave results in the existing tab. Press Enter to check again or q to quit.",
                )?;
            }
            _ => {}
        }
    }
}

fn capture(
    response: &SearchResponse,
    result: &ProviderResult,
    page: &SearchPage,
    machine: bool,
) -> Result<HistoryPage> {
    let session = Session::new(
        Surface::from_search_result(response.request_id(), result)?,
        SessionPolicy::default(),
    )?;
    let cursor = session.cursor()?;
    let surface = cursor.overview(None, PAGE_BUDGET)?;
    let mut terminal_entries = Vec::new();
    if !machine {
        terminal_entries.extend(surface.entries.iter().cloned());
        let mut continuation = surface.next.clone();
        while let Some(token) = continuation.as_ref() {
            let overview = cursor.overview(Some(token), PAGE_BUDGET)?;
            // Keep the normal bounded issue list while showing all results
            // and provider overviews from the same Surface.
            terminal_entries.extend(
                overview
                    .entries
                    .into_iter()
                    .filter(|entry| entry.kind != "search_issue"),
            );
            continuation = overview.next;
        }
    }
    Ok(HistoryPage {
        surface,
        terminal_entries,
        search: page.clone(),
    })
}

#[expect(
    clippy::significant_drop_tightening,
    reason = "The latest response retains the provider continuation across the input loop. Temporary responses either move into it or leave through a branch exit."
)]
pub(super) async fn browse(
    request: &BoundSearchRequest<'_>,
    original: &SearchResponse,
    provider: &ProviderResult,
    page: &SearchPage,
    machine: bool,
    verify_in_browser: bool,
) -> Result<bool> {
    let name = provider_name(provider.provider());
    let mut history = vec![capture(original, provider, page, machine)?];
    let mut latest = None;
    let mut provider_more = page.has_next_page();
    let mut current = 0_usize;
    let mut input = Input::open(machine)?;
    let interrupted = interruption();
    tokio::pin!(interrupted);

    show_page(
        machine,
        &Value::Null,
        name,
        current,
        &history,
        provider_more,
    )?;
    loop {
        let Some(Command { id, op }) = (tokio::select! {
            command = input.next() => command?,
            result = &mut interrupted => {
                result.context("could not listen for terminal interruption")?;
                return Ok(true);
            }
        }) else {
            return Ok(false);
        };
        match op {
            Operation::Interrupt => return Ok(true),
            Operation::Quit => {
                if machine {
                    write_json(&json!({"id": id, "ok": true, "closed": true}))?;
                }
                return Ok(false);
            }
            Operation::Current => {}
            Operation::Previous => {
                if current == 0 {
                    notice(machine, &id, "There is no previous page.")?;
                    continue;
                }
                current = current.saturating_sub(1);
            }
            Operation::Next => {
                let next_index = current.saturating_add(1);
                if history.get(next_index).is_none() {
                    if !provider_more {
                        notice(machine, &id, "End of captured results.")?;
                        continue;
                    }
                    let fetched = {
                        let cancellation = CancellationToken::new();
                        let send =
                            request.send_next(latest.as_ref().unwrap_or(original), &cancellation);
                        tokio::pin!(send);
                        let mut spinner = Spinner::new("Loading next page…", !machine);
                        loop {
                            tokio::select! {
                                result = &mut send => break result,
                                signal = &mut interrupted => {
                                    cancellation.cancel();
                                    let _ = (&mut send).await;
                                    signal.context("could not listen for terminal interruption")?;
                                    return Ok(true);
                                }
                                key = input.cancel_loading() => {
                                    cancellation.cancel();
                                    let _ = (&mut send).await;
                                    return Ok(matches!(key?, Operation::Interrupt));
                                }
                                () = spinner.tick() => {}
                            }
                        }
                    };
                    let mut response = match fetched {
                        Ok(Some(response)) => response,
                        Ok(None) => {
                            provider_more = false;
                            notice(machine, &id, "End of captured results.")?;
                            continue;
                        }
                        Err(error) => {
                            notice(
                                machine,
                                &id,
                                &format!("Could not load the next page ({error})."),
                            )?;
                            continue;
                        }
                    };
                    if verify_in_browser
                        && brave_verification_pending(&response)
                        && let Input::Terminal { events, .. } = &mut input
                    {
                        let prior = latest.as_ref().unwrap_or(original);
                        if verify_brave_in_tab(request, &mut response, Some(prior), events).await? {
                            return Ok(true);
                        }
                        if brave_verification_pending(&response) {
                            return Ok(false);
                        }
                    }
                    let result =
                        selected_result(&response).context("provider selection missing")?;
                    let page = match result.outcome() {
                        ProviderOutcome::Results(page) => page,
                        ProviderOutcome::Empty => {
                            provider_more = false;
                            notice(machine, &id, "End of captured results.")?;
                            continue;
                        }
                        outcome => {
                            if matches!(
                                outcome,
                                ProviderOutcome::Failed(
                                    SearchFailure::Challenge
                                        | SearchFailure::RateLimited
                                        | SearchFailure::TransportFailure
                                )
                            ) {
                                provider_more = false;
                            }
                            notice(
                                machine,
                                &id,
                                &format!(
                                    "Could not load the next page ({}).",
                                    outcome_reason(outcome)
                                ),
                            )?;
                            continue;
                        }
                    };
                    if page.hits().is_empty() {
                        if let Some(failure) = page.continuation_failure() {
                            provider_more = false;
                            notice(
                                machine,
                                &id,
                                &format!(
                                    "Could not load the next page ({}).",
                                    failure_name(failure)
                                ),
                            )?;
                            continue;
                        }
                        if repeated_destinations(page) {
                            provider_more = false;
                            notice(machine, &id, "The provider returned results already shown.")?;
                            continue;
                        }
                    }
                    history.push(capture(&response, result, page, machine)?);
                    provider_more = page.has_next_page();
                    latest = Some(response);
                }
                current = next_index;
            }
        }
        show_page(machine, &id, name, current, &history, provider_more)?;
    }
}

const fn outcome_reason(outcome: &ProviderOutcome) -> &str {
    match outcome {
        ProviderOutcome::Failed(failure) => failure_name(*failure),
        ProviderOutcome::NotStarted(reason) => unavailable_name(*reason),
        ProviderOutcome::Cancelled => "cancelled",
        _ => "provider unavailable",
    }
}

fn show_page(
    machine: bool,
    id: &Value,
    provider: &str,
    current: usize,
    history: &[HistoryPage],
    provider_more: bool,
) -> Result<()> {
    let page = history.get(current).context("Search page is unavailable")?;
    let number = current.saturating_add(1);
    let previous = current > 0;
    let next = history.get(number).is_some() || provider_more;
    if machine {
        return write_json(&json!({
            "id": id, "ok": true, "provider": provider, "page": number,
            "previous": previous, "next": next, "surface": page.surface,
            "results": page.search.hits(), "features": page.search.features(),
            "coverage": page.search.coverage(),
            "continuation_failure": page.search.continuation_failure().map(failure_name),
            "issues": page.search.issues(),
        }));
    }
    let Theme {
        heading,
        muted,
        label,
        value,
        warning,
        ..
    } = Theme::stdout();
    let mut output = io::stdout().lock();
    write!(
        output,
        "\r\n{heading}{provider}{heading:#}  {muted}·{muted:#}  Page {number}  {muted}·  {} results{muted:#}\r\n\r\n",
        page.search.hits().len()
    )?;
    if let Some(failure) = page.search.continuation_failure() {
        write!(
            output,
            "{warning}Page fill stopped · {}{warning:#}\r\n",
            failure_name(failure)
        )?;
    } else if repeated_destinations(&page.search) {
        write!(output, "{muted}Repeated destinations omitted{muted:#}\r\n")?;
    } else if let Some(reason) = &page.surface.coverage.reason {
        write!(output, "{muted}Partial coverage · {reason}{muted:#}\r\n")?;
    }
    let mut hits = page.search.hits().iter().enumerate();
    for entry in &page.terminal_entries {
        if entry.kind == "search_hit"
            && let Some((index, hit)) = hits.next()
        {
            let rank_prefix = format!("{}. ", hit.organic_rank());
            let text = entry
                .label
                .strip_prefix(&rank_prefix)
                .unwrap_or(&entry.label);
            write!(
                output,
                "  {heading}{}. {}{heading:#}\r\n",
                index.saturating_add(1),
                terminal_text(text)
            )?;
            if hit.is_provider_link() {
                write!(output, "      {muted}Provider link · {muted:#}")?;
            } else {
                write!(output, "      ")?;
            }
            write!(
                output,
                "{value}{}{value:#}\r\n",
                terminal_text(hit.url().as_str())
            )?;
            if let Some(snippet) = hit.snippet() {
                write!(
                    output,
                    "      {muted}{}{muted:#}\r\n",
                    terminal_text(snippet)
                )?;
            }
        } else {
            write!(
                output,
                "  {heading}{}{heading:#}\r\n",
                terminal_text(&entry.label)
            )?;
            for line in entry.preview.lines() {
                write!(output, "      {muted}{}{muted:#}\r\n", terminal_text(line))?;
            }
        }
        write!(output, "\r\n")?;
    }
    if next {
        write!(output, "{label}n{label:#} Next  ")?;
    } else {
        write!(output, "{muted}End of results{muted:#}  ")?;
    }
    if previous {
        write!(output, "{label}p{label:#} Previous  ")?;
    }
    write!(output, "{label}q{label:#} Quit\r\n")?;
    output.flush()?;
    Ok(())
}

fn repeated_destinations(page: &SearchPage) -> bool {
    page.issues().iter().any(|issue| {
        issue.placement_index.is_none() && issue.kind == SearchIssueKind::DuplicateDestination
    })
}

fn notice(machine: bool, id: &Value, message: &str) -> Result<()> {
    if machine {
        return write_json(&json!({"id": id, "ok": false, "error": message}));
    }
    let warning = Theme::stdout().warning;
    write!(io::stdout().lock(), "{warning}{message}{warning:#}\r\n")?;
    Ok(())
}

pub(super) fn write_json(value: &Value) -> Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, value)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

fn terminal_text(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_paging_accepts_keypresses_without_enter() {
        let press = |code| key_operation(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(matches!(press(KeyCode::Char('n')), Some(Operation::Next)));
        assert!(matches!(
            press(KeyCode::Char('p')),
            Some(Operation::Previous)
        ));
        assert!(matches!(press(KeyCode::Char('q')), Some(Operation::Quit)));
        assert!(press(KeyCode::Enter).is_none());
        assert!(matches!(
            key_operation(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Operation::Interrupt)
        ));
        assert!(key_operation(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT)).is_none());
    }
}
