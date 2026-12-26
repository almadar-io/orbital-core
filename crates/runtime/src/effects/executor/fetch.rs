//! The fetch effect and its failure.

use super::*;

impl EffectExecutor {
    /// A failed fetch with no code; `fetch_refused` adds `denied` for a typed refusal, and the by-id miss carries `not-found`.
    pub(super) fn fetch_failed(effect: Effect, error: &str) -> EffectResult {
        EffectResult::failed(effect, error)
    }

    /// A handler's refusal: `Denied` completes with `ServerEffectCode::Denied` (EXEC-FETCH-3), any other failure carries no code.
    fn fetch_refused(&self, effect: Effect, entity_type: &str, error: &FetchError) -> EffectResult {
        let message = error.to_string();
        self.log_store_failure("Fetch", entity_type, &message);
        match error {
            FetchError::Unevaluated(m) => ArgError::Unevaluated(m.clone()).into_result(effect),
            FetchError::Denied(_) => Self::fetch_failed(effect, &message).with_code(ServerEffectCode::Denied),
            FetchError::Failed(_) => Self::fetch_failed(effect, &message),
        }
    }

    /// A store effect on a host that holds no store handler: a typed failure (EXEC-STEP-7), logged at error level, so
    /// the effect's declared failure route runs; never a silent no-op.
    pub(super) fn no_store_handler(effect: Effect, label: &str, entity_type: &str, reason: &str) -> EffectResult {
        error!(entity_type = entity_type, "{label} effect failed: {reason}");
        EffectResult::failed(effect, reason)
    }

    /// A store error is a failure unless the step is suspended on host I/O, where it only says "no answer yet".
    pub(super) fn log_store_failure(&self, effect: &str, entity_type: &str, error: &str) {
        let suspended = self.persistence.as_ref().is_some_and(|p| p.suspended())
            || self.fetch_handler.as_ref().is_some_and(|f| f.suspended());
        if suspended {
            debug!(entity_type = entity_type, "{effect} effect suspended on host I/O");
        } else {
            error!(entity_type = entity_type, error = %error, "{effect} effect failed");
        }
    }

