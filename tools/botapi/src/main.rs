//! Keeps vaegram's Bot API layer in step with the Bot API.
//!
//! usage, from the repository root:
//!   cargo run --manifest-path tools/botapi/Cargo.toml -- gen
//!   cargo run --manifest-path tools/botapi/Cargo.toml -- scrape [saved.html]

mod generate;
mod scrape;

use std::fmt::Display;
use std::process;

const USAGE: &str = "usage: botapi gen | botapi scrape [saved.html]";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("gen") => generate::run(),
        Some("scrape") => scrape::run(args.get(1).map(String::as_str)),
        _ => {
            eprintln!("{USAGE}");
            process::exit(2);
        }
    }
}

/// Prints `msg` after the name of the subcommand that failed and exits with status 1.
fn fail(command: &str, msg: impl Display) -> ! {
    eprintln!("botapi {command}: {msg}");
    process::exit(1)
}
