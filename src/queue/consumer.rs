use std::convert::Infallible;

use anyhow::{Context as _, bail};
use async_nats::HeaderValue;
use async_nats::jetstream::consumer::{AckPolicy, pull};
use async_nats::jetstream::{AckKind, Message};
use futures_util::StreamExt;
use serde_json::Value;
use tracing::{Instrument, Span};

use super::{Connection, PAUSE, Queue};
use crate::request::{self, JobId, METADATA_BYTES, Order, Origin, Rules, validate};
use crate::store::{Existence, Inserted, Rejection, Timestamp};
use crate::telemetry;

/// Why a message makes no job, with what the sender needs to recognize it.
struct Rejected {
    id: Option<String>,
    metadata: Value,
    reason: String,
}

impl Queue {
    pub(super) async fn consume(&self, connection: &Connection) -> Infallible {
        loop {
            connection.ready().await;
            if let Err(error) = self.take_messages(connection).await {
                tracing::warn!(error = format!("{error:#}"), "the queue stopped");
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    async fn take_messages(&self, connection: &Connection) -> anyhow::Result<()> {
        let subject = &self.settings.jobs_subject;
        let durable = &self.settings.durable;
        let stream = connection
            .context
            .stream_by_subject(subject.as_str())
            .await
            .with_context(|| format!("finding the stream of `{subject}`"))?;
        let config = pull::Config {
            durable_name: Some(durable.clone()),
            filter_subject: subject.clone(),
            ack_policy: AckPolicy::Explicit,
            ..pull::Config::default()
        };
        let consumer = connection
            .context
            .get_stream(stream)
            .await
            .context("opening the stream")?
            .get_or_create_consumer(durable, config)
            .await
            .context("opening the consumer")?;
        let filter = &consumer.cached_info().config.filter_subject;
        if filter != subject {
            bail!("the consumer `{durable}` exists and takes `{filter}`, not `{subject}`");
        }
        let mut messages = consumer.messages().await.context("asking for messages")?;
        tracing::info!(subject, "taking requests from the queue");
        while let Some(message) = messages.next().await {
            let message = message.context("waiting for a message")?;
            let span = tracing::info_span!("nats.process", otel.kind = "consumer");
            let parent = message
                .headers
                .as_ref()
                .and_then(|all| all.get("traceparent"));
            telemetry::follow(&span, parent.map(HeaderValue::as_str));
            telemetry::set(&span, "messaging.destination.name", subject.clone());
            let result = self.take(message).instrument(span.clone()).await;
            if let Err(error) = &result {
                telemetry::fail(&span, &format!("{error:#}"));
            }
            result?;
        }
        bail!("the server closed the subscription");
    }

    /// Without an answer from here, the message comes again.
    async fn take(&self, message: Message) -> anyhow::Result<()> {
        // The numbers start again with a new stream, and the time does not.
        let number = match message.info() {
            Ok(info) => format!("{}:{}", info.published, info.stream_sequence),
            Err(error) => bail!("reading the number of a message: {error}"),
        };
        let rejected = match self.read(&message.payload) {
            Ok(order) => self.insert(order).await?,
            Err(rejected) => Some(rejected),
        };
        let answer = match rejected {
            None => AckKind::Ack,
            Some(Rejected {
                id,
                metadata,
                reason,
            }) => {
                tracing::warn!(number, id, reason, "a message made no job");
                telemetry::fail(&Span::current(), &reason);
                self.store
                    .call(move |db| {
                        db.add_rejection(&Rejection {
                            message: &number,
                            id: id.as_deref(),
                            reason: &reason,
                            metadata: &metadata,
                        })
                    })
                    .await?;
                AckKind::Term
            }
        };
        self.signal.notify();
        if let Err(error) = message.ack_with(answer).await {
            bail!("confirming a message: {error}");
        }
        Ok(())
    }

    async fn insert(&self, order: Order) -> anyhow::Result<Option<Rejected>> {
        let (id, metadata) = (order.id.to_string(), order.metadata.clone());
        telemetry::set(&Span::current(), "app.job_id", id.clone());
        let inserted = self
            .store
            .call(move |db| db.insert_job(&order, Timestamp::now()))
            .await?;
        Ok(match inserted {
            Inserted::New(_) => None,
            Inserted::Existing(job) => match job.existence {
                Existence::Present => None,
                Existence::Deleted => Some(Rejected {
                    id: Some(id),
                    metadata,
                    reason: "a deleted job has this id".to_string(),
                }),
            },
        })
    }

    fn read(&self, payload: &[u8]) -> Result<Order, Rejected> {
        let content: Value = serde_json::from_slice(payload).unwrap_or_default();
        let rejected = |reason| Rejected {
            id: readable_id(&content),
            metadata: small_metadata(&content),
            reason,
        };
        let request: request::Request = match serde_json::from_slice(payload) {
            Ok(request) => request,
            Err(error) => return Err(rejected(error.to_string())),
        };
        let rules = Rules {
            models: &self.models,
            storage: &self.storage,
        };
        match validate(request, Origin::Queue, rules) {
            Ok(order) => Ok(order),
            Err(refusal) => Err(rejected(refusal.to_string())),
        }
    }
}

// An event that is too large for NATS would stop all the events after it.

fn readable_id(content: &Value) -> Option<String> {
    let id = JobId::parse(content.get("id")?.as_str()?)?;
    Some(id.to_string())
}

fn small_metadata(content: &Value) -> Value {
    let Some(metadata) = content.get("metadata") else {
        return Value::Null;
    };
    if metadata.to_string().len() > METADATA_BYTES {
        return Value::Null;
    }
    metadata.clone()
}
