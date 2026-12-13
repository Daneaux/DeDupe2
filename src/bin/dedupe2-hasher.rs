//! `dedupe2-hasher <share-root> [--init] [--shallow-only] [--threads N]`:
//! hash a share on the NAS for DeDupe2 on the Mac. See
//! [`dedupe2::hasher`] and the README's "Synology" section.

use std::io::Write;
use std::process::ExitCode;

use dedupe2::hasher::{parse_args, run, USAGE};

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "dedupe2=warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let opts = match parse_args(std::env::args().skip(1)) {
        Ok(opts) => opts,
        Err(e) if e.is_empty() => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("dedupe2-hasher: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let log = |line: &str| {
        let _ = writeln!(std::io::stderr(), "dedupe2-hasher: {line}");
    };
    match run(&opts, &log) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("dedupe2-hasher: {e}");
            ExitCode::FAILURE
        }
    }
}
