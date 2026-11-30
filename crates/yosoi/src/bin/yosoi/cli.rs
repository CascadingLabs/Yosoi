use std::process::ExitCode;
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    iter,
};

use clap::{ArgAction, CommandFactory, FromArgMatches, Parser, Subcommand, error::ErrorKind};
use clap_complete::Shell;

use crate::presentation::Theme;

use crate::{
    locate_command, map_command, policy_command, presentation, request_command, search_command,
    self_command, surface_command, syntax,
};

/// The top-level command line for Yosoi.
#[derive(Debug, Parser)]
#[command(
    name = "yosoi",
    version,
    propagate_version = true,
    disable_version_flag = true,
    about = "unified CLI for scraping, crawling, and browser automation",
    styles = presentation::styles()
)]
pub struct Cli {
    /// Print version information.
    #[arg(short = 'v', long = "version", short_alias = 'V', action = ArgAction::Version, global = true)]
    version: Option<bool>,
    /// Select a saved Policy profile for this operation.
    #[arg(long = "profile", global = true)]
    profile: Option<String>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Maintain the running CLI installation.
    #[command(name = "self")]
    Maintenance(self_command::SelfArgs),
    /// Inspect and validate JSON-authored Policy profiles.
    Policy(policy_command::PolicyArgs),
    /// Make a web request with the selected Policy.
    Request(request_command::RequestArgs),
    /// Discover scoped pages or passive subdomains.
    Map(map_command::MapArgs),
    /// Search selected providers for a query.
    Search(search_command::SearchCommandArgs),
    /// Locate values in a file or one typed Yosoi Document on stdin.
    Locate(locate_command::LocateArgs),
    /// Read web/image/video evidence and drive controllable browser surfaces through JSON.
    Surface(surface_command::SurfaceArgs),
    /// Generate a shell completion script from this command tree.
    Completions { shell: Shell },
}

/// Parse the command line and print Clap's standard help or diagnostics.
pub async fn run() -> ExitCode {
    let command = presentation::command(Cli::command());
    let args = match syntax::normalize_args(&command, env::args_os().skip(1)) {
        Ok(args) => args,
        Err(error) => return report_syntax_error(&error),
    };
    let args = iter::once(OsString::from("yosoi")).chain(args);
    let parsed = command
        .clone()
        .try_get_matches_from(args)
        .and_then(|matches| Cli::from_arg_matches(&matches));
    match parsed {
        Ok(cli) => match cli.command {
            Some(Commands::Maintenance(args)) => {
                if cli.profile.is_some() {
                    return report_app_error(&anyhow::anyhow!(
                        "--profile does not apply to self maintenance"
                    ));
                }
                match self_command::run(args).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => report_app_error(&error),
                }
            }
            Some(Commands::Policy(args)) => {
                if cli.profile.is_some() {
                    return report_app_error(&anyhow::anyhow!(
                        "--profile selects a Policy for an operation; use `yosoi policy validate NAME` to check a profile"
                    ));
                }
                match policy_command::run(args) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => report_app_error(&error),
                }
            }
            Some(Commands::Request(args)) => {
                match request_command::run(args, cli.profile.as_deref()).await {
                    Ok(code) => code,
                    Err(error) => report_app_error(&error),
                }
            }
            Some(Commands::Map(args)) => {
                match map_command::run(args, cli.profile.as_deref()).await {
                    Ok(code) => code,
                    Err(error) => report_app_error(&error),
                }
            }
            Some(Commands::Search(args)) => match args.command {
                Some(search_command::SearchCommand::Replay(args)) => {
                    match search_command::evidence::run(args).await {
                        Ok(code) => code,
                        Err(error) => report_app_error(&error),
                    }
                }
                None => {
                    match Box::pin(search_command::run(args.query, cli.profile.as_deref())).await {
                        Ok(code) => code,
                        Err(error) => search_command::report_error(&error),
                    }
                }
            },
            Some(Commands::Locate(args)) => {
                match locate_command::run(&args, cli.profile.as_deref()) {
                    Ok(code) => code,
                    Err(error) => report_app_error(&error),
                }
            }
            Some(Commands::Surface(args)) => {
                if cli.profile.is_some() {
                    return report_app_error(&anyhow::anyhow!(
                        "--profile does not apply to the experimental surface driver"
                    ));
                }
                match Box::pin(surface_command::run(args)).await {
                    Ok(code) => code,
                    Err(error) => report_app_error(&error),
                }
            }
            Some(Commands::Completions { shell }) => {
                if cli.profile.is_some() {
                    return report_app_error(&anyhow::anyhow!(
                        "--profile applies to Request, Map, and Locate, not completions"
                    ));
                }
                let mut generated = Vec::new();
                let mut completion_command = presentation::command(Cli::command());
                clap_complete::generate(shell, &mut completion_command, "yosoi", &mut generated);
                match io::stdout().lock().write_all(&generated) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => report_write_error(&error),
                }
            }
            None => {
                let mut command = command;
                match command.print_help() {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(error) => report_write_error(&error),
                }
            }
        },
        Err(error) => {
            let exit_code = match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::SUCCESS,
                _ => ExitCode::from(2),
            };
            match error.print() {
                Ok(()) => exit_code,
                Err(write_error) => report_write_error(&write_error),
            }
        }
    }
}

