use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use murdock::auth::{Authenticator, Keys};
use murdock::config::{Config, Locations};
use murdock::files::Storages;
use murdock::http::{Api, router};
use murdock::models::Models;
use murdock::pipeline::Pipeline;
use murdock::queue::Queue;
use murdock::scheduler::{Scheduler, Signal};
use murdock::service::{Service, resources};
use murdock::store::{Db, Store};
use murdock::worker::{Limits, Workers};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: murdock [--check-config | install | uninstall]";

fn main() -> anyhow::Result<ExitCode> {
    let mut arguments = Vec::new();
    for argument in std::env::args().skip(1) {
        arguments.push(argument);
    }
    let mut names = Vec::new();
    for argument in &arguments {
        names.push(argument.as_str());
    }
    match names.as_slice() {
        [] => run()?,
        ["--check-config"] => {
            let (locations, ..) = load()?;
            println!("{} is valid", locations.config.display());
        }
        ["install"] => install()?,
        ["uninstall"] => service()?.uninstall()?,
        _ => {
            eprintln!("{USAGE}");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn install() -> anyhow::Result<()> {
    // Homebrew starts the program through a link, and launchd must get the path in the application.
    let program = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .context("finding the program")?;
    let resources = resources(&program)?;
    let locations = Locations::from_env()?;
    let config = Config::load(&locations.config)?;
    let bundled = resources.join("workers");
    let source = config.workers_dir.as_ref().unwrap_or(&bundled);
    Models::load(source, &config.defaults).context("loading the models")?;
    let service = service()?;
    service.uninstall()?;
    if config.workers_dir.is_none() {
        println!("installing the workers, the first time downloads several gigabytes");
        let status = Command::new(resources.join("install_workers.sh"))
            .args([&bundled, &config.workers_dir(&locations)])
            .status()
            .context("starting install_workers.sh")?;
        anyhow::ensure!(
            status.success(),
            "the workers were not installed, so murdock is stopped: {status}"
        );
    }
    service.install(&program)?;
    println!("murdock is started, its log is {}", service.log().display());
    Ok(())
}

fn service() -> anyhow::Result<Service> {
    Ok(Service {
        launchctl: PathBuf::from("/bin/launchctl"),
        home: std::env::home_dir().context("HOME is not set")?,
        user: rustix::process::getuid().as_raw(),
    })
}

fn load() -> anyhow::Result<(Locations, Config, Models)> {
    let locations = Locations::from_env()?;
    let config = Config::load(&locations.config)?;
    let workers = config.workers_dir(&locations);
    let models = Models::load(&workers, &config.defaults).context("loading the models")?;
    Ok((locations, config, models))
}

fn run() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let (locations, config, models) = load()?;
    let runtime = tokio::runtime::Runtime::new().context("starting the runtime")?;
    let result = runtime.block_on(serve(&locations, config, models));
    // A call to a storage that hangs must not hold up the exit.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn serve(locations: &Locations, config: Config, models: Models) -> anyhow::Result<()> {
    // The address is taken first: a second daemon must not touch the jobs of this one.
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("listening on {}", config.listen))?;
    let store = Store::new(Db::open(&locations.data.join("murdock.db"))?);
    let models = Arc::new(models);
    let signal = Signal::default();
    let keys = Keys::new(config.auth.jwks_url, locations.data.join("jwks.json"))?;
    let api = Arc::new(Api {
        store: store.clone(),
        signal: signal.clone(),
        models: Arc::clone(&models),
        storage: config.storage.clone(),
        auth: Authenticator::new(&config.auth.issuer, &config.auth.audience, keys),
    });
    let queue = Queue {
        settings: config.nats,
        store: store.clone(),
        signal: signal.clone(),
        models: Arc::clone(&models),
        storage: config.storage.clone(),
    };
    let scheduler = Scheduler {
        pipeline: Pipeline {
            store,
            workers: Workers::new(Limits::default()),
            models,
            storages: Storages::new(config.storage),
            work: locations.data.join("work"),
        },
        signal,
    };
    tracing::info!(address = %config.listen, "murdock started");
    let result = tokio::select! {
        result = scheduler.run() => result.context("the scheduler ended"),
        result = axum::serve(listener, router(Arc::clone(&api))) => result.context("serving HTTP"),
        never = api.auth.keys.refresh() => match never {},
        never = queue.run() => match never {},
        result = stop_request() => result,
    };
    scheduler.pipeline.workers.stop().await;
    tracing::info!("murdock stopped");
    result
}

async fn stop_request() -> anyhow::Result<()> {
    let mut terminate = signal(SignalKind::terminate()).context("waiting for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("waiting for SIGINT")?;
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    Ok(())
}
