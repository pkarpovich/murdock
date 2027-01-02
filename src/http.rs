use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, MatchedPath, Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tracing::{Instrument, Span};

use crate::auth::Authenticator;
use crate::models::{Diarizer, Models, Recognizer};
use crate::request::{self, JobId, Origin, Rules, validate};
use crate::scheduler::Signal;
use crate::store::{Existence, Inserted, Job, State as JobState, Store, StoreError, Timestamp};
use crate::telemetry;

const LARGEST_BODY: usize = 1024 * 1024;
const READ: &str = "murdock:read";
const WRITE: &str = "murdock:write";

/// The scope of each call. A call that is not here is refused.
const SCOPES: [(Method, &str, &str); 5] = [
    (Method::GET, "/v1/models", READ),
    (Method::POST, "/v1/jobs", WRITE),
    (Method::GET, "/v1/jobs/{id}", READ),
    (Method::GET, "/v1/jobs/{id}/result", READ),
    (Method::DELETE, "/v1/jobs/{id}", WRITE),
];

/// What the calls work with.
pub struct Api {
    pub store: Store,
    pub signal: Signal,
    pub models: Arc<Models>,
    pub storage: BTreeMap<String, PathBuf>,
    pub auth: Authenticator,
}

enum Refused {
    Status(StatusCode, Vec<String>),
    Store(StoreError),
}

impl From<StoreError> for Refused {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status, errors) => {
                (status, Json(json!({ "errors": errors }))).into_response()
            }
            Self::Store(error) => {
                tracing::error!(%error, "the database failed");
                refuse(StatusCode::INTERNAL_SERVER_ERROR, "the database failed").into_response()
            }
        }
    }
}

fn refuse(status: StatusCode, reason: &str) -> Refused {
    Refused::Status(status, vec![reason.to_string()])
}

pub fn router(api: Arc<Api>) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/jobs", post(create))
        .route("/v1/jobs/{id}", get(show).delete(delete))
        .route("/v1/jobs/{id}/result", get(result))
        .layer(DefaultBodyLimit::max(LARGEST_BODY))
        .layer(from_fn_with_state(Arc::clone(&api), authorize))
        .layer(from_fn(trace))
        .with_state(api)
}

/// The name has the route and not the path, because each job would make a name of its own.
async fn trace(request: Request, next: Next) -> Response {
    let method = request.method().as_str();
    let route = request.extensions().get::<MatchedPath>();
    let name = match route {
        Some(route) => format!("{method} {}", route.as_str()),
        None => method.to_string(),
    };
    let span = tracing::info_span!("request", otel.name = name, otel.kind = "server");
    let parent = request.headers().get("traceparent");
    telemetry::follow(&span, parent.and_then(|value| value.to_str().ok()));
    telemetry::set(&span, "http.request.method", method.to_string());
    telemetry::set(&span, "url.path", request.uri().path().to_string());
    if let Some(route) = route {
        telemetry::set(&span, "http.route", route.as_str().to_string());
    }
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    let code = i64::from(status.as_u16());
    telemetry::set(&span, "http.response.status_code", code);
    if status.is_server_error() {
        telemetry::fail(&span, status.as_str());
    }
    response
}

async fn authorize(State(api): State<Arc<Api>>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = match request.extensions().get::<MatchedPath>() {
        Some(route) => route.as_str().to_string(),
        None => String::new(),
    };
    let caller = match api.auth.authenticate(request.headers()).await {
        Ok(caller) => caller,
        Err(error) => {
            tracing::warn!(%method, route, %error, "a call without a valid token");
            return refuse(StatusCode::UNAUTHORIZED, "a valid token is required").into_response();
        }
    };
    let client = caller.client;
    let mut scope = None;
    for (known_method, known_route, name) in SCOPES {
        if known_method == method && known_route == route {
            scope = Some(name);
        }
    }
    let Some(scope) = scope else {
        return refuse(StatusCode::NOT_FOUND, "there is no such call").into_response();
    };
    if !caller.scopes.contains(scope) {
        tracing::warn!(%method, route, client, scope, "a call without the scope");
        let reason = format!("the scope `{scope}` is required");
        return refuse(StatusCode::FORBIDDEN, &reason).into_response();
    }
    let response = next.run(request).await;
    tracing::info!(%method, route, client, status = response.status().as_u16(), "a call");
    response
}

