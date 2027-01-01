mod consumer;
mod publisher;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_nats::connection::State;
use async_nats::{Client, ConnectOptions, jetstream};

use crate::config::Nats;
use crate::models::Models;
use crate::scheduler::Signal;
use crate::store::Store;

const PAUSE: Duration = Duration::from_secs(5);

/// Takes requests from NATS and sends the events of the jobs to it. Everything else works
/// without NATS.
pub struct Queue {
    pub settings: Nats,
    pub store: Store,
    pub signal: Signal,
    pub models: Arc<Models>,
    pub storage: BTreeMap<String, PathBuf>,
}

impl Queue {
    pub async fn run(&self) -> Infallible {
        let client = loop {
            let options = ConnectOptions::new()
                .name("murdock")
                .retry_on_initial_connect()
                .max_reconnects(None)
                .event_callback(async |event| tracing::info!(%event, "NATS"));
            match options.connect(&self.settings.url).await {
                Ok(client) => break client,
                Err(error) => tracing::error!(%error, "the address of NATS cannot be used"),
            }
            tokio::time::sleep(PAUSE).await;
        };
        let context = jetstream::new(client.clone());
        let connection = Connection { client, context };
        tokio::select! {
            never = self.consume(&connection) => never,
            never = self.publish(&connection) => never,
        }
    }
}

struct Connection {
    client: Client,
    context: jetstream::Context,
}

impl Connection {
    /// The client keeps what it is given while the server is away, and sends it all later. So
    /// nothing is given to it before the connection is there.
    async fn ready(&self) {
        while self.client.connection_state() != State::Connected {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}
