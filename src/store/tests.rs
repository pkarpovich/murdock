use super::*;
use crate::request::testing::order;

const NOW: Timestamp = Timestamp(1_000_000);

struct Fixture {
    dir: tempfile::TempDir,
    db: Db,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("data/murdock.db")).unwrap();
        Self { dir, db }
    }

    fn restart(self) -> Self {
        let Self { dir, db } = self;
        drop(db);
        let db = Db::open(&dir.path().join("data/murdock.db")).unwrap();
        Self { dir, db }
    }

    fn add(&mut self, id: &str, priority: &str) -> JobRow {
        match self.db.insert_job(&order(id, priority), NOW).unwrap() {
            Inserted::New(row) => row,
            Inserted::Existing(job) => panic!("{job:?} exists"),
        }
    }

    fn running(&mut self, id: &str) -> JobRow {
        let job = self.add(id, "normal");
        self.db.start(job).unwrap();
        job
    }

    fn state(&self, id: &str) -> State {
        self.find(id).state
    }

    fn find(&self, id: &str) -> Job {
        self.db.job(&JobId::parse(id).unwrap()).unwrap().unwrap()
    }

    fn event(&self) -> (Event, Value) {
        let event = self.db.next_event().unwrap().unwrap();
        let body = serde_json::from_str(&event.body).unwrap();
        (event, body)
    }
}

fn problem(error: &str, now: Timestamp) -> Problem<'_> {
    Problem { error, now }
}

fn word(text: &str) -> Word {
    Word {
        text: text.to_string(),
        start: 0.5,
        end: 1.0,
    }
}

fn track() -> NewTrack {
    let segment = |start, words| NewSegment {
        purpose: Purpose::Recognize,
        model: ModelName::new("ru-model"),
        language: None,
        start,
        end: start + 100,
        words,
    };
    NewTrack {
        number: 1,
        samples: 200,
        spans: None,
        segments: vec![segment(0, None), segment(100, Some(Vec::new()))],
    }
}

#[test]
fn urgent_jobs_come_first_then_by_arrival() {
    let mut f = Fixture::new();
    for (id, priority) in [
        ("a", "normal"),
        ("b", "urgent"),
        ("c", "normal"),
        ("d", "urgent"),
    ] {
        f.add(id, priority);
    }
    let mut ids = Vec::new();
    for job in f.db.open_jobs().unwrap() {
        ids.push(job.order.id.to_string());
    }
    assert_eq!(ids, ["b", "d", "a", "c"]);
}

#[test]
fn a_repeated_id_gives_the_first_job() {
    let mut f = Fixture::new();
    let first = f.add("a", "normal");
    let Inserted::Existing(job) = f.db.insert_job(&order("a", "urgent"), NOW).unwrap() else {
        panic!("a second job was made");
    };
    assert_eq!(job.row, first);
    assert_eq!(job.order.priority, Priority::Normal);
}

#[test]
fn a_restart_returns_running_jobs_to_the_queue() {
    let mut f = Fixture::new();
    f.running("a");
    let waiting = f.running("b");
    f.db.wait(waiting, &problem("away", NOW)).unwrap();
    let done = f.running("c");
    f.db.finish(done, NOW).unwrap();
    let f = f.restart();
    assert_eq!(f.state("a"), State::Queued);
    assert_eq!(f.state("b"), State::Waiting);
    assert_eq!(f.state("c"), State::Done);
}

#[test]
fn illegal_changes_are_errors_and_leave_no_event() {
    let mut f = Fixture::new();
    let queued = f.add("a", "normal");
    assert!(f.db.finish(queued, NOW).is_err());
    assert!(f.db.wait(queued, &problem("x", NOW)).is_err());
    assert_eq!(f.state("a"), State::Queued);
    assert_eq!(f.db.next_event().unwrap(), None);

    let done = f.running("b");
    f.db.finish(done, NOW).unwrap();
    let error = f.db.fail(done, &problem("late", NOW)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("is done, it cannot become failed")
    );
    assert!(f.db.start(done).is_err());
    assert!(f.db.start(JobRow(99)).is_err());

    let waiting = f.running("c");
    f.db.wait(waiting, &problem("away", NOW)).unwrap();
    assert!(f.db.fail(waiting, &problem("late", NOW)).is_err());
}

