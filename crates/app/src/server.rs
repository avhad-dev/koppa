//! Local HTTP API. Every route except `/health` needs the owner's token, and
//! only loopback addresses are accepted. Work continues when clients leave.
use crate::{wire, Result};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use koppa_runtime::auth;
use koppa_runtime::engine::{Engine, EngineError, Entry};
use koppa_runtime::store::{StoreError, TaskRow};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

const MAX_BODY: usize = 1 << 20;
const WORKERS: usize = 4;
/// Each open event stream holds a connection and reads the database.
const STREAMS: usize = 64;

struct App {
    engine: Engine,
    token: String,
    workers: Semaphore,
    streams: Arc<Semaphore>,
}
type Shared = State<Arc<App>>;

struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"version": 1, "error": self.1}))).into_response()
    }
}

impl From<EngineError> for Failure {
    fn from(e: EngineError) -> Self {
        let status = match &e {
            EngineError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            EngineError::Store(StoreError::NotFound) => StatusCode::NOT_FOUND,
            EngineError::Busy
            | EngineError::Store(
                StoreError::Rejected(_) | StoreError::KeyConflict | StoreError::ResourceBusy,
            ) => StatusCode::CONFLICT,
            _ => {
                // Details may name local paths, so they go to the operator only.
                koppa_runtime::warning!("{e}");
                return Failure(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into());
            }
        };
        Failure(status, e.to_string())
    }
}

/// Run blocking engine work off the async threads.
async fn blocking<T: Send + 'static>(
    app: &Arc<App>,
    work: impl FnOnce(&Engine) -> std::result::Result<T, EngineError> + Send + 'static,
) -> std::result::Result<T, Failure> {
    let app = app.clone();
    match tokio::task::spawn_blocking(move || work(&app.engine)).await {
        Ok(result) => result.map_err(Failure::from),
        Err(_) => Err(Failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".into(),
        )),
    }
}

/// Work on a task in the background. The task itself is already durable, so a
/// crash here only delays it until the next start.
fn dispatch(app: Arc<App>, task: TaskRow, entry: Entry) {
    tokio::spawn(async move {
        let Ok(_permit) = app.workers.acquire().await else {
            return;
        };
        // Errors were already printed; the state is the source of truth.
        let _ = blocking(&app, move |e| {
            match e.drive_if_idle(&task.id, entry, task.state) {
                // Someone else is on it.
                Err(EngineError::Busy) => Ok(()),
                other => other.map(drop),
            }
        })
        .await;
    });
}

async fn authenticate(State(app): Shared, request: Request, next: Next) -> Response {
    let header = request.headers().get(header::AUTHORIZATION);
    if auth::authorized(header.and_then(|h| h.to_str().ok()), &app.token) {
        next.run(request).await
    } else {
        let headers = [(header::WWW_AUTHENTICATE, "Bearer")];
        (
            headers,
            Failure(StatusCode::UNAUTHORIZED, "unauthorized".into()),
        )
            .into_response()
    }
}

async fn submit(
    State(app): Shared,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> std::result::Result<Response, Failure> {
    let key = headers
        .get("idempotency-key")
        .and_then(|k| k.to_str().ok())
        .map(str::to_string);
    let Some(key) = key else {
        return Err(Failure(
            StatusCode::BAD_REQUEST,
            "Idempotency-Key header is required".into(),
        ));
    };
    let (task, new) = blocking(&app, move |e| {
        let (id, new) = e.submit(Some(&key), &body)?;
        Ok((e.store()?.task(&id)?, new))
    })
    .await?;
    if new {
        dispatch(app, task.clone(), Entry::Continue);
    }
    let status = if new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(wire(&task))).into_response())
}

/// Oldest first, in pages: `?offset=` skips tasks already seen, and an empty
/// page is the end.
async fn list(
    State(app): Shared,
    Query(query): Query<BTreeMap<String, String>>,
) -> std::result::Result<Json<Value>, Failure> {
    let offset = query.get("offset").map_or(Ok(0), |o| o.parse::<u32>());
    let offset = offset.map_err(|_| Failure(StatusCode::BAD_REQUEST, "invalid offset".into()))?;
    let tasks = blocking(&app, move |e| Ok(e.store()?.page(offset as usize)?)).await?;
    Ok(Json(tasks.iter().map(wire).collect()))
}

