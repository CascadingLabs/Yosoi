//! Provider-backed Search command execution and output.

mod docker_browser;
pub mod evidence;
mod interactive;
mod report;
#[cfg(test)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "Assertions report Search CLI test failures."
)]
mod tests;
mod view;

use std::{
    num::{NonZeroU16, NonZeroUsize},
    path::PathBuf,
};

use clap::{ArgAction, Args, Subcommand, ValueEnum};
use yosoi::policy::search::{Provider, Routing};

use std::{
    io::{self, IsTerminal as _, Write},
    num::NonZeroU32,
    process::ExitCode,
};

use anyhow::{Context as _, Result};
use thiserror::Error;
use tokio::signal;
use yosoi::{CancellationToken, Policy, policy::search::Search, prelude as ys};

use crate::{
    policy_store::PolicyStore,
    presentation::Theme,
    progress::Spinner,
    registry_args::RegistryArgs,
    stats::{RunTimer, StatsArgs},
};

use view::SearchEnvelope;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ProviderChoice {
    Google,
    Brave,
    Bing,
    #[value(name = "duckduckgo")]
    DuckDuckGo,
}

impl ProviderChoice {
    const fn into_provider(self) -> Provider {
        match self {
            Self::Google => Provider::Google,
            Self::Brave => Provider::Brave,
            Self::Bing => Provider::Bing,
            Self::DuckDuckGo => Provider::DuckDuckGo,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum RoutingChoice {
    Auto,
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum OutputFormat {
    Human,
    Json,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct SearchCommandArgs {
    #[command(flatten)]
    pub query: SearchArgs,
    #[command(subcommand)]
    pub command: Option<SearchCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SearchCommand {
    /// Replay saved Search parser decisions offline from an Archive manifest.
    Replay(evidence::ReplayArgs),
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Choose one eligible candidate (auto) or execute every listed provider (all).
    #[arg(long, value_enum)]
    pub routing: Option<RoutingChoice>,
    #[command(flatten)]
    pub registry: RegistryArgs,
    /// Text to search for.
    #[arg(required = true)]
    pub query: Option<String>,
    /// Optionally save bounded query/page evidence for offline replay.
    #[arg(short = 'd', long, value_name = "DIR")]
    pub diagnostics: Option<PathBuf>,
    /// Ordered Auto candidates, or execution slots with --routing all.
    #[arg(short = 'p', long = "providers", visible_alias = "provider", value_enum, value_delimiter = ',', action = ArgAction::Append)]
    pub providers: Vec<ProviderChoice>,
    #[command(flatten)]
    pub reporting: StatsArgs,
    /// Override the Search Policy's maximum retained results from each provider.
    #[arg(long)]
    pub per_provider_limit: Option<NonZeroU16>,
    /// Override the Search Policy's provider concurrency bound.
    #[arg(long)]
    pub max_in_flight: Option<NonZeroUsize>,
    /// Browse ranked results with Surface paging in a terminal.
    #[arg(short = 'i', long, conflicts_with_all = ["diagnostics", "output", "page_stream"])]
    pub interactive: bool,
    /// Keep Brave in Docker and show a viewer for manual verification when needed.
    #[arg(long, requires = "interactive")]
    pub verify_in_browser: bool,
    /// Browse the same Surface through JSON Lines commands on standard input.
    #[arg(long, conflicts_with_all = ["diagnostics", "output"])]
    pub page_stream: bool,
    /// Output format.
    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    pub output: OutputFormat,
}

#[derive(Debug, Error)]
pub enum SearchCommandError {
    #[error("{0:#}")]
    Setup(#[source] anyhow::Error),
    #[error("{0:#}")]
    Output(#[source] anyhow::Error),
}

pub async fn run(args: SearchArgs, profile: Option<&str>) -> Result<ExitCode, SearchCommandError> {
    if args.interactive && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(SearchCommandError::Setup(anyhow::anyhow!(
            "--interactive requires a terminal for input and output"
        )));
    }
    let timer = RunTimer::start();
    if args.verify_in_browser && args.providers.as_slice() != [ProviderChoice::Brave] {
        return Err(SearchCommandError::Setup(anyhow::anyhow!(
            "--verify-in-browser requires --providers brave"
        )));
    }
    let (policy, profile_name) = if args.verify_in_browser && docker_browser::in_container() {
        docker_browser::policy()
    } else {
        policy_for_search(&args, profile)
    }
    .map_err(SearchCommandError::Setup)?;
    if args.verify_in_browser && !docker_browser::in_container() {
        return docker_browser::run(&args, &policy, profile_name.as_deref())
            .await
            .map_err(SearchCommandError::Setup);
    }
    let query = args
        .query
        .context("Search query is required")
        .map_err(SearchCommandError::Setup)?;
    let request = ys::search::new(query)
        .context("invalid Search query")
        .map_err(SearchCommandError::Setup)?
        .bind(&policy);

    let request = if args.diagnostics.is_some() {
        request.with_diagnostic_capture()
    } else {
        request
    };
    let request = match args.registry.open().map_err(SearchCommandError::Setup)? {
        Some(registry) => request.with_registry(&registry),
        None => request,
    };
    let cancellation = CancellationToken::new();
    let send = async {
        if args.verify_in_browser {
            request.send_with_brave_verification(&cancellation).await
        } else {
            request.send_filled(&cancellation).await
        }
    };
    tokio::pin!(send);
    let mut spinner = Spinner::new(
        "Searching…",
        !args.page_stream && matches!(args.output, OutputFormat::Human),
    );
    let mut signal_result = None;
    let response = loop {
        tokio::select! {
            result = &mut send => break result,
            signal = signal::ctrl_c(), if signal_result.is_none() => {
                cancellation.cancel();
                signal_result = Some(signal);
            }
            () = spinner.tick() => {}
        }
    };
    drop(spinner);
    let mut interrupted = signal_result.is_some();
    if let Some(result) = signal_result {
        result
            .context("could not listen for Ctrl-C")
            .map_err(SearchCommandError::Setup)?;
    }
    let mut response = response
        .context("Search setup failed")
        .map_err(SearchCommandError::Setup)?;
    if args.verify_in_browser && !interrupted && interactive::brave_verification_pending(&response)
    {
        let verified = interactive::wait_for_brave_verification(&request, &mut response).await;
        if verified.is_err() {
            let _ = response.close_continuation().await;
        }
        interrupted = verified.map_err(SearchCommandError::Output)?;
    }
    let envelope = SearchEnvelope::from_response(&response, profile_name.as_deref());

    if (args.interactive || args.page_stream)
        && !interrupted
        && let Some(provider) = interactive::selected_result(&response)
        && let ys::search::ProviderOutcome::Results(page) = provider.outcome()
    {
        let browsed = async {
            if args.reporting.enabled {
                report::report_stats(&envelope, &timer).context("could not write Search stats")?;
            }
            Box::pin(interactive::browse(
                &request,
                &response,
                provider,
                page,
                args.page_stream,
                args.verify_in_browser,
            ))
            .await
        }
        .await;
        let closed = response.close_continuation().await;
        let interrupted = browsed.map_err(SearchCommandError::Output)?;
        closed
            .context("could not close Search browser")
            .map_err(SearchCommandError::Output)?;
        return Ok(report::exit_code_for_search(&envelope, interrupted));
    }
    response
        .close_continuation()
        .await
        .context("could not close Search browser")
        .map_err(SearchCommandError::Output)?;
    if args.page_stream {
        interactive::write_json(&serde_json::json!({"id": null, "ok": false, "search": envelope}))
            .map_err(SearchCommandError::Output)?;
        return Ok(report::exit_code_for_search(&envelope, interrupted));
    }
    let rendered: anyhow::Result<()> = match args.output {
        OutputFormat::Human => {
            report::render_human(&mut io::stdout().lock(), &envelope, Theme::stdout())
                .map_err(Into::into)
        }
        OutputFormat::Json => report::render_json(&mut io::stdout().lock(), &envelope),
    };
    rendered.map_err(SearchCommandError::Output)?;
    report::report_diagnostics(&response, interrupted).map_err(|error| {
        SearchCommandError::Output(
            anyhow::Error::new(error).context("could not write Search diagnostics"),
        )
    })?;
    if args.reporting.enabled {
        report::report_stats(&envelope, &timer)
            .context("could not write Search stats")
            .map_err(SearchCommandError::Output)?;
    }

    if let Some(root) = &args.diagnostics {
        let manifest = evidence::save(root, &response, &envelope)
            .await
            .context("Search results were written, but diagnostic capture failed")
            .map_err(SearchCommandError::Output)?;
        writeln!(
            io::stderr().lock(),
            "Search evidence: {}",
            manifest.display()
        )
        .context("could not report Search evidence path")
        .map_err(SearchCommandError::Output)?;
    }

    let code = report::exit_code_for_search(&envelope, interrupted);
    drop(envelope);
    drop(response);
    Ok(code)
}

pub fn report_error(error: &SearchCommandError) -> ExitCode {
    let code = match error {
        SearchCommandError::Setup(_) => 2,
        SearchCommandError::Output(_) => 1,
    };
    let style = Theme::stderr().error;
    let _ = writeln!(io::stderr().lock(), "{style}yosoi search: {error}{style:#}");
    ExitCode::from(code)
}

fn policy_for_search(args: &SearchArgs, profile: Option<&str>) -> Result<(Policy, Option<String>)> {
    let store = PolicyStore::load().context("could not load the Policy profile store")?;
    let selected = profile.or_else(|| store.active_profile());
    let mut policy = match selected {
        Some(name) => store.resolve_profile(name)?,
        None => store.current()?,
    };
    policy.search = search_for_cli(&policy.search, args)?;
    policy.validate().context("Search Policy is invalid")?;
    Ok((policy, selected.map(str::to_owned)))
}

fn search_for_cli(base: &Search, args: &SearchArgs) -> Result<Search> {
    let mut search = base.clone();
    if let Some(routing) = args.routing {
        search.routing = match routing {
            RoutingChoice::Auto => Routing::Auto,
            RoutingChoice::All => Routing::All,
        };
    }
    if !args.providers.is_empty() {
        let providers = args
            .providers
            .iter()
            .copied()
            .map(ProviderChoice::into_provider)
            .collect::<Vec<_>>();
        let selected = Search::new(providers).context("invalid CLI Search provider selection")?;
        search.providers = selected
            .providers()
            .iter()
            .map(|requested| {
                base.providers()
                    .iter()
                    .find(|existing| existing.provider == requested.provider)
                    .cloned()
                    .unwrap_or_else(|| requested.clone())
            })
            .collect();
    }
    if search.providers().is_empty() {
        anyhow::bail!("select Search providers with --providers or in the selected Policy profile");
    }

    if (args.interactive || args.page_stream) && search.routing != Routing::Auto {
        anyhow::bail!("Surface paging requires Auto routing");
    }
    let per_provider_limit = args.per_provider_limit.unwrap_or_else(|| {
        if base == &Search::default() {
            NonZeroU16::MIN.saturating_add(9)
        } else {
            base.max_results_per_provider()
        }
    });
    let provider_count = u32::try_from(if search.routing == Routing::Auto {
        1
    } else {
        search.providers().len()
    })
    .context("too many Search providers")?;
    let required_total = u32::from(per_provider_limit.get())
        .checked_mul(provider_count)
        .ok_or_else(|| anyhow::anyhow!("Search result limits exceed the supported range"))?;
    let total_result_limit = NonZeroU32::new(search.max_total_results().get().max(required_total))
        .ok_or_else(|| anyhow::anyhow!("Search total result limit must be positive"))?;
    search = search
        .with_result_limits(per_provider_limit, total_result_limit)
        .context("invalid Search result limits")?;
    if let Some(max_in_flight) = args.max_in_flight {
        search = search
            .with_max_in_flight(max_in_flight)
            .context("invalid Search concurrency limit")?;
    }
    Ok(search)
}
