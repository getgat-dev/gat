mod process_interrupts;

use clap::{CommandFactory, FromArgMatches};
use gat::cli::Cli;
use gat::error::Failure;
use gat::output::error as error_output;
use gat::{app, output, process_resources};
use gat_engine::Invocation;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut stdout = std::io::BufWriter::new(anstream::AutoStream::auto(std::io::stdout()));
    // Output flushes stderr after each line. Batch its formatting fragments
    // into the same write, including the status marker and column padding.
    let mut stderr = std::io::BufWriter::new(anstream::AutoStream::auto(std::io::stderr()));
    // Records are data: they bypass the ANSI-stripping presentation stream.
    let mut records = std::io::stdout();
    let mut output = output::Output::new(&mut stdout, &mut stderr).with_record_stream(&mut records);
    let code = report(&mut output);
    // `Output` flushed every completed rendering pass; bytes still buffered
    // belong to a failed write, which dropping the buffer would retry.
    drop(stdout.into_parts());
    drop(stderr.into_parts());
    code
}

fn report(output: &mut output::Output<'_>) -> ExitCode {
    refresh_output_layouts(output, false);
    let mut runtime = None;
    let code = match run(output, &mut runtime) {
        Ok(code) => ExitCode::from(code),
        Err(ProcessFailure::Usage(error)) => {
            let code = if error.use_stderr() { 2 } else { 0 };
            match output::usage::render(output, error) {
                Ok(()) => ExitCode::from(code),
                Err(failure) => report_output_failure(output, failure, code),
            }
        }
        Err(ProcessFailure::Command(failure)) => report_failure(output, &failure),
        Err(ProcessFailure::Output(error)) => report_output_failure(output, error, 0),
    };
    // Stop last, so a stalled task cannot delay the report.
    if let Some(runtime) = runtime {
        process_resources::shutdown(runtime);
    }
    code
}

// Terminal discovery stays at the process boundary; rendering uses injected layouts.
fn refresh_output_layouts(output: &mut output::Output<'_>, full_output: bool) {
    let layout = |size: Option<(terminal_size::Width, terminal_size::Height)>| {
        size.map_or_else(output::OutputLayout::default, |(width, _)| {
            output::OutputLayout::bounded(usize::from(width.0))
        })
        .with_full_output(full_output)
    };
    output.set_layouts(
        layout(terminal_size::terminal_size_of(std::io::stdout())),
        layout(terminal_size::terminal_size_of(std::io::stderr())),
    );
}

fn report_failure(output: &mut output::Output<'_>, failure: &Failure) -> ExitCode {
    // If stderr fails, retain the failure's exit code and stop. Never recurse
    // into diagnostic rendering or send a fallback diagnostic to stdout.
    let _ = error_output::render(output, failure.diagnostic());
    ExitCode::from(Failure::EXIT_CODE)
}

fn report_output_failure(
    output: &mut output::Output<'_>,
    error: output::WriteFailure,
    original_code: u8,
) -> ExitCode {
    if error.source.kind() == std::io::ErrorKind::BrokenPipe {
        return ExitCode::from(original_code);
    }
    match error.stream {
        output::Stream::Stdout => report_failure(output, &Failure::from(error)),
        output::Stream::Stderr => ExitCode::from(original_code.max(1)),
    }
}

enum ProcessFailure {
    Usage(clap::Error),
    Command(Failure),
    Output(output::WriteFailure),
}

impl From<Failure> for ProcessFailure {
    fn from(failure: Failure) -> Self {
        Self::Command(failure)
    }
}

// Broken pipes mean the consumer has finished reading. Preserve the command's
// exit status; every other output failure becomes a safe application failure.
fn output_result(result: Result<(), output::WriteFailure>) -> Result<(), ProcessFailure> {
    match result {
        Err(error) if error.source.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other.map_err(ProcessFailure::Output),
    }
}

/// Clap lays out help during parsing. Pin it to the destination so another
/// terminal or a shell's COLUMNS cannot change redirected output.
fn parse_cli(output: &output::Output<'_>) -> Result<Cli, clap::Error> {
    let stdout = output.prose_width(output::Stream::Stdout);
    let stderr = output.prose_width(output::Stream::Stderr);
    let parse = |width| {
        let mut command = output::usage::for_width(Cli::command(), width);
        let mut matches = command.try_get_matches_from_mut(std::env::args_os())?;
        Cli::from_arg_matches_mut(&mut matches).map_err(|error| error.format(&mut command))
    };
    match parse(stdout) {
        // Only implicit help for a missing command goes to stderr.
        Err(error)
            if stdout != stderr
                && error.kind()
                    == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand =>
        {
            parse(stderr)
        }
        result => result,
    }
}

