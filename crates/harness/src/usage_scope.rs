use aros_storage::Sql;

use crate::{import::queries as imported, store::queries as native};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsageScope {
    Run,
    Group,
    Account,
}

impl UsageScope {
    pub(crate) fn usage_queries(self) -> [Sql<'static>; 2] {
        match self {
            Self::Run => [native::USAGE_SUMMARY_RUN, imported::USAGE_RUN],
            Self::Group => [native::USAGE_SUMMARY_GROUP, imported::USAGE_GROUP],
            Self::Account => [native::USAGE_SUMMARY_ACCOUNT, imported::USAGE_ACCOUNT],
        }
    }

    pub(crate) fn cost_queries(self) -> [Sql<'static>; 2] {
        match self {
            Self::Run => [native::COST_SUMMARY_RUN, imported::COST_RUN],
            Self::Group => [native::COST_SUMMARY_GROUP, imported::COST_GROUP],
            Self::Account => [native::COST_SUMMARY_ACCOUNT, imported::COST_ACCOUNT],
        }
    }

    pub(crate) fn attempts(self) -> (&'static str, &'static str) {
        match self {
            Self::Run => ("t.run_id=?1", "t.run_id=$1"),
            Self::Group => (
                "(t.run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=?1))",
                "(t.run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=$1))",
            ),
            Self::Account => (
                "(t.run_id IN (SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE json_extract(request,'$.scope.user_id')=?1))",
                "(t.run_id IN (SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1) OR a.operation_key IN (SELECT operation_key FROM model_operations WHERE index_data::jsonb#>>'{scope,user_id}'=$1))",
            ),
        }
    }

    pub(crate) fn imported(self) -> (&'static str, &'static str) {
        match self {
            Self::Run => ("run_id=?1", "run_id=$1"),
            Self::Group => (
                "run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1)",
                "run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=$1)",
            ),
            Self::Account => (
                "run_id IN (SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1)",
                "run_id IN (SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1)",
            ),
        }
    }

    pub(crate) fn retired(self) -> (&'static str, &'static str) {
        match self {
            Self::Run => ("run_id=?1", "run_id=$1"),
            Self::Group => ("group_id=?1", "group_id=$1"),
            Self::Account => (
                "json_extract(scope,'$.user_id')=?1",
                "scope::jsonb->>'user_id'=$1",
            ),
        }
    }
}