#[test]
fn a_failed_event_takes_the_state_back() {
    let mut f = Fixture::new();
    let job = f.running("a");
    f.db.connection
        .execute(
            "INSERT INTO events (message_id, body) VALUES ('a:done', '{}')",
            [],
        )
        .unwrap();
    assert!(f.db.finish(job, NOW).is_err());
    assert_eq!(f.state("a"), State::Running);
    assert_eq!(f.find("a").ended_at, None);
}

#[test]
fn an_end_makes_one_event_with_the_metadata() {
    let mut f = Fixture::new();
    let done = f.running("a");
    f.db.finish(done, NOW).unwrap();
    let failed = f.running("b");
    let long = "ж".repeat(EVENT_ERROR_BYTES);
    f.db.fail(failed, &problem(&long, NOW)).unwrap();

    let (event, body) = f.event();
    assert_eq!(event.message_id, "a:done");
    assert_eq!(
        body,
        json!({"id": "a", "state": "done", "error": null, "metadata": {"title": "One"}})
    );
    f.db.mark_sent(event.row, NOW).unwrap();

    let (event, body) = f.event();
    assert_eq!(event.message_id, "b:failed");
    assert_eq!(body["error"].as_str().unwrap().len(), EVENT_ERROR_BYTES);
    f.db.mark_sent(event.row, NOW).unwrap();
    assert_eq!(f.db.next_event().unwrap(), None);
    assert_eq!(f.find("b").error.unwrap(), long);
}

#[test]
fn a_rejected_message_makes_its_own_event_once() {
    let mut f = Fixture::new();
    let job = f.running("a");
    for (message, id) in [("7", Some("a")), ("7", Some("a")), ("8", None)] {
        let rejection = Rejection {
            message,
            id,
            reason: "wrong",
            metadata: &Value::Null,
        };
        f.db.add_rejection(&rejection).unwrap();
    }
    f.db.fail(job, &problem("broken", NOW)).unwrap();
    let mut ids = Vec::new();
    while let Some(event) = f.db.next_event().unwrap() {
        ids.push(event.message_id);
        f.db.mark_sent(event.row, NOW).unwrap();
    }
    assert_eq!(ids, ["message:7:failed", "message:8:failed", "a:failed"]);
}

#[test]
fn waiting_grows_and_starts_again_after_a_success() {
    let mut f = Fixture::new();
    let job = f.running("a");
    let mut now = NOW;
    for minutes in [1, 2, 4, 8, 16, 30, 30] {
        f.db.wait(job, &problem("away", now)).unwrap();
        let due = now.after(Duration::from_mins(minutes));
        f.db.wake(Timestamp(due.0 - 1)).unwrap();
        assert_eq!(f.state("a"), State::Waiting, "{minutes}");
        f.db.wake(due).unwrap();
        assert_eq!(f.state("a"), State::Queued, "{minutes}");
        f.db.start(job).unwrap();
        now = due;
    }
    f.db.add_tracks(job, &[track()]).unwrap();
    assert_eq!(f.find("a").error, None);
    f.db.wait(job, &problem("away", now)).unwrap();
    f.db.wake(now.after(Duration::from_mins(1))).unwrap();
    assert_eq!(f.state("a"), State::Queued);
}

#[test]
fn waiting_over_the_limit_fails_the_job_after_one_more_attempt() {
    let mut f = Fixture::new();
    let job = f.running("a");
    f.db.wait(job, &problem("no storage", NOW)).unwrap();
    let late = NOW.after(WAITING_LIMIT);
    f.db.wake(late).unwrap();
    assert_eq!(f.state("a"), State::Queued);
    f.db.start(job).unwrap();
    f.db.wait(job, &problem("still no storage", late)).unwrap();
    assert_eq!(f.state("a"), State::Failed);
    let (_, body) = f.event();
    assert_eq!(body["error"], "waited too long: still no storage");
}

#[test]
fn languages_of_a_track_end_the_waiting() {
    let mut f = Fixture::new();
    let job = f.running("a");
    f.db.add_tracks(job, &[track()]).unwrap();
    f.db.wait(job, &problem("away", NOW)).unwrap();
    let track = f.db.tracks(job).unwrap()[0].row;
    f.db.set_spans(track, (&[], &[])).unwrap();
    assert_eq!(f.find("a").error, None);
}

#[test]
fn a_job_that_the_database_does_not_know_has_ended() {
    let mut f = Fixture::new();
    let job = f.running("a");
    assert!(!f.db.has_ended(job).unwrap());
    assert!(f.db.has_ended(JobRow(job.0 + 1)).unwrap());
}

