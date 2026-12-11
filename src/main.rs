mod logging;
// Nothing calls these yet; the first screen and sync steps will.
#[allow(dead_code)]
mod secrets;
#[allow(dead_code)]
mod store;

use std::process::ExitCode;

const HELP: &str = "\
terminal-gmail - Gmail in your terminal

Usage: terminal-gmail [OPTION]

Options:
  -V, --version  Print the version
  -h, --help     Print this help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => run(),
        ["-V" | "--version"] => {
            println!("terminal-gmail {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        ["-h" | "--help"] => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Unknown option.\n\n{HELP}");
            ExitCode::from(2)
        }
    }
}

fn run() -> ExitCode {
    // A broken log must not stop the app from starting.
    match logging::default_dir() {
        Some(dir) => {
            if let Err(error) = logging::init(&dir) {
                eprintln!("Warning: no log file: {error}");
            }
        }
        None => eprintln!("Warning: no log file: no home folder found"),
    }
    log::info!("started, version {}", env!("CARGO_PKG_VERSION"));
    println!("terminal-gmail has no screen yet.");
    ExitCode::SUCCESS
}
