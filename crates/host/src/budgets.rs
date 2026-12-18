use crate::{
    error::{blocking, ApiError},
    Host,
};
use aros_protocol::*;
use axum::{
    extract::{Path, Query, State},
    Json,
};

#[derive(Default, serde::Deserialize)]
pub struct UsageQuery {
    #[serde(default)]
    reference_prices: bool,
}

pub async fn account_usage(
    State(host): State<Host>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<UsageSummary>, ApiError> {
    let owner = host.account_user_id()?.to_owned();
    if !query.reference_prices {
        return blocking(move || host.harness.account_usage_summary(&owner)).await.map(Json);
    }
    let harness = host.harness.clone();
    let read_owner = owner.clone();
    let (mut usage, input) = blocking(move || harness.account_usage_for_display(&read_owner)).await?;
    usage.reference_costs = host.harness.reference_costs(input).await.remove(&owner);
    Ok(Json(usage))
}

pub async fn get(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<BudgetGroupSnapshot>, ApiError> {
    if !query.reference_prices {
        return blocking(move || host.harness.budget_group(&id)).await.map(Json);
    }
    let harness = host.harness.clone();
    let (mut snapshot, input) = blocking(move || harness.budget_group_for_display(&id)).await?;
    snapshot.usage.reference_costs = host.harness.reference_costs(input).await.remove(&snapshot.group_id);
    Ok(Json(snapshot))
}
pub async fn write(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<BudgetGroupWrite>,
) -> Result<Json<BudgetGroupSnapshot>, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    blocking(move || {
        let snapshot = host.harness.write_budget_group(&id, request)?;
        for id in host.harness.ready_budget_group_members(&id)? {
            host.drive(id);
        }
        Ok(snapshot)
    }).await.map(Json)
}
pub async fn bind(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<BudgetGroupBindRequest>,
) -> Result<Json<BudgetGroupSnapshot>, ApiError> {
    blocking(move || host.harness.bind_budget_group(&id, request))
        .await
        .map(Json)
}
pub async fn usage(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<UsageSummary>, ApiError> {
    if !query.reference_prices {
        return blocking(move || host.harness.run_usage_summary(&id)).await.map(Json);
    }
    let harness = host.harness.clone();
    let read_id = id.clone();
    let (mut entries, input) = blocking(move || harness.run_usage_for_display(&[read_id])).await?;
    let mut entry = entries.pop().ok_or_else(|| ApiError::from(aros_harness::HarnessError::NotFound(id.clone())))?;
    entry.usage.reference_costs = host.harness.reference_costs(input).await.remove(&id);
    Ok(Json(entry.usage))
}

pub async fn usage_batch(
    State(host): State<Host>,
    Json(request): Json<RunUsageRequest>,
) -> Result<Json<RunUsagePage>, ApiError> {
    if request.run_ids.len() > 1000 {
        return Err(ApiError::invalid("run_ids must contain at most 1000 entries"));
    }
    let items = blocking(move || host.harness.run_usage_summaries(&request.run_ids)).await?;
    Ok(Json(RunUsagePage { items }))
}

pub async fn work_batch(
    State(host): State<Host>,
    Json(request): Json<RunUsageRequest>,
) -> Result<Json<RunWorkPage>, ApiError> {
    let items = blocking(move || host.harness.run_work_summaries(&request.run_ids)).await?;
    Ok(Json(RunWorkPage { items }))
}

#[derive(serde::Deserialize)]
pub struct CostPage { #[serde(default)] offset:u64, #[serde(default="cost_limit")] limit:u64 }
fn cost_limit()->u64 {100}
pub async fn costs(State(host):State<Host>,Path(id):Path<String>,axum::extract::Query(page):axum::extract::Query<CostPage>)->Result<Json<Vec<AttemptCost>>,ApiError> {
    blocking(move||host.harness.attempt_costs(&id,page.offset,page.limit)).await.map(Json)
}