async fn show(
    State(app): Shared,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, Failure> {
    let task = blocking(&app, move |e| Ok(e.store()?.task(&id)?)).await?;
    Ok(Json(wire(&task)))
}

/// 200 once nothing of the task runs any more, 202 if its worker is still there.
async fn cancel(
    State(app): Shared,
    Path(id): Path<String>,
) -> std::result::Result<Response, Failure> {
    let (task, stopped) = blocking(&app, move |e| e.cancel(&id)).await?;
    let status = if stopped {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(wire(&task))).into_response())
}

async fn resume(
    State(app): Shared,
    Path(id): Path<String>,
) -> std::result::Result<Response, Failure> {
    let find = id.clone();
    let task = blocking(&app, move |e| Ok(e.store()?.task(&find)?)).await?;
    if task.state.phase.terminal() {
        return Err(Failure(StatusCode::CONFLICT, "task has ended".into()));
    }
    if task.state.phase.name() == "blocked" && task.state.open.is_some() {
        return Err(Failure(
            StatusCode::CONFLICT,
            "an effect must be resolved first".into(),
        ));
    }
    dispatch(app, task.clone(), Entry::Resume);
    Ok((StatusCode::ACCEPTED, Json(wire(&task))).into_response())
}

/// Server-sent events. `Last-Event-ID` or `?after=` resumes after a sequence
/// number; the stream ends once the task has ended and all events are sent.
async fn events(
    State(app): Shared,
    Path(id): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> std::result::Result<Response, Failure> {
    let last = headers.get("last-event-id").and_then(|v| v.to_str().ok());
    let cursor = match last
        .or(query.get("after").map(String::as_str))
        .map(str::parse::<i64>)
    {
        None => 0,
        Some(Ok(n)) if n >= 0 => n,
        _ => return Err(Failure(StatusCode::BAD_REQUEST, "invalid cursor".into())),
    };
    let find = id.clone();
    blocking(&app, move |e| Ok(e.store()?.task(&find)?)).await?;
    let Ok(permit) = app.streams.clone().try_acquire_owned() else {
        let busy = "too many event streams".into();
        return Err(Failure(StatusCode::SERVICE_UNAVAILABLE, busy));
    };
    let start = (app, id, cursor, VecDeque::new(), permit);
    let stream = futures_util::stream::unfold(
        start,
        |(app, id, mut cursor, mut ready, permit)| async move {
            loop {
                if let Some(event) = ready.pop_front() {
                    return Some((
                        Ok::<_, std::convert::Infallible>(event),
                        (app, id, cursor, ready, permit),
                    ));
                }
                let find = id.clone();
                // Phase first: anything committed before a terminal phase is then seen.
                let (ended, new) = blocking(&app, move |e| {
                    let store = e.store()?;
                    let ended = store.task(&find)?.state.phase.terminal();
                    Ok((ended, store.events(&find, cursor)?))
                })
                .await
                .ok()?;
                if new.is_empty() {
                    if ended {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                for e in new {
                    cursor = e.seq;
                    ready.push_back(
                        Event::default()
                            .id(e.seq.to_string())
                            .data(e.wire().to_string()),
                    );
                }
            }
        },
    );
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response())
}

pub fn serve(engine: Engine, listen: SocketAddr) -> Result<()> {
    if !listen.ip().is_loopback() {
        return Err("refusing to listen on a non-loopback address".into());
    }
    let token = auth::load_or_create(&engine.root().join("token"))?;
    let unfinished = engine.unfinished()?;
    let app = Arc::new(App {
        engine,
        token,
        workers: Semaphore::new(WORKERS),
        streams: Arc::new(Semaphore::new(STREAMS)),
    });
    let routes = Router::new()
        .route("/v1/tasks", post(submit).get(list))
        .route("/v1/tasks/{id}", get(show))
        .route("/v1/tasks/{id}/cancel", post(cancel))
        .route("/v1/tasks/{id}/resume", post(resume))
        .route("/v1/tasks/{id}/events", get(events))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .layer(from_fn_with_state(app.clone(), authenticate))
        .route(
            "/health",
            get(|| async { Json(json!({"version": 1, "status": "ok"})) }),
        )
        .with_state(app.clone());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async move {
            let listener = tokio::net::TcpListener::bind(listen).await?;
            say!("listening on http://{}", listener.local_addr()?);
            for task in unfinished {
                dispatch(app.clone(), task, Entry::Continue);
            }
            axum::serve(listener, routes).await?;
            Ok(())
        })
}
