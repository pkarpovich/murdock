use std::process::ExitCode;

use anyhow::Context;
use murdock::config::{Config, Locations};
use murdock::models::Models;

const USAGE: &str = "usage: murdock --check-config";

fn main() -> anyhow::Result<ExitCode> {
    let mut arguments = Vec::new();
    for argument in std::env::args().skip(1) {
        arguments.push(argument);
    }
    if arguments != ["--check-config"] {
        eprintln!("{USAGE}");
        return Ok(ExitCode::from(2));
    }
    check_config()?;
    Ok(ExitCode::SUCCESS)
}

fn check_config() -> anyhow::Result<()> {
    let locations = Locations::from_env()?;
    let config = Config::load(&locations.config)?;
    let workers = config.workers_dir(&locations);
    Models::load(&workers, &config.defaults).context("loading the models")?;
    println!("{} is valid", locations.config.display());
    Ok(())
}