/// Leaves the runtime it starts in `runtime` for the caller to shut down.
fn run(
    output: &mut output::Output<'_>,
    runtime: &mut Option<tokio::runtime::Runtime>,
) -> Result<u8, ProcessFailure> {
    let cli = parse_cli(output).map_err(ProcessFailure::Usage)?;
    let invocation = Invocation::capture_process().map_err(Failure::from)?;
    // opendal auto-registers enabled services (S3/Azblob/Fs/...) via a
    // ctor at load time; call this explicitly too so `Operator::from_uri`
    // works even in link configurations where ctors don't run.
    gat_engine::initialize_backends();

    // The process bootstrap owns one explicitly sized Rayon pool and Tokio
    // runtime for remote I/O, owned blocking work, and OS signal delivery.
    // Commands remain synchronous at the dispatch boundary.
    let started = process_resources::initialize(&cli.command)
        .map_err(|_| gat::error::map::runtime_bootstrap::runtime_start_failed())?;
    let _guard = runtime.insert(started).enter();

    let interrupts = process_interrupts::ProcessInterrupts::install(invocation.cancellation())
        .map_err(|_| gat::error::map::runtime_bootstrap::signal_start_failed())?;
    // Internal Git commands (hooks and the merge driver) stay silent about the
    // interruption itself, exactly as they suppress transient progress.
    let git_entrypoint = cli.command.is_git_entrypoint();
    let result = run_command(output, cli, &invocation, &interrupts);
    if let Some(code) = interrupts.exit_code() {
        // Command work has returned, including all owned cleanup. Preserve real
        // errors but never report a successful outcome after interruption.
        let details: &[_] = match &result {
            Err(ProcessFailure::Command(failure)) => {
                let diagnostic = failure.diagnostic();
                if diagnostic.code() == gat::error::ErrorCode::Interrupted {
                    diagnostic.detail_lines()
                } else {
                    let _ = error_output::render(output, diagnostic);
                    &[]
                }
            }
            _ => &[],
        };
        if !git_entrypoint {
            let _ = if result.is_ok() {
                output::render::interrupted_after_finishing(output)
            } else {
                output::render::interrupted(output, details)
            };
        }
        return Ok(code);
    }
    result
}

fn run_command(
    output: &mut output::Output<'_>,
    cli: Cli,
    invocation: &Invocation,
    interrupts: &process_interrupts::ProcessInterrupts,
) -> Result<u8, ProcessFailure> {
    let full_output = cli.full_output;
    output.set_full_output(full_output);
    let repo = invocation.discover().map_err(Failure::from)?;
    let context = app::Context::new(repo);

    // Internal Git commands stay silent, including repository recovery.
    // Decide terminal policy once; dispatch also enforces silence for callers
    // that supply their own reporter.
    let progress = output::progress::for_environment(output::progress::ProgressOptions {
        hook_mode: cli.command.is_git_entrypoint(),
        disabled: cli.no_progress,
    });

    let offers_integration_hint = app::offers_integration_hint(&cli.command);
    let result = app::run(cli, &context, progress.as_ref());
    // Clear any transient progress UI before emitting notices/rendering the
    // durable outcome or error, so final output never interleaves with (or
    // gets clobbered by) a spinner still mid-redraw.
    progress.finish_all();
    // A long operation may outlive a resize. Refresh after clearing progress so
    // notices, results, and command failures use the current per-stream widths.
    refresh_output_layouts(output, full_output);
    if interrupts.exit_code().is_some() {
        return result.map(|_| 0).map_err(ProcessFailure::Command);
    }
    // Notices recorded into `context.lifecycle` (by CLI dispatch, `gat
    // config` read/write, or actual consumption of a persisted config
    // value) are emitted unconditionally, before the command's durable
    // result/error is handled: a failing experimental command must still
    // tell the user it's experimental, not just a successful one.
    output_result(output::notices::emit(output, &context.lifecycle))?;
    let outcome = result?;
    let code = app::exit_code(&outcome);
    // The command itself may have created the lock. Only probe Git once the
    // report has reached its reader, before treating a closed pipe as success.
    let rendered = output::render::render(output, outcome).and_then(|()| {
        if code == 0 && offers_integration_hint && context.repo.git_integration_missing() {
            output::notices::integration_hint(output)?;
        }
        Ok(())
    });
    output_result(rendered)?;
    Ok(code)
}
