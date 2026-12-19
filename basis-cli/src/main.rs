//! The `basis` binary drives the SDK, durable tasks and protocol adapters.
//!
//! The route depends on the caller and spawn flags (ADR-0020).
//!
//! ```text
//! basis "<prompt>"            -> shorthand: exactly `basis spawn "<prompt>"`
//! basis spawn "<prompt>"      -> at a shell, drive a durable task to completion
//! basis spawn --resumable "…" -> return a handle without driving
//! basis spawn --json "…"      -> at a shell, stream a direct run
//! basis send <ID> "<message>" -> enqueue a later turn for a running task
//! basis ask <ID> "<question>"  -> enqueue a turn and await its reply
//! basis wait <ID>              -> observe a repeatable terminal result
//! basis wait <ID> --message <MID>
//!                              -> retry one correlated message reply
//! basis cancel <ID>            -> request downward cancellation
//! basis watch <ID>             -> follow progress without owning completion
//! basis inbox [ID]             -> inspect accepted messages
//! basis list                   -> this workspace's tasks, newest first
//! basis serve --acp           -> ACP server on stdio, for an editor to spawn
//! basis serve --bridge        -> the same ACP server on a websocket, for a browser
//! basis serve --a2a <ADDR>    -> serve the agent over A2A
//! basis fingerprint           -> the workspace's hash, for a caller's own loop
//! ```
//!
//! A positional argument that is not a subcommand is a prompt,
//! so the human path carries no ceremony and the editor path is untouched. `--`
//! escapes a prompt that collides with a subcommand name: `basis -- run`.
//!
//! # Where the parts are
//!
//! What is left in this file is dispatch. Everything else is split by the
//! question it answers:
//!
//! - [`shorthand`] rewrites the command line before clap sees it, which is the
//!   only place the shorthand grammar is not simply declared.
//! - [`cli`] declares the rest of it: every type clap parses into.
//! - [`local`] owns the durable lifecycle adapter; [`serve`] owns ACP and its
//!   websocket bridge; [`fingerprint`] owns workspace hashing.
//! - [`exit`] is the table below, and the one function that reads it.
//!
//! The error handling here is the seam between two conventions: a command that
//! returns `Result` says what went wrong and lets this function print it with
//! basis's prefix and exit [`EXIT_FAILED`], while the two
//! servers report and choose their own code, because "the port was taken" is
//! not the same kind of failure as "the run did not finish".
//!
//! # Exit codes
//!
//! These are contract (ADR-0015): a script branches on them without parsing
//! anything. `--json` remains the structured detail.
//!
//! | Code | Meaning |
//! |---|---|
//! | [`EXIT_OK`](exit::EXIT_OK) | the run finished |
//! | [`EXIT_FAILED`] | the run failed, or basis could not start it |
//! | [`EXIT_USAGE`] | the invocation was wrong |
//! | [`EXIT_BOUNDED`](exit::EXIT_BOUNDED) | a bound tripped: `--deadline`, `--tool-budget`, or `--token-budget` |
//!
//! `--token-budget` is the one that can land on a run which *answered*: it ends
//! the run gracefully at a round boundary, so the prose is real and reaches
//! stdout, and the code is what says the allowance rather than the model
//! decided there would be no more of it.

mod approver;
mod bridge;
mod cli;
mod duration_arg;
mod exit;
mod fingerprint;
mod local;
mod route;
mod run;
mod serve;
mod shorthand;
mod templates;