#[test]
fn deletion_keeps_the_row_and_cancels_open_work() {
    let mut f = Fixture::new();
    let open = f.running("a");
    let done = f.running("b");
    f.db.finish(done, NOW).unwrap();
    for (id, row, state) in [("a", open, State::Cancelled), ("b", done, State::Done)] {
        let id = JobId::parse(id).unwrap();
        assert_eq!(f.db.delete(&id, NOW).unwrap(), Some(row));
        assert_eq!(f.db.delete(&id, NOW).unwrap(), None);
        let job = f.find(id.as_str());
        assert_eq!((job.state, job.existence), (state, Existence::Deleted));
        assert!(job.ended_at.is_some());
    }
    assert_eq!(f.db.open_jobs().unwrap(), []);
    assert_eq!(f.event().0.message_id, "b:done");
}

#[test]
fn results_of_steps_survive_a_restart() {
    let mut f = Fixture::new();
    let job = f.running("a");
    f.db.add_tracks(job, &[track()]).unwrap();
    assert!(f.db.add_tracks(job, &[track()]).is_err());

    let stored = f.db.tracks(job).unwrap().remove(0);
    let segments = f.db.segments(stored.row).unwrap();
    assert_eq!(segments[0].words, None);
    assert_eq!(segments[1].words, Some(Vec::new()));
    assert_eq!(f.db.count_segment_attempt(segments[0].row).unwrap(), 1);
    assert_eq!(f.db.count_segment_attempt(segments[0].row).unwrap(), 2);
    assert_eq!(f.db.count_track_attempt(stored.row).unwrap(), 1);
    f.db.finish_segment(segments[0].row, &[word("раз")])
        .unwrap();
    let turns = vec![Turn {
        speaker: "1".to_string(),
        start: 0.0,
        end: 1.0,
    }];
    f.db.set_turns(stored.row, &turns).unwrap();
    f.db.set_spans(stored.row, (&[], &[])).unwrap();
    let utterances = vec![Utterance {
        speaker: Some(1),
        start: 0.5,
        end: 1.0,
        text: "раз".to_string(),
        words: vec![word("раз")],
    }];
    assert_eq!(f.db.utterances(job).unwrap(), None);
    f.db.set_utterances(job, &utterances).unwrap();

    let f = f.restart();
    let stored = f.db.tracks(job).unwrap().remove(0);
    assert_eq!(stored.turns, Some(turns));
    assert_eq!(stored.spans, Some(Vec::new()));
    let segments = f.db.segments(stored.row).unwrap();
    assert_eq!(segments[0].words, Some(vec![word("раз")]));
    assert_eq!(f.db.utterances(job).unwrap(), Some(utterances));
}

#[test]
fn the_jobs_of_version_1_get_the_new_fields() {
    let mut f = Fixture::new();
    for speakers in ["none", "voice", "channel"] {
        f.add(speakers, "normal");
        f.db.connection
            .execute(
                "UPDATE jobs SET request = json_remove(
                     json_set(request, '$.speakers', ?1), '$.speaker_model') WHERE id = ?1",
                [speakers],
            )
            .unwrap();
    }
    f.db.connection
        .pragma_update(None, "user_version", 1)
        .unwrap();
    let f = f.restart().restart();
    for (id, model) in [("none", None), ("voice", Some("senko")), ("channel", None)] {
        let mut expected = order(id, "normal");
        expected.speaker_model = model.map(ModelName::new);
        assert_eq!(f.find(id).order, expected);
    }
    let old = "SELECT count(*) FROM jobs WHERE request LIKE '%speakers%'";
    let left: i64 =
        f.db.connection
            .query_row(old, [], |row| row.get(0))
            .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn a_database_of_another_version_is_refused() {
    let f = Fixture::new();
    f.db.connection
        .pragma_update(None, "user_version", 9)
        .unwrap();
    let path = f.dir.path().join("data/murdock.db");
    drop(f.db);
    assert!(Db::open(&path).unwrap_err().to_string().contains('9'));
}

#[tokio::test]
async fn the_shared_handle_runs_calls() {
    let f = Fixture::new();
    let store = Store::new(f.db);
    let added = store
        .call(|db| db.insert_job(&order("a", "normal"), NOW))
        .await
        .unwrap();
    assert_eq!(added, Inserted::New(JobRow(1)));
}
