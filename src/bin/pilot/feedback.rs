// A cold report is a ledger entry only. This module does not depend on the
// heating write API or touch the controller state.
use super::{pg_client, resolve_postgres_conninfo, ServiceState};
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ColdReport {
    observation_id: String,
    observed_at: DateTime<Utc>,
}

pub(super) async fn handle(
    State(service): State<ServiceState>,
    Json(report): Json<ColdReport>,
) -> impl IntoResponse {
    let id = &report.observation_id;
    if id.is_empty()
        || id.len() > 64
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        || report.observed_at > Utc::now()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok":false,"error":"Invalid ID or future observation time"})),
        );
    }
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut pg = pg_client(&resolve_postgres_conninfo(&service.config)?)?;
        let row = pg.query_one(
            "SELECT observation_id,observed_at,recorded_at FROM pilot_trial.record_aldora_cold($1,$2,'')",
            &[&report.observation_id, &report.observed_at],
        )?;
        Ok(json!({"ok":true, "observation_id":row.get::<_,String>(0),
            "observed_at":row.get::<_,DateTime<Utc>>(1),"recorded_at":row.get::<_,DateTime<Utc>>(2)}))
    }).await;
    match result {
        Ok(Ok(body)) => (StatusCode::OK, Json(body)),
        other => {
            tracing::warn!("Cold feedback not confirmed: {other:?}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"ok":false,"error":"Could not confirm feedback in the trial ledger"})),
            )
        }
    }
}
