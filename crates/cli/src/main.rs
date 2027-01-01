//! Entry point for the selfie command-line application.
//!
//! Parses arguments, loads configuration, and hands off to a command handler,
//! which renders the library's event stream to the terminal.

mod cli;
mod commands;
mod completers;
mod config;
mod deploy_advice;
mod display_manager;
mod entry_rows;
mod event_processor;
mod formatters;
mod git_style;
mod received;
mod sentence;
mod snippet;
mod source_paths;
mod status_style;
mod tables;
mod terminal_text;
mod typed_line;

use crate::terminal_text::DisplayPath;
use std::process;

use clap::CommandFactory;
use clap_complete::CompleteEnv;
use display_manager::{DisplayManager, Verbosity};
use selfie::{
    config::{ConfigFile, ConfigLoadError, YamlLoader, loader::ConfigLoader},
    fs::real::RealFileSystem,
};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{cli::ClapCli, commands::dispatch_command};

/// Install the tracing subscriber: DEBUG to stderr, never colored, when
/// `verbose`, and nothing otherwise.
fn init_tracing(verbose: bool) {
    if verbose {
        // stderr, so a verbose run's stdout holds only the command's answer.
        // The log is plain whatever stderr's colors: its writer escapes every
        // escape sequence, so one tracing styled would show as text.
        tracing_subscriber::util::SubscriberInitExt::init(display_manager::verbose_subscriber(
            display_manager::VerboseLog,
        ));
    } else {
        // Use a no-op subscriber to disable output while keeping trace calls
        let subscriber = tracing_subscriber::registry();
        tracing::subscriber::set_global_default(subscriber)
            .expect("Failed to set tracing subscriber");
    }
}

/// Where shutdown signals come from.
trait NextSignal {
    /// Wait for the next one. Dropping the future before it completes loses no
    /// signal.
    fn next(&mut self) -> impl Future<Output = ()> + Send;
}

/// SIGINT and SIGTERM, registered once and kept, so a signal that arrives
/// between two waits is still seen.
struct ShutdownSignals {
    interrupt: Option<Signal>,
    terminate: Option<Signal>,
}

impl ShutdownSignals {
    /// Install both handlers. One that cannot be installed, as can happen in a
    /// sandbox, is never waited on; the other still is.
    fn register() -> Self {
        Self {
            interrupt: signal(SignalKind::interrupt()).ok(),
            terminate: signal(SignalKind::terminate()).ok(),
        }
    }
}

impl NextSignal for ShutdownSignals {
    async fn next(&mut self) {
        async fn one(signal: Option<&mut Signal>) {
            match signal {
                // `recv` is cancel safe, which is what makes `next` so.
                Some(signal) => drop(signal.recv().await),
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = one(self.interrupt.as_mut()) => {}
            () = one(self.terminate.as_mut()) => {}
        }
    }
}

/// Return when the run should be force-quit.
///
/// The first signal cancels `token`, saying so on stderr. Once `token` is
/// canceled, by that signal or by Ctrl+C at a prompt, the next signal returns.
async fn until_force_quit(signals: &mut impl NextSignal, token: &CancellationToken) {
    tokio::select! {
        () = signals.next() => {
            eprintln!("\nCanceling... (signal again to force quit)");
            token.cancel();
        }
        // Ctrl+C typed at a prompt cancels the run with no signal, and the
        // next signal is then the second.
        () = token.cancelled() => {}
    }
    signals.next().await;
}

/// Have a panic give back a terminal a prompt holds raw.
///
/// Only where a panic aborts. Where it unwinds, the prompt's guard restores the
/// terminal, and a panic on another thread leaves the prompt asking.
fn release_the_terminal_on_panic() {
    if cfg!(panic = "abort") {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            // Reported while the terminal is still raw, so that a secret still
            // arriving is not echoed. A prompt's raw mode leaves output alone,
            // so the report's lines end as usual.
            report(panic);
            display_manager::release_terminal();
        }));
    }
}

