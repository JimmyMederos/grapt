//! Crate-internal bridge exposing dogfood-scoped integration catalog helpers to connection setup.
use grapt_api::wire::{InvalidRequestErrorDto, ProjectCurrentLocationQueryDto};
use grapt_connections::store::Connections;
use serde_json::Value;

use crate::providers::catalog::CatalogProjection;

pub(crate) async fn response(
    catalog: &CatalogProjection,
    query: &ProjectCurrentLocationQueryDto,
) -> Result<Value, InvalidRequestErrorDto> {
    super::integration_catalog::response(catalog, query).await
}

pub(crate) fn rows(records: &Connections, legacy: Option<(&str, &str)>) -> Result<Value, String> {
    super::integration_catalog::rows(records, legacy)
}
