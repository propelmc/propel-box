//! The `propel-box` binary: installs the SIGINT/SIGTERM handlers (`signals.rs`), runs
//! [`propel_box::run`] on the real machine and exits with its code.

use std::process::ExitCode;

fn main() -> ExitCode {
    propel_box::signals::install();
    let ctx = propel_box::ctx::Ctx::real(&propel_box::signals::SIGNAL);
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    ExitCode::from(propel_box::run(args, &ctx))
}
