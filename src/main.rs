mod cli;

use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match cli::run().await {
        Ok((output, success)) => {
            if !output.is_empty() {
                println!("{output}");
            }
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("forest: {error:#}");
            ExitCode::FAILURE
        }
    }
}