async fn list_models(State(api): State<Arc<Api>>) -> Response {
    let mut models = Vec::new();
    for recognizer in api.models.recognizers() {
        let Recognizer {
            name,
            languages,
            limits: _,
            program: _,
        } = recognizer;
        let mut default_for = Vec::new();
        for language in languages {
            if api.models.default_for(language) == Some(name) {
                default_for.push(language);
            }
        }
        models.push(json!({
            "name": name,
            "task": "recognize",
            "languages": languages,
            "default_for": default_for,
        }));
    }
    for Diarizer { name, program: _ } in api.models.diarizers() {
        models.push(json!({
            "name": name,
            "task": "diarize",
            "default": api.models.default_speaker_model() == Some(name),
        }));
    }
    Json(json!({ "models": models })).into_response()
}

async fn create(State(api): State<Arc<Api>>, body: Bytes) -> Result<Response, Refused> {
    let request: request::Request = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, &error.to_string()));
        }
    };
    let rules = Rules {
        models: &api.models,
        storage: &api.storage,
    };
    let order = match validate(request, Origin::Http, rules) {
        Ok(order) => order,
        Err(refusal) => {
            return Err(Refused::Status(
                StatusCode::UNPROCESSABLE_ENTITY,
                refusal.reasons,
            ));
        }
    };
    let id = order.id.clone();
    telemetry::set(&Span::current(), "app.job_id", id.to_string());
    let inserted = api
        .store
        .call(move |db| db.insert_job(&order, Timestamp::now()))
        .await?;
    let (status, state) = match inserted {
        Inserted::New(_) => {
            api.signal.notify();
            (StatusCode::ACCEPTED, JobState::Queued)
        }
        Inserted::Existing(job) => match job.existence {
            Existence::Present => (StatusCode::OK, job.state),
            Existence::Deleted => {
                let reason = "a deleted job has this id";
                return Err(refuse(StatusCode::CONFLICT, reason));
            }
        },
    };
    Ok((status, Json(json!({ "id": id, "state": state }))).into_response())
}

async fn show(State(api): State<Arc<Api>>, Path(id): Path<String>) -> Result<Response, Refused> {
    let Job {
        row,
        order,
        state,
        error,
        created_at: _,
        ended_at: _,
        existence: _,
    } = find(&api, &id).await?;
    let progress = api.store.call(move |db| db.progress(row)).await?;
    let body = json!({
        "id": order.id,
        "state": state,
        "error": error,
        "progress": progress,
        "models": order.models,
        "speaker_model": order.speaker_model,
        "metadata": order.metadata,
    });
    Ok(Json(body).into_response())
}

async fn result(State(api): State<Arc<Api>>, Path(id): Path<String>) -> Result<Response, Refused> {
    let job = find(&api, &id).await?;
    if job.state != JobState::Done {
        let reason = format!("the job is {}, not done", job.state.as_str());
        return Err(refuse(StatusCode::CONFLICT, &reason));
    }
    let utterances = api.store.call(move |db| db.utterances(job.row)).await?;
    let body = json!({ "id": job.order.id, "utterances": utterances.unwrap_or_default() });
    Ok(Json(body).into_response())
}

async fn delete(State(api): State<Arc<Api>>, Path(id): Path<String>) -> Result<Response, Refused> {
    let Some(id) = JobId::parse(&id) else {
        return Err(missing());
    };
    let deleted = api
        .store
        .call(move |db| db.delete(&id, Timestamp::now()))
        .await?;
    if deleted.is_none() {
        return Err(missing());
    }
    api.signal.notify();
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn find(api: &Api, id: &str) -> Result<Job, Refused> {
    let Some(id) = JobId::parse(id) else {
        return Err(missing());
    };
    let Some(job) = api.store.call(move |db| db.job(&id)).await? else {
        return Err(missing());
    };
    match job.existence {
        Existence::Present => Ok(job),
        Existence::Deleted => Err(missing()),
    }
}

fn missing() -> Refused {
    refuse(StatusCode::NOT_FOUND, "there is no such job")
}