    pub(super) fn do_fetch(&self, args: FetchArgs<'_>, ctx: &BindingContext) -> EffectResult {
        let FetchArgs { entity_type, id, filter, limit, offset, order_by, include, deliver, total_mode, nearest } = args;
        let effect = Effect::Fetch {
            entity_type: entity_type.to_string(),
            entity_name: None,
            id: id.cloned(),
            filter: filter.cloned(),
            limit: limit.cloned(),
            offset: offset.cloned(),
            order_by: order_by.cloned(),
            include: include.cloned(),
            deliver,
            total: (total_mode == RowTotalMode::None).then_some(RowTotalMode::None),
            nearest: nearest.cloned(),
            key: None,
            emit: None,
        };
        let counted = |total: usize| (total_mode == RowTotalMode::Exact).then_some(total);

        if let Some(fetch_handler) = &self.fetch_handler {
            let nearest = match self.resolve_nearest(nearest, id, order_by, limit, offset, ctx) {
                Ok(nearest) => nearest,
                Err(e) => {
                    error!(entity_type = entity_type, error = %e, "Fetch effect failed");
                    return e.into_result(effect);
                }
            };
            let resolved_id = self.resolve_fetch_id(id, ctx);
            let page = self
                .resolve_limit(limit, ctx)
                .and_then(|limit| Ok((limit, self.resolve_page_option(offset, ctx)?)));
            let order = match self.resolve_order_spec(order_by, ctx) {
                Ok(order) => order,
                Err(e) => {
                    error!(entity_type = entity_type, error = %e, "Fetch effect failed");
                    return e.into_result(effect);
                }
            };
            let resolved_id = match resolved_id {
                Ok(id) => id,
                Err(e) => {
                    error!(entity_type = entity_type, error = %e, "Fetch effect failed");
                    let refused = matches!(e, ArgError::Refused(_));
                    let result = e.into_result(effect);
                    return if refused { result.with_code(ServerEffectCode::NoRowKey) } else { result };
                }
            };
            let (limit, offset) = match page {
                Ok(v) => v,
                Err(e) => {
                    error!(entity_type = entity_type, error = %e, "Fetch effect failed");
                    return e.into_result(effect);
                }
            };
            let interpolated_filter = match filter.map(|f| interpolate_filter_trait_refs(lower_object_filter(f).as_ref(), ctx)).transpose() {
                Ok(filter) => filter,
                Err(e) => return Self::fetch_failed(effect, &e),
            };
            if deliver == FetchDeliver::Ids {
                if resolved_id.is_some() || include.is_some_and(|i| !i.is_empty()) {
                    let e = format!(
                        "{entity_type}: `deliver: ids` applies to a collection fetch with no `id` or `include`"
                    );
                    error!(entity_type = entity_type, error = %e, "Fetch effect failed");
                    return ArgError::Refused(e).into_result(effect);
                }
                let query = RowSetQuery {
                    filter: interpolated_filter.as_ref(),
                    order: order.as_ref(),
                    limit,
                    offset,
                    total: total_mode,
                    nearest: nearest.as_deref(),
                };
                return match fetch_handler.fetch_row_set(entity_type, query, ctx) {
                    Ok(reference) => {
                        info!(
                            entity_type = entity_type,
                            count = reference.ids.len(),
                            total = reference.total,
                            "Fetch effect delivered by reference"
                        );
                        match crate::row_query::row_set_marker(&reference) {
                            Ok(marker) => EffectResult::executed_fetch(effect, marker, &reference.entity_type, counted(reference.total)),
                            Err(e) => Self::fetch_failed(effect, &e),
                        }
                    }
                    Err(e) => self.fetch_refused(effect, entity_type, &e),
                };
            }
            let query = OrderedFetchQuery {
                id: resolved_id.as_deref(),
                filter: interpolated_filter.as_ref(),
                order: order.as_ref(),
                limit,
                offset,
                include,
                total: total_mode,
                nearest: nearest.as_deref(),
            };
            let fetched = fetch_handler.fetch_ordered(entity_type, query, ctx);
            match fetched {
                // A by-id miss (absent or `@read`-refused alike) is a failure, as `EffectExecutor.ts`.
                Ok(page) if page.rows.is_empty() && resolved_id.is_some() => {
                    let e = format!(
                        "{entity_type} {} not found",
                        resolved_id.as_deref().unwrap_or_default()
                    );
                    EffectResult::failed(effect, &e).with_code(ServerEffectCode::NotFound)
                }
                Ok(FetchPage { rows, total }) => {
                    info!(
                        entity_type = entity_type,
                        count = rows.len(),
                        total,
                        "Fetch effect executed"
                    );
                    EffectResult::executed_fetch(effect, Value::array(rows), entity_type, counted(total))
                }
                Err(e) => self.fetch_refused(effect, entity_type, &e),
            }
        } else {
            Self::no_store_handler(effect, "Fetch", entity_type, "no fetch handler configured")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::effect_types::FetchEmit;

    fn fetch_all() -> Effect {
        Effect::Fetch {
            entity_type: "Note".to_string(),
            entity_name: None,
            id: None,
            filter: None,
            limit: None,
            offset: None,
            order_by: None,
            include: None,
            deliver: FetchDeliver::Rows,
            total: None,
            nearest: None,
            key: None,
            emit: None,
        }
    }

    #[test]
    fn a_fetch_on_a_host_with_no_fetch_handler_fails_typed_and_routes_its_declared_failure() {
        let result = EffectExecutor::server().execute(&fetch_all(), &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("no fetch handler configured"));
        let emit = FetchEmit { success: Some("LOADED".into()), failure: Some("LOAD_FAILED".into()), ..FetchEmit::default() };
        assert_eq!(result.with_declared_routes(&emit).routed_failure().as_deref(), Some("LOAD_FAILED"));
    }

    struct Refusing(FetchError);

    impl FetchHandler for Refusing {
        fn fetch(&self, _entity_type: &str, _query: FetchQuery<'_>, _ctx: &BindingContext) -> Result<FetchPage, FetchError> {
            Err(self.0.clone())
        }
    }

    #[test]
    fn a_handler_that_denies_a_read_completes_the_fetch_denied() {
        let executor = EffectExecutor::server().with_fetch_handler(Arc::new(Refusing(FetchError::Denied("no".into()))));
        let result = executor.execute(&fetch_all(), &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.code, Some(ServerEffectCode::Denied));
    }

    #[test]
    fn control_a_failed_fetch_whose_text_says_denied_carries_no_code() {
        let executor = EffectExecutor::server().with_fetch_handler(Arc::new(Refusing(FetchError::Failed("denied".into()))));
        let result = executor.execute(&fetch_all(), &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.code, None);
    }

    #[test]
    fn control_a_fetch_on_a_host_with_a_fetch_handler_still_succeeds() {
        let store = Arc::new(InMemoryPersistence::new());
        let executor = EffectExecutor::server().with_persistence(store.clone()).with_fetch_handler(store);
        let result = executor.execute(&fetch_all(), &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
    }
}