use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use crate::{
    cli::{Cli, Command, RunArgs, ServeArgs},
    exit::{EXIT_FAILED, EXIT_USAGE},
    fingerprint::execute_fingerprint,
    local::ClientError,
    route::{Route, route},
    run::execute_run,
    serve::{serve_a2a, serve_acp, serve_bridge},
    shorthand::normalize,
};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse_from(normalize(std::env::args_os())) {
        Ok(cli) => cli,
        Err(error) => {
            let code = error.exit_code();
            eprint!("{error}");
            if code == i32::from(EXIT_USAGE) {
                eprintln!(
                    "next: use `basis spawn <PROMPT>` for work or `basis serve --acp` for ACP"
                );
            }
            return ExitCode::from(code as u8);
        }
    };

    match cli.command {
        Some(Command::Spawn(args)) => {
            // A `/name` prompt is resolved once, before the route is chosen:
            // every route takes a prompt, and the rendered text is what the
            // task records, so what `watch` and `list` show is what was asked.
            let structured = args.json;
            match templates::expand(args) {
                Ok(args) => spawn_command(args).await,
                Err(error) => error.render(structured, "basis spawn <PROMPT>"),
            }
        }
        Some(Command::Send(args)) => {
            let structured = args.json;
            lifecycle_result(
                local::send(args).await,
                "basis send <ID> <MESSAGE>",
                structured,
            )
        }
        Some(Command::Ask(args)) => {
            let structured = args.json;
            lifecycle_result(
                local::ask(args).await,
                "basis ask <ID> <MESSAGE>",
                structured,
            )
        }
        Some(Command::Wait(args)) => {
            let structured = args.json;
            lifecycle_result(local::wait(args).await, "basis wait <ID>", structured)
        }
        Some(Command::Cancel(args)) => {
            let structured = args.json;
            lifecycle_result(local::cancel(args).await, "basis cancel <ID>", structured)
        }
        Some(Command::Watch(args)) => {
            let structured = args.json;
            lifecycle_result(local::watch(args).await, "basis watch <ID>", structured)
        }
        Some(Command::Inbox(args)) => {
            let structured = args.json;
            lifecycle_result(local::inbox(args).await, "basis inbox <ID>", structured)
        }
        Some(Command::List(args)) => {
            let structured = args.json;
            lifecycle_result(local::list(args), "basis list", structured)
        }
        Some(Command::Fingerprint(args)) => match execute_fingerprint(args) {
            Ok(code) => code,
            Err(message) => {
                eprintln!("basis: {message}");
                eprintln!(
                    "next: retry with `basis fingerprint -C <DIR>` after checking the workspace path"
                );
                ExitCode::from(EXIT_FAILED)
            }
        },
        Some(Command::Serve(args)) if !args.bridge && args.has_bridge_options() => {
            let mode = if args.acp { "--acp" } else { "--a2a" };
            eprintln!("basis: bridge options cannot be used with `basis serve {mode}`");
            eprintln!("next: remove the bridge flags or use `basis serve --bridge`");
            ExitCode::from(EXIT_USAGE)
        }
        Some(Command::Serve(args)) if args.a2a.is_none() && args.has_a2a_options() => {
            eprintln!("basis: A2A options need `basis serve --a2a <ADDR>`");
            eprintln!("next: add --a2a <ADDR>, or remove the A2A flags");
            ExitCode::from(EXIT_USAGE)
        }
        Some(Command::Serve(args)) if args.acp => serve_acp(args.acp_args).await,
        Some(Command::Serve(ServeArgs {
            a2a: Some(bind),
            acp_args,
            a2a_args,
            ..
        })) => serve_a2a(acp_args, *a2a_args, bind).await,
        Some(Command::Serve(args)) => serve_bridge(args.acp_args, args.bridge_args).await,
        None => usage(),
    }
}

/// One prompt, down whichever of ADR-0020's three routes the environment and
/// the flags select.
async fn spawn_command(args: RunArgs) -> ExitCode {
    match route(&args, local::has_current_task()) {
        // A continued conversation lives in the workspace-keyed store beside
        // the checkpoint that names it; the attended route mints neither and
        // would silently run the prompt as if it opened the dialogue. Say so
        // rather than answering a question nobody asked.
        Route::Attended if args.continues_a_conversation() => {
            eprintln!(
                "basis: `--continue` and `--session` need a durable task, and the attended `--json` run mints none"
            );
            eprintln!("next: use `basis spawn --json --await --continue <PROMPT>`");
            ExitCode::from(EXIT_USAGE)
        }
        Route::Attended => match execute_run(args).await {
            Ok(code) => code,
            Err(message) => {
                eprintln!("basis: {message}");
                eprintln!("next: retry with `basis spawn <PROMPT>` or use `basis --help`");
                ExitCode::from(EXIT_FAILED)
            }
        },
        route => {
            let structured = args.json;
            match local::spawn(args, route == Route::Attach).await {
                Ok(code) => code,
                Err(error) => error.render(structured, "basis spawn <PROMPT>"),
            }
        }
    }
}

fn lifecycle_result(
    result: Result<ExitCode, ClientError>,
    command: &str,
    structured: bool,
) -> ExitCode {
    match result {
        Ok(code) => code,
        Err(error) => error.render(structured, command),
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "basis: a prompt or command is required; try `basis serve --acp` or `basis spawn <PROMPT>`"
    );
    eprintln!("{}", Cli::command().render_usage());
    eprintln!(
        "next: use `basis spawn <PROMPT>` for work, `basis fingerprint` for the workspace hash, or `basis serve --acp` for ACP"
    );
    ExitCode::from(EXIT_USAGE)
}