fn report_app_error(error: &anyhow::Error) -> ExitCode {
    let style = Theme::stderr().error;
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{style}yosoi: {error:#}{style:#}");
    ExitCode::FAILURE
}

fn report_syntax_error(error: &syntax::SyntaxError) -> ExitCode {
    let style = Theme::stderr().error;
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "{style}yosoi: invalid CLI syntax definition: {error}{style:#}"
    );
    ExitCode::FAILURE
}

fn report_write_error(error: &io::Error) -> ExitCode {
    let style = Theme::stderr().error;
    let mut stderr = io::stderr().lock();
    let _ = writeln!(
        stderr,
        "{style}yosoi: failed to write command output: {error}{style:#}"
    );
    ExitCode::FAILURE
}

#[cfg(test)]
#[allow(clippy::panic, clippy::panic_in_result_fn)]
mod tests {
    use std::{
        error::Error,
        ffi::OsString,
        iter,
        num::{NonZeroU16, NonZeroUsize},
    };

    use clap::{CommandFactory, Parser};

    use super::{
        Cli, Commands,
        search_command::{OutputFormat, ProviderChoice},
        syntax,
    };

    #[test]
    fn command_tree_passes_clap_debug_assertions() {
        Cli::command().debug_assert();
    }

    #[test]
    fn search_replay_parses_nested_case_folded_syntax() -> Result<(), Box<dyn Error>> {
        let command = Cli::command();
        let args = [
            "SeArCh",
            "RePlAy",
            "Capture.JSON",
            "--ARCHIVE-ROOT",
            "Archive",
        ]
        .into_iter()
        .map(OsString::from);
        let normalized = syntax::normalize_args(&command, args)?;
        let cli = Cli::try_parse_from(iter::once(OsString::from("yosoi")).chain(normalized))?;
        let Some(Commands::Search(args)) = cli.command else {
            return Err("parsed command was not Search".into());
        };
        let Some(super::search_command::SearchCommand::Replay(args)) = args.command else {
            return Err("parsed command was not Search replay".into());
        };
        assert_eq!(args.manifest.to_str(), Some("Capture.JSON"));
        assert_eq!(
            args.archive_root.as_deref().and_then(|path| path.to_str()),
            Some("Archive")
        );
        Ok(())
    }

    #[test]
    fn search_replay_rejects_missing_manifest_and_live_search_options() {
        for args in [
            vec!["yosoi", "search", "replay"],
            vec![
                "yosoi",
                "search",
                "--providers",
                "bing",
                "replay",
                "capture.json",
            ],
            vec![
                "yosoi",
                "search",
                "replay",
                "capture.json",
                "--providers",
                "bing",
            ],
            vec!["yosoi", "search-replay", "capture.json"],
            vec!["yosoi", "search"],
        ] {
            assert!(
                Cli::try_parse_from(args.clone()).is_err(),
                "accepted {args:?}"
            );
        }
    }

    #[test]
    fn search_can_query_a_subcommand_name_after_double_dash() -> Result<(), Box<dyn Error>> {
        let cli = Cli::try_parse_from(["yosoi", "search", "--", "REPLAY"])?;
        let Some(Commands::Search(args)) = cli.command else {
            return Err("parsed command was not Search".into());
        };
        assert!(args.command.is_none());
        assert_eq!(args.query.query.as_deref(), Some("REPLAY"));
        let normalized = syntax::normalize_args(
            &Cli::command(),
            ["search", "query", "REPLAY"]
                .into_iter()
                .map(OsString::from),
        )?;
        assert_eq!(
            normalized,
            ["search", "query", "REPLAY"].map(OsString::from)
        );
        Ok(())
    }

    #[test]
    fn search_help_lists_explicit_provider_and_limit_options() -> Result<(), Box<dyn Error>> {
        let mut command = Cli::command();
        let search = command
            .find_subcommand_mut("search")
            .ok_or("Search subcommand is missing")?;
        let help = search.render_help().to_string();
        for expected in [
            "QUERY",
            "--providers",
            "--interactive",
            "--page-stream",
            "--stats",
            "--per-provider-limit",
            "--max-in-flight",
            "--output",
        ] {
            assert!(help.contains(expected), "missing {expected} in Search help");
        }
        Ok(())
    }