/// Print `error`, with its causes, as the error a run that could not start
/// ends with: its first line marked, the rest beneath it.
fn report_startup_error(display: &DisplayManager, error: &anyhow::Error) {
    // A configuration file's error is composed from its parts, so its path is
    // escaped as a path whatever it holds. Only a bare one is: an error with a
    // context or a cause prints its whole chain below.
    if error.chain().count() == 1 {
        if let Some(load) = error.downcast_ref::<ConfigLoadError>() {
            display.print_error(crate::received::config_load_error(load));
            return;
        }
        if let Some(refused) = error.downcast_ref::<crate::config::NotAbsoluteSetting>() {
            display.print_error(refused.shown());
            return;
        }
    }
    let text = format!("{error:#}");
    let mut lines = text.lines();
    let message = lines.next().unwrap_or_default();
    display.print_error(crate::received::message(message));
    let rest: Vec<&str> = lines.collect();
    if !rest.is_empty() {
        display.print_error_context(crate::display_manager::content_lines(&rest.join("\n")));
    }
}

/// Parse arguments, load configuration, dispatch, and exit with the handler's
/// status code.
///
/// # Errors
///
/// None in practice. A configuration that cannot be found, read or parsed is
/// reported on stderr and exits with the failure code, a command's own failures
/// become exit codes, and clap handles a bad command line by printing usage and
/// exiting.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    human_panic::setup_panic!();
    release_the_terminal_on_panic();

    // Handle dynamic shell completion requests.
    // When COMPLETE=<shell> is set, generates completions and exits.
    CompleteEnv::with_factory(ClapCli::command).complete();

    let args = ClapCli::parse_args();

    // Ahead of the config load: the script depends on no setting, and a shell is
    // often set up before there is a config file. A failure here would also
    // leave the file the output is redirected to empty.
    if let cli::ClapCommands::Completion { shell } = &args.command {
        commands::completion::generate_completion(*shell);
        process::exit(event_processor::Exit::Clean.code());
    }

    let fs = RealFileSystem;

    // `config validate` reports the file, not a run built from it, so it must not
    // be stopped by what it exists to report: a missing setting, an empty one, or
    // a file that will not load at all. It never reaches `dispatch_command`.
    if let cli::ClapCommands::Config(cli::ConfigCommands {
        command: cli::ConfigSubcommands::Validate,
    }) = &args.command
    {
        let section = YamlLoader::new(&fs)
            .load_config()
            .ok()
            .map(|loaded| crate::config::cli_section(&loaded).section);
        let use_colors = !args.no_color && section.as_ref().is_none_or(|s| s.use_colors);
        let verbose = args.verbose || section.as_ref().is_some_and(|s| s.verbose);
        init_tracing(verbose);
        debug!("CLI arguments: {:?}", &args);
        let display = DisplayManager::new(use_colors).with_verbosity(Verbosity::from(verbose));
        process::exit(commands::config::handle_validate(&display, &fs).code());
    }

    // Logged once tracing is up, which waits for the config: `cli: verbose` in
    // the file turns it on as well as the flag does.
    let mut config_debug = None;

    // Load and process configuration
    let loaded = (|| -> anyhow::Result<(config::CliConfig, Vec<config::ConfigNotice>)> {
        // A missing file is not a failure when the flags carry what it would
        // have supplied. Every other load error still is. In particular, a
        // config file that exists but is a fifo, socket or device node must not
        // be treated as absent and silently replaced by the flags.
        let (selfie_config, mut notices, cli_load) = match YamlLoader::new(&fs).load_config() {
            Ok(loaded) => {
                let mut notices = crate::config::library_config_notices(loaded.ignored_keys());
                // From the text the library read, not a second read of the file.
                let cli_load = crate::config::cli_section(&loaded);
                let source = crate::config::SettingsSource::File {
                    path: loaded.path().to_path_buf(),
                };
                match args.resolve_config(&fs, loaded.config(), source) {
                    Ok(selfie_config) => (selfie_config, notices, cli_load),
                    // Reported before the refusal: a key the file misspells is
                    // ignored, and may be the very setting that is missing.
                    Err(refused) => {
                        notices.extend(cli_load.notices);
                        let display =
                            DisplayManager::new(!args.no_color && cli_load.section.use_colors);
                        crate::config::report_config_notices(&notices, &display);
                        return Err(refused);
                    }
                }
            }
            Err(ConfigLoadError::NotFound { searched }) => {
                config_debug = Some(format!(
                    "No configuration file in {}; building from flags",
                    DisplayPath::of(&searched)
                ));
                // No file, so no `cli:` section to read and nothing to report.
                (
                    args.resolve_config(
                        &fs,
                        &ConfigFile::default(),
                        crate::config::SettingsSource::NoFile { searched },
                    )?,
                    Vec::new(),
                    crate::config::CliSectionLoad::default(),
                )
            }
            Err(other) => return Err(other.into()),
        };

        // Both halves, rendered together below. The library reports top-level
        // keys and the CLI reports what is inside `cli:`; neither can see the
        // other's, which is why they are collected here rather than at either
        // source.
        notices.extend(cli_load.notices);

        Ok((
            args.build_cli_config(selfie_config, cli_load.section),
            notices,
        ))
    })();

    // A config that failed to load cannot say whether to be verbose or to use
    // colors, so the flags alone decide, and a verbose run still logs what it
    // knows before failing.
    init_tracing(
        loaded
            .as_ref()
            .map_or(args.verbose, |(config, _)| config.verbose()),
    );
    debug!("CLI arguments: {:?}", &args);
    if let Some(line) = config_debug {
        debug!("{line}");
    }
    let (config, notices) = match loaded {
        Ok(loaded) => loaded,
        // Printed through the display, as every other error is, so a path or a
        // value from the file is escaped. A config that did not load cannot say
        // whether to use colors, so the flag alone decides.
        Err(error) => {
            report_startup_error(&DisplayManager::new(!args.no_color), &error);
            process::exit(event_processor::Exit::Failed.code());
        }
    };
    debug!("Final config: {:?}", &config);

    let cancellation_token = CancellationToken::new();
    let display = DisplayManager::new(config.use_colors())
        .with_verbosity(Verbosity::from(config.verbose()))
        .with_global_options(config.selfie_config().global_options().clone())
        .with_cancellation(cancellation_token.clone());

    // After `display` exists, so the warnings honor `--no-color`, and before
    // dispatch, so they are not buried under a command's own output.
    crate::config::report_config_notices(&notices, &display);

    // One notice for the whole run, so every runner warns through it at most once.
    let config =
        config.with_shell_fallback_notice(commands::common::shell_fallback_notice(&display));

    // Set up graceful shutdown: first SIGINT/SIGTERM cancels in-flight operations,
    // second signal forces immediate exit.
    let mut signals = ShutdownSignals::register();
    let token_clone = cancellation_token.clone();
    tokio::spawn(async move {
        until_force_quit(&mut signals, &token_clone).await;
        // A prompt still open here is never dropped.
        display_manager::release_terminal();
        process::exit(event_processor::Exit::Canceled.code());
    });

    // Dispatch and execute the requested command
    let exit = dispatch_command(&args.command, &config, display, cancellation_token, &fs).await;

    process::exit(exit.code())
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;
    use tokio_test::{assert_pending, assert_ready, task};

    use super::*;

    // Signals sent by the test.
    struct Sent(mpsc::UnboundedReceiver<()>);

    impl NextSignal for Sent {
        async fn next(&mut self) {
            self.0.recv().await;
        }
    }

    fn signals() -> (mpsc::UnboundedSender<()>, Sent) {
        let (send, receive) = mpsc::unbounded_channel();
        (send, Sent(receive))
    }

    #[test]
    fn the_first_signal_cancels_and_the_second_force_quits() {
        let (send, mut sent) = signals();
        let token = CancellationToken::new();
        let mut waiting = task::spawn(until_force_quit(&mut sent, &token));

        assert_pending!(waiting.poll());
        send.send(()).unwrap();
        assert_pending!(waiting.poll());
        assert!(token.is_cancelled());
        send.send(()).unwrap();
        assert_ready!(waiting.poll());
    }

    // Ctrl+C typed at a prompt cancels the run, so the next signal is the second.
    #[test]
    fn after_a_prompt_cancels_the_run_one_signal_force_quits() {
        let (send, mut sent) = signals();
        let token = CancellationToken::new();
        let mut waiting = task::spawn(until_force_quit(&mut sent, &token));

        assert_pending!(waiting.poll());
        token.cancel();
        assert_pending!(waiting.poll());
        send.send(()).unwrap();
        assert_ready!(waiting.poll());
    }
}
