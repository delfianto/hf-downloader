mod cli;
mod config;
mod error;
mod http;
mod plan;
mod providers;
mod transfer;
mod tui;

use clap::Parser;
use cli::Cli;
use error::Result;
use plan::{build_plan, select_files};
use providers::Discovery;
use tui::prompt_selection;

#[tokio::main]
async fn main() {
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("wdl: {error}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let config = config::load(cli.config.as_ref())?;
    config.validate()?;
    let jobs = cli.jobs.or(config.max_download_jobs).unwrap_or(4);
    let parts = cli.parts.or(config.max_parallel_parts_per_job).unwrap_or(8);
    let interactive = tui::can_prompt(&cli);
    let Discovery { http, repo, files } = providers::discover(&cli, &config, interactive).await?;
    let mut selected = select_files(files, &cli)?;
    if interactive && (cli.interactive || (cli.include.is_empty() && selected.len() > 1)) {
        match prompt_selection(&repo, selected)? {
            Some(chosen) if chosen.is_empty() => {
                println!("No files selected.");
                return Ok(());
            }
            Some(chosen) => {
                selected = chosen;
            }
            None => {
                return Ok(());
            }
        }
    }

    let plan = build_plan(&repo, selected, &cli)?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else if !cli.quiet {
        for item in &plan {
            println!("{} -> {}", item.remote, item.destination.display());
        }
    }
    if cli.dry_run {
        return Ok(());
    }
    transfer::download_all(http, plan, jobs, parts, cli.quiet).await
}
