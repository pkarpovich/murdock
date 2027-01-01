use std::time::Duration;

use tokio::sync::watch;
use tokio::time::timeout;

use crate::pipeline::{Pipeline, Progress, Unit, next_unit};
use crate::request::Priority;
use crate::store::{Job, StoreError, Timestamp};

/// How often the jobs in `waiting` are looked at when nothing else happens.
const LOOK: Duration = Duration::from_secs(5);

/// Units that must not hold up each other. A lane does one unit at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Copies from a storage and decodes.
    Prepare(Priority),
    /// Uses the GPU.
    Model,
    /// Writes to a storage, which can hang.
    Write,
}

/// Tells the scheduler that the jobs have changed.
#[derive(Debug, Clone, Default)]
pub struct Signal(watch::Sender<()>);

impl Signal {
    pub fn notify(&self) {
        self.0.send_replace(());
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}

pub struct Scheduler {
    pub pipeline: Pipeline,
    pub signal: Signal,
}

impl Scheduler {
    /// Works until the database fails or the caller drops it. A stop of the workers ends only the
    /// lane of the models.
    ///
    /// # Errors
    /// When the database fails.
    pub async fn run(&self) -> Result<(), StoreError> {
        tokio::try_join!(
            self.serve(Lane::Prepare(Priority::Urgent)),
            self.serve(Lane::Prepare(Priority::Normal)),
            self.serve(Lane::Model),
            self.serve(Lane::Write),
        )?;
        Ok(())
    }

    async fn serve(&self, lane: Lane) -> Result<(), StoreError> {
        let mut changes = self.signal.subscribe();
        loop {
            changes.mark_unchanged();
            match lane {
                Lane::Write => self.pipeline.clean().await?,
                Lane::Prepare(_) | Lane::Model => {}
            }
            let Some((job, unit)) = self.take(lane).await? else {
                match timeout(LOOK, changes.changed()).await {
                    Ok(Ok(())) | Err(_) => continue,
                    Ok(Err(_)) => return Ok(()),
                }
            };
            match self.pipeline.advance(&job, unit).await? {
                Progress::Continues => self.signal.notify(),
                Progress::Stopped => return Ok(()),
            }
        }
    }

    /// A job has one next unit, so two lanes never work on one job.
    async fn take(&self, lane: Lane) -> Result<Option<(Job, Unit)>, StoreError> {
        self.pipeline
            .store
            .call(move |db| {
                db.wake(Timestamp::now())?;
                for job in db.open_jobs()? {
                    let unit = next_unit(db, &job)?;
                    if lane_of(&unit, job.order.priority) == lane {
                        db.start(job.row)?;
                        return Ok(Some((job, unit)));
                    }
                }
                Ok(None)
            })
            .await
    }
}

fn lane_of(unit: &Unit, priority: Priority) -> Lane {
    match unit {
        Unit::Prepare => Lane::Prepare(priority),
        Unit::Listen { .. } | Unit::Divide(_) | Unit::Diarize(_) | Unit::Assemble => Lane::Model,
        Unit::Write => Lane::Write,
    }
}
