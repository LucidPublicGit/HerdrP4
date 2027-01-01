use p4_herdr_sidecar::cli;
use std::process::ExitCode;

fn main() -> ExitCode {
    match cli::run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            eprintln!("px error: {err:#}");
            ExitCode::from(1)
        }
    }
}
