//! Library application behind the native bridge of sptesting: members stored in the database
//! of the scenario, notifications sent through the mocks of the session.
//!
//! Routes:
//!
//! | route | behavior |
//! |---|---|
//! | `GET /members` | names of the members, in insertion order |
//! | `POST /members` | needs `Authorization: Bearer <token>`; adds the member `{"first_name": …}`, sends a push notification, an email and a Slack message |
//! | `GET /uri` | answers with the complete URI of the request |
//! | `POST /echo` | answers with the body and the `content-type` of the request, and a repeated header |

use serde_json::{Value, json};
use sptesting::ffi::bytes::Bytes;
use sptesting::ffi::http::{Method, Request, Response, StatusCode};
use sptesting::ffi::{BoxError, FfiApp};
use sptesting::{
    Mail, Mailbox, PushMessage, PushOutbox, ScenarioContext, SlackMessage, SlackOutbox,
};
use sqlx::PgPool;

struct LibraryApp {
    pool: PgPool,
    push: PushOutbox,
    mail: Mailbox,
    slack: SlackOutbox,
}

fn json_response(status: StatusCode, body: &Value) -> Response<Bytes> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Bytes::from(body.to_string()))
        .unwrap_or_default()
}

impl LibraryApp {
    async fn add_member(&self, body: &[u8]) -> Result<Response<Bytes>, BoxError> {
        let payload: Value = serde_json::from_slice(body)?;
        let first_name = payload["first_name"].as_str().unwrap_or_default();
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO members (library_id, first_name) \
             VALUES ((SELECT min(id) FROM libraries), $1) RETURNING id",
        )
        .bind(first_name)
        .fetch_one(&self.pool)
        .await?;
        self.push.send(PushMessage {
            token: "device-1".to_owned(),
            title: Some("Welcome".to_owned()),
            data: [("member".to_owned(), id.to_string())].into(),
            ..PushMessage::default()
        })?;
        self.mail.send(Mail {
            from: "desk@library.test".to_owned(),
            to: vec![format!("{first_name}@library.test")],
            subject: "Welcome".to_owned(),
            text: Some("Your card is ready".to_owned()),
            ..Mail::default()
        })?;
        self.slack.post(SlackMessage {
            channel: "#desk".to_owned(),
            text: format!("New member {first_name}"),
            ..SlackMessage::default()
        })?;
        Ok(json_response(StatusCode::CREATED, &json!({ "id": id })))
    }

    async fn members(&self) -> Result<Response<Bytes>, BoxError> {
        let names: Vec<String> = sqlx::query_scalar("SELECT first_name FROM members ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(json_response(StatusCode::OK, &json!(names)))
    }
}

impl FfiApp for LibraryApp {
    async fn build(ctx: &ScenarioContext) -> Result<Self, BoxError> {
        Ok(Self {
            pool: ctx.db().clone(),
            push: ctx.push().clone(),
            mail: ctx.mail().clone(),
            slack: ctx.slack().clone(),
        })
    }

    async fn handle(&self, request: Request<Bytes>) -> Response<Bytes> {
        let authorized = request
            .headers()
            .get("authorization")
            .is_some_and(|value| value.as_bytes().starts_with(b"Bearer token-"));
        let result = match (request.method(), request.uri().path()) {
            (&Method::POST, "/members") if authorized => self.add_member(request.body()).await,
            (&Method::POST, "/members") => Ok(json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "login first" }),
            )),
            (&Method::GET, "/members") => self.members().await,
            (&Method::GET, "/uri") => Ok(json_response(
                StatusCode::OK,
                &json!({
                    "uri": request.uri().to_string(),
                    "host": request.uri().host(),
                }),
            )),
            (&Method::POST, "/echo") => {
                let content_type = request
                    .headers()
                    .get("content-type")
                    .map_or(&b"application/octet-stream"[..], |value| value.as_bytes());
                Ok(Response::builder()
                    .header("content-type", content_type)
                    .header("x-twice", "one")
                    .header("x-twice", "two")
                    .body(request.body().clone())
                    .unwrap_or_default())
            }
            _ => Ok(json_response(StatusCode::NOT_FOUND, &json!({}))),
        };
        result.unwrap_or_else(|error| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": error.to_string() }),
            )
        })
    }

    async fn login(&self, ctx: &ScenarioContext, reference: &str) -> Result<String, BoxError> {
        let id: i32 = ctx.try_id(reference)?;
        Ok(format!("token-{id}"))
    }
}

sptesting::export_ffi!(LibraryApp);
