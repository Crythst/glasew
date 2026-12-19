mod catalog;
mod classpath;
mod cli;
mod engine;
mod eval;
mod gradle_bridge;
mod javac_daemon;
mod jdk;
mod loader;
mod loom;
mod maven;
mod migrate;
mod model;
mod script;
mod tasks;
mod util;

use anyhow::Result;
use cli::ParseOutcome;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match cli::parse_args(args) {
        Ok(outcome) => outcome,
        Err(err) => {
            crate::errln!("{} {:#}", util::color_stderr("1;31", "error:"), err);
            std::process::exit(2);
        }
    };
    let mut opts = match outcome {
        ParseOutcome::PrintHelp => {
            cli::print_help();
            return;
        }
        ParseOutcome::PrintVersion => {
            cli::print_version();
            return;
        }
        ParseOutcome::Run(opts) => opts,
    };

    util::set_log_level(
        opts.quiet || opts.system_props.contains_key("org.gradle.quiet"),
        opts.info,
    );
    let started = Instant::now();

    let wants_migrate = opts
        .tasks
        .iter()
        .any(|task| task == "migrate" || task == "migrate-gradle");
    if wants_migrate {
        if let Err(err) = migrate::run(&opts) {
            crate::errln!("{} {:#}", util::color_stderr("1;31", "error:"), err);
            std::process::exit(1);
        }
        opts.tasks
            .retain(|task| task != "migrate" && task != "migrate-gradle");
        if opts.tasks.is_empty() {
            return;
        }
    }

    let build = match loader::Build::load(&opts.project_dir, &opts.cli_props, &opts.system_props) {
        Ok(build) => build,
        Err(err) => {
            print_build_failed(&err, &opts, started);
            std::process::exit(1);
        }
    };

    match engine::run(&build, &opts) {
        Ok(summary) => {
            if !opts.quiet {
                crate::outln!();
                crate::outln!(
                    "{}",
                    util::color_stdout(
                        "1;32",
                        format!(
                            "BUILD SUCCESSFUL in {}",
                            util::format_duration(started.elapsed())
                        )
                    )
                );
                if summary.actionable > 0 {
                    let mut parts = vec![format!("{} executed", summary.executed)];
                    if summary.up_to_date > 0 {
                        parts.push(format!("{} up-to-date", summary.up_to_date));
                    }
                    if summary.no_source > 0 {
                        parts.push(format!("{} no-source", summary.no_source));
                    }
                    if summary.skipped > 0 {
                        parts.push(format!("{} skipped", summary.skipped));
                    }
                    crate::outln!(
                        "{}",
                        util::color_stdout(
                            "2",
                            format!(
                                "{} actionable tasks: {}",
                                summary.actionable,
                                parts.join(", ")
                            )
                        )
                    );
                }
            }
        }
        Err(err) => {
            print_build_failed(&err, &opts, started);
            std::process::exit(1);
        }
    }
}

fn print_build_failed(err: &anyhow::Error, opts: &cli::Options, started: Instant) {
    if !opts.quiet {
        crate::outln!();
        crate::outln!(
            "{}",
            util::color_stdout(
                "1;31",
                format!(
                    "BUILD FAILED in {}",
                    util::format_duration(started.elapsed())
                )
            )
        );
    }
    crate::errln!();
    crate::errln!("{}", util::color_stderr("1;31", "* What went wrong:"));
    let details = if opts.stacktrace {
        format!("{:?}", err)
    } else {
        format!("{:#}", err)
    };
    crate::errln!("{}", util::color_stderr("31", details));
    crate::errln!();
}

#[allow(dead_code)]
fn _unused_result(_: Result<()>) {}
