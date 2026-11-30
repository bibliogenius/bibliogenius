use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use sea_orm::DatabaseConnection;

#[derive(serde::Deserialize)]
pub struct LookupParams {
    pub lang: Option<String>,
    /// Wait for every source, a slow OpenLibrary included. For a caller that
    /// saves the answer with nobody waiting on this one book (a list import
    /// behind a progress bar): the fields a slow source adds would otherwise
    /// be lost without a trace.
    #[serde(default)]
    pub unhurried: bool,
}

pub async fn lookup_book(
    State(db): State<DatabaseConnection>,
    Path(isbn): Path<String>,
    axum::extract::Query(params): axum::extract::Query<LookupParams>,
) -> impl IntoResponse {
    use crate::services::lookup_service::{
        lookup_metadata_by_isbn, lookup_metadata_by_isbn_unhurried,
    };
    let lang = params.lang.as_deref();
    let found = if params.unhurried {
        lookup_metadata_by_isbn_unhurried(&db, &isbn, lang).await
    } else {
        lookup_metadata_by_isbn(&db, &isbn, lang).await
    };
    match found {
        Ok(Some(metadata)) => (StatusCode::OK, Json(metadata)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Book not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::LookupParams;
    use axum::extract::Query;

    fn params(uri: &str) -> LookupParams {
        Query::<LookupParams>::try_from_uri(&uri.parse().unwrap())
            .unwrap()
            .0
    }

    /// The screens that wait for the answer send no `unhurried`: they must
    /// keep the budgeted lookup.
    #[test]
    fn a_lookup_is_hurried_unless_asked_otherwise() {
        assert!(!params("/api/lookup/9782070361335").unhurried);
        assert!(!params("/api/lookup/9782070361335?lang=fr").unhurried);
    }

    #[test]
    fn unhurried_is_read_from_the_query() {
        let params = params("/api/lookup/9782070361335?lang=fr&unhurried=true");
        assert!(params.unhurried);
        assert_eq!(params.lang.as_deref(), Some("fr"));
    }
}
