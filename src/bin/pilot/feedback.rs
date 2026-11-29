//! Observation ledger only. The handler receives a database connection, not
//! controller runtime state or an actuator handle.
use super::{pg_client, resolve_postgres_conninfo, ServiceState};
use axum::{
    extract::{rejection::JsonRejection, FromRef, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Utc};
use postgres::error::SqlState;
use serde::Deserialize;
use serde_json::{json, Value};

struct LedgerConnection(anyhow::Result<String>);

impl FromRef<ServiceState> for LedgerConnection {
    fn from_ref(service: &ServiceState) -> Self {
        Self(resolve_postgres_conninfo(&service.config))
    }
}

#[derive(Deserialize)]
enum Person {
    Jack,
    Carol,
    Elvina,
    Aldora,
    Sterling,
}

impl Person {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Jack => "Jack",
            Self::Carol => "Carol",
            Self::Elvina => "Elvina",
            Self::Aldora => "Aldora",
            Self::Sterling => "Sterling",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Sensation {
    TooHot,
    TooCold,
    Ok,
}

impl Sensation {
    fn as_str(&self) -> &'static str {
        match self {
            Self::TooHot => "too_hot",
            Self::TooCold => "too_cold",
            Self::Ok => "ok",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ComfortReport {
    observation_id: String,
    observed_at: String,
    person: Person,
    room: String,
    sensation: Sensation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyReport {
    observation_id: String,
    observed_at: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Feedback {
    Comfort(ComfortReport),
    Legacy(LegacyReport),
}

pub(super) fn routes() -> axum::Router<ServiceState> {
    axum::Router::new().route("/trial/feedback", axum::routing::post(handle))
}

async fn handle(
    State(conninfo): State<LedgerConnection>,
    report: Result<Json<Feedback>, JsonRejection>,
) -> (StatusCode, Json<Value>) {
    let Ok(Json(report)) = report else {
        return failure(
            StatusCode::BAD_REQUEST,
            "Expected observation_id, observed_at, person (Jack/Carol/Elvina/Aldora/Sterling), room, and sensation (too_hot/too_cold/ok)",
        );
    };
    let (id, at, details) = match &report {
        Feedback::Comfort(report) => {
            let room = report.room.trim();
            if room.is_empty() || room.chars().count() > 80 || room.chars().any(char::is_control) {
                return failure(
                    StatusCode::BAD_REQUEST,
                    "Room must contain 1–80 characters and no control characters",
                );
            }
            (
                &report.observation_id,
                &report.observed_at,
                Some((report.person.as_str(), room, report.sensation.as_str())),
            )
        }
        Feedback::Legacy(report) => (&report.observation_id, &report.observed_at, None),
    };
    if !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return failure(StatusCode::BAD_REQUEST, "Invalid observation ID");
    }
    let Ok(at) = DateTime::parse_from_rfc3339(at) else {
        return failure(StatusCode::BAD_REQUEST, "Observation time must be RFC3339");
    };
    let at = at.with_timezone(&Utc);
    let id = id.clone();
    let details = details.map(|(person, room, sensation)| (person, room.to_owned(), sensation));

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut pg = pg_client(&conninfo.0?)?;
        let row = match details {
            Some((person, room, sensation)) => pg.query_one(
                "SELECT observation_id, observed_at, recorded_at, person, room, sensation
                 FROM pilot_trial.record_feedback($1,$2,$3,$4,$5)",
                &[&id, &at, &person, &room, &sensation],
            )?,
            None => pg.query_one(
                "SELECT observation_id, observed_at, recorded_at
                 FROM pilot_trial.record_aldora_cold($1,$2,'')",
                &[&id, &at],
            )?,
        };
        // Retain the old response shape for timestamp-only callers.
        let mut body = json!({"ok": true, "observation_id": row.try_get::<_, String>(0)?,
            "observed_at": row.try_get::<_, DateTime<Utc>>(1)?,
            "recorded_at": row.try_get::<_, DateTime<Utc>>(2)?});
        if row.len() == 6 {
            body["person"] = json!(row.try_get::<_, String>(3)?);
            body["room"] = json!(row.try_get::<_, String>(4)?);
            body["sensation"] = json!(row.try_get::<_, String>(5)?);
        }
        Ok(body)
    })
    .await;
    match result {
        Ok(Ok(body)) => return (StatusCode::OK, Json(body)),
        Ok(Err(err)) => {
            match err
                .downcast_ref::<postgres::Error>()
                .and_then(postgres::Error::code)
            {
                Some(&SqlState::UNIQUE_VIOLATION) => {
                    return failure(
                        StatusCode::CONFLICT,
                        "Observation ID is already in use with different details",
                    );
                }
                Some(&SqlState::INVALID_PARAMETER_VALUE) => {
                    return failure(
                        StatusCode::BAD_REQUEST,
                        "Observation time must be at or before now",
                    );
                }
                _ => {}
            }
        }
        Err(_) => {}
    }
    tracing::warn!("Comfort feedback not confirmed in the trial ledger");
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "Could not confirm feedback in the trial ledger",
    )
}

fn failure(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"ok": false, "error": message})))
}
