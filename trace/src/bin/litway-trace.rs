//! trace 后处理工具。
//!
//! ```text
//! litway-trace enrich in.pftrace out.pftrace
//! ```

use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next(), args.next()) {
        (Some("enrich"), Some(input), Some(output)) => {
            match litway_trace::enrich_file(&input, &output) {
                Ok(()) => {
                    eprintln!("enriched: {input} -> {output}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("enrich failed: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("usage: litway-trace enrich <input.pftrace> <output.pftrace>");
            ExitCode::FAILURE
        }
    }
}
