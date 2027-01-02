use std::convert::Infallible;
use std::time::Duration;

use anyhow::Context as _;
use async_nats::jetstream::message::PublishMessage;
use tokio::time::timeout;
use tracing::{Instrument, Span};

use super::{Connection, PAUSE, Queue};
use crate::store::{Event, Timestamp};
use crate::telemetry;

/// A look without a signal costs one query and sends what was missed.
const LOOK: Duration = Duration::from_secs(30);

impl Queue {
    pub(super) async fn publish(&self, connection: &Connection) -> Infallible {
        let mut changes = self.signal.subscribe();
        loop {
            changes.mark_unchanged();
            connection.ready().await;
            match self.send_next(connection).await {
                Ok(true) => {}
                Ok(false) => {
                    if let Ok(Err(error)) = timeout(LOOK, changes.changed()).await {
                        tracing::error!(%error, "the signal ended");
                        tokio::time::sleep(LOOK).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "an event was not sent");
                    tokio::time::sleep(PAUSE).await;
                }
            }
        }
    }

    /// Sends the oldest event. The next one waits for its confirmation, so the order is kept.
    async fn send_next(&self, connection: &Connection) -> anyhow::Result<bool> {
        let Some(event) = self.store.call(|db| db.next_event()).await? else {
            return Ok(false);
        };
        let span = tracing::info_span!("nats.publish", otel.kind = "producer");
        telemetry::follow(&span, event.trace.as_deref());
        let subject = self.settings.events_subject.clone();
        telemetry::set(&span, "messaging.destination.name", subject);
        let result = self.send(connection, event).instrument(span.clone()).await;
        if let Err(error) = &result {
            telemetry::fail(&span, &format!("{error:#}"));
        }
        result?;
        Ok(true)
    }

    async fn send(&self, connection: &Connection, event: Event) -> anyhow::Result<()> {
        let Event {
            row,
            message_id,
            body,
            trace: _,
        } = event;
        let mut message = PublishMessage::build()
            .message_id(&message_id)
            .payload(body.into());
        if let Some(trace) = telemetry::traceparent(&Span::current()) {
            message = message.header("traceparent", trace);
        }
        let subject = self.settings.events_subject.clone();
        connection
            .context
            .send_publish(subject, message)
            .await
            .context("sending")?
            .await
            .context("waiting for the confirmation")?;
        self.store
            .call(move |db| db.mark_sent(row, Timestamp::now()))
            .await?;
        tracing::info!(message_id, "an event was sent");
        Ok(())
    }
}