    #[test]
    fn search_interactive_short_alias_uses_terminal_paging() -> Result<(), Box<dyn Error>> {
        let cli = Cli::try_parse_from(["yosoi", "search", "muffin man 4k", "-i"])?;
        let Some(Commands::Search(args)) = cli.command else {
            return Err("parsed command was not Search".into());
        };
        assert!(args.query.interactive);
        assert!(!args.query.page_stream);
        Ok(())
    }

    #[test]
    fn search_parses_repeated_providers_in_order_and_keeps_case_folded_syntax()
    -> Result<(), Box<dyn Error>> {
        let command = Cli::command();
        let args = [
            "SeArCh",
            "Rust Ownership",
            "--PrOvIdErS",
            "brave,duckduckgo",
            "--PER-PROVIDER-LIMIT",
            "8",
            "--MAX-IN-FLIGHT",
            "2",
            "--OUTPUT",
            "json",
            "-s",
        ]
        .into_iter()
        .map(OsString::from);
        let normalized = syntax::normalize_args(&command, args)?;
        let cli = Cli::try_parse_from(iter::once(OsString::from("yosoi")).chain(normalized))?;
        let Some(Commands::Search(args)) = cli.command else {
            return Err("parsed command was not Search".into());
        };
        let args = args.query;
        assert_eq!(args.query.as_deref(), Some("Rust Ownership"));
        assert_eq!(
            args.providers,
            [ProviderChoice::Brave, ProviderChoice::DuckDuckGo]
        );
        assert_eq!(args.per_provider_limit.map(NonZeroU16::get), Some(8));
        assert_eq!(args.max_in_flight.map(NonZeroUsize::get), Some(2));
        assert_eq!(args.output, OutputFormat::Json);
        assert!(args.reporting.enabled);
        Ok(())
    }

    #[test]
    fn search_provider_short_flag_and_stats_long_flag_parse_together() -> Result<(), Box<dyn Error>>
    {
        for provider_option in ["--providers", "--provider", "-p"] {
            let cli = Cli::try_parse_from([
                "yosoi",
                "search",
                "query",
                provider_option,
                "brave,bing",
                "--stats",
                "--profile",
                "daily",
            ])?;
            assert_eq!(cli.profile.as_deref(), Some("daily"));
            let Some(Commands::Search(args)) = cli.command else {
                return Err("parsed command was not Search".into());
            };
            let args = args.query;
            assert_eq!(
                args.providers,
                [ProviderChoice::Brave, ProviderChoice::Bing]
            );
            assert!(args.reporting.enabled);
        }
        Ok(())
    }

    #[test]
    fn search_provider_list_rejects_values_outside_the_enum() {
        assert!(
            Cli::try_parse_from([
                "yosoi",
                "search",
                "query",
                "--providers",
                "brave,unsupported-provider",
            ])
            .is_err()
        );
    }

    #[test]
    fn search_diagnostics_accepts_long_and_short_options_with_a_directory()
    -> Result<(), Box<dyn Error>> {
        for option in ["--diagnostics", "-d"] {
            let cli = Cli::try_parse_from(["yosoi", "search", "query", option, "Evidence", "-s"])?;
            let Some(Commands::Search(args)) = cli.command else {
                return Err("parsed command was not Search".into());
            };
            assert_eq!(
                args.query
                    .diagnostics
                    .as_deref()
                    .and_then(|path| path.to_str()),
                Some("Evidence")
            );
            assert!(args.query.reporting.enabled);
            assert!(Cli::try_parse_from(["yosoi", "search", "query", option]).is_err());
        }
        Ok(())
    }

    #[test]
    fn search_provider_list_accepts_google() -> Result<(), Box<dyn Error>> {
        let cli = Cli::try_parse_from(["yosoi", "search", "query", "--providers", "google"])?;
        let Some(Commands::Search(args)) = cli.command else {
            return Err("parsed command was not Search".into());
        };
        assert_eq!(args.query.providers, [ProviderChoice::Google]);
        Ok(())
    }

    #[test]
    fn search_flags_can_be_omitted_for_a_saved_policy_profile() -> Result<(), Box<dyn Error>> {
        let cli = Cli::try_parse_from(["yosoi", "search", "query"])?;
        let Some(Commands::Search(args)) = cli.command else {
            return Err("parsed command was not Search".into());
        };
        let args = args.query;
        assert_eq!(args.providers, Vec::<ProviderChoice>::new());
        assert_eq!(args.per_provider_limit, None);
        assert_eq!(args.max_in_flight, None);
        assert_eq!(args.diagnostics, None);
        assert_eq!(args.output, OutputFormat::Human);
        assert!(!args.reporting.enabled);
        Ok(())
    }
}
