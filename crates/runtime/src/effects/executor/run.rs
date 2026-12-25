//! Running effects: routing one effect, and the effects that need no store (emit, set, render, navigate, spawn, log, service calls, custom).

use super::*;

fn asks_hops(args: &[Value]) -> bool {
    args.first().and_then(|o| o.get_path("hops")).as_deref().and_then(Value::as_bool) == Some(true)
}

impl EffectExecutor {
    /// Execute an effect: through the handlers as the step `ctx` belongs to sees the host, when it belongs to one.
    pub fn execute(&self, effect: &Effect, ctx: &BindingContext) -> EffectResult {
        match &ctx.step_role().ledger {
            Some(step) => self.in_step(step.as_ref()).run_effect(effect, ctx),
            None => self.run_effect(effect, ctx),
        }
    }

    fn program_sites(&self) -> Arc<std::collections::BTreeMap<String, RunsOn>> {
        self.operator_sites.as_ref().map(|sites| sites.read()).unwrap_or_default()
    }

    pub(super) fn run_effect(&self, effect: &Effect, ctx: &BindingContext) -> EffectResult {
        let _span = tracing::trace_span!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, "effect", op = effect.operator()).entered();
        if let Effect::Custom { name, args, .. } = effect {
            if orbital_core_base::runs_on::is_trace_subscription(name, args) {
                let client = self.environment.is_client();
                match self.trace_site(args) {
                    Err(reason) => return EffectResult::failed(effect.clone(), &reason),
                    // Refused here, not in `trace_site`: a host replaying the step still reads its site as the browser's.
                    Ok(RunsOn::Client) if asks_hops(args) => {
                        return EffectResult::failed(
                            effect.clone(),
                            "program/live trace: the traits it observes run in the browser, which serves no hops; `hops: true` observes server traits or none",
                        )
                    }
                    Ok(RunsOn::Client) if client => return self.ask_client_host(effect.clone()),
                    Ok(RunsOn::Client) => {
                        return EffectResult::failed(
                            effect.clone(),
                            "program/live trace: the traits it observes run in the browser; open it from a client-run trait (EXEC-DIST-14)",
                        )
                    }
                    Ok(_) if client => return self.delegate_to_server(effect.clone()),
                    Ok(_) => {}
                }
            }
        }
        if self.environment.is_client() {
            if let Effect::CancelCall { key } = effect {
                if let Some(held) = self.host_held_streams(key) {
                    return held;
                }
            }
        }
        if self.environment.is_client()
            && !matches!(effect, Effect::Custom { .. })
            && orbital_core_base::runs_on::runs_on_known(effect.operator(), &self.program_sites()).unwrap_or(RunsOn::Any) == RunsOn::Server
        {
            return self.delegate_to_server(effect.clone());
        }
        if !self.environment.is_client() && self.asks_viewer.load(std::sync::atomic::Ordering::SeqCst) {
            if let Effect::Custom { name, .. } = effect {
                if orbital_core_base::runs_on::runs_on_known(name, &self.program_sites()) == Some(RunsOn::Client)
                    && !orbital_core_base::runs_on::is_identity_ask(name)
                {
                    return self.ask_client_host(effect.clone());
                }
            }
        }
        if self.environment.is_client() && matches!(effect, Effect::Custom { .. }) {
            match orbital_core_base::runs_on::runs_on_known(effect.operator(), &self.program_sites()) {
                Some(RunsOn::Server) => return self.delegate_to_server(effect.clone()),
                Some(RunsOn::Client) => return self.ask_client_host(effect.clone()),
                Some(RunsOn::Any) => {}
                None => {
                    let reason = format!(
                        "{} cannot be placed: neither an operator table nor the program's operatorSites places it; recompile the client program",
                        effect.operator()
                    );
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, op = effect.operator(), "{reason}");
                    return EffectResult::failed(effect.clone(), &reason);
                }
            }
        }
        match effect {
            Effect::Emit { event, payload } => self.do_emit(event, payload),
            Effect::Set { path, value } => self.do_set(path, value, ctx),
            Effect::Persist {
                operation,
                entity_type,
                data,
                id,
                emit: _,
                guard,
                before,
            } => self.do_persist(
                PersistArgs { operation: *operation, entity_type, data, id: id.as_deref(), guard: guard.as_ref(), before: *before },
                ctx,
            ),
            Effect::PersistBatch { ops, emit: _, targets } => self.do_persist_batch(ops, targets.as_deref(), ctx),
            Effect::Fetch {
                entity_type,
                entity_name: _,
                id,
                filter,
                limit,
                offset,
                order_by,
                include,
                deliver,
                total,
                nearest,
                key: _,
                emit: _,
            } => self.do_fetch(
                FetchArgs {
                    entity_type,
                    id: id.as_ref(),
                    filter: filter.as_ref(),
                    limit: limit.as_ref(),
                    offset: offset.as_ref(),
                    order_by: order_by.as_ref(),
                    include: include.as_ref(),
                    deliver: *deliver,
                    total_mode: total.unwrap_or(RowTotalMode::Exact),
                    nearest: nearest.as_ref(),
                },
                ctx,
            ),
            Effect::CallService {
                service,
                method,
                args,
                key,
                ..
            } => match key.as_ref().map(call_key_text).transpose() {
                Ok(key) => self.do_call_service(service, method, args, key, ctx),
                Err(error) => EffectResult::failed(effect.clone(), &error.to_string()),
            },
            Effect::CancelCall { key } => self.do_cancel_call(key),
            Effect::RandomBytes { .. }
            | Effect::Os { .. }
            | Effect::CredentialStatus { .. }
            | Effect::CredentialForget { .. }
            | Effect::CredentialConnect { .. }
            | Effect::CredentialAdmin { .. }
            | Effect::AccessCheck { .. } => {
                EffectResult::noop(effect.clone(), "host effects are run by the kernel, which owns its host I/O")
            }
            Effect::BrowserPageFacts { .. }
            | Effect::BrowserPrompt { .. }
            | Effect::BrowserEmbed { .. }
            | Effect::BrowserTab { .. } => {
                EffectResult::noop(effect.clone(), "browser host effects are run by the kernel, which owns its host I/O")
            }
            Effect::RenderUi { slot, content } => self.do_render_ui(slot, content),
            Effect::Navigate {
                path,
                params,
                options,
            } => self.do_navigate(path, params.as_ref(), options.clone()),
            Effect::NavigateBack => self.do_navigate_back(),
            Effect::Spawn { entity_type, props } => self.do_spawn(entity_type, props),
            Effect::Despawn { entity_id } => self.do_despawn(entity_id),
            Effect::Log {
                level,
                message,
                data,
            } => self.do_log(*level, message, data.as_ref()),
            Effect::Custom { name, args, .. } => self.do_custom(name, args),
        }
    }

    /// Execute multiple effects from S-expressions
    pub fn execute_all(
        &self,
        effects: &[SExpression],
        ctx: &BindingContext,
    ) -> Result<Vec<EffectResult>, orbital_core_base::language_data::LanguageDataError> {
        let mut results = Vec::new();
        for expr in effects {
            if let Some(effect) = orbital_core_base::effect_types::parse_effect(expr)? {
                results.push(self.execute(&effect, ctx));
            }
        }
        Ok(results)
    }

    // ========================================================================
    // Effect Handlers
    // ========================================================================

    /// A `runsOn: server` effect on a client host: hand it to the delegate, or report it skipped.
    pub(super) fn delegate_to_server(&self, effect: Effect) -> EffectResult {
        if let Some(delegate) = &self.delegate {
            return match delegate.delegate(&effect, RuntimeEnvironment::Server) {
                Ok(()) => EffectResult::delegated(effect, RuntimeEnvironment::Server),
                Err(e) => EffectResult::failed(effect, &e),
            };
        }
        let reason = format!("{} is server-only", effect.operator());
        EffectResult::noop(effect, &reason)
    }

    /// Where a trace subscription runs (EXEC-DIST-14): on the client when every trait it names is client-run, on the
    /// server when every one is server-awaited; a mix, an empty list or a name no trait has is refused by name.
    /// `hops: true` with no `traits` observes no trait: its host is the server.
    pub(crate) fn trace_site(&self, args: &[Value]) -> Result<RunsOn, String> {
        let option = |name: &str| args.first().and_then(|o| o.get_path(name));
        let traits = option("traits");
        if traits.is_none() && asks_hops(args) {
            return Ok(RunsOn::Server);
        }
        let modes = self
            .trait_modes
            .as_ref()
            .ok_or("program/live trace: this kernel has no trait table to place it by")?;
        let names: Vec<&str> = match traits.as_deref() {
            Some(Value::Array(items)) => items.as_boxed().unwrap_or(&[]).iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if names.is_empty() {
            return Err("program/live trace: name the traits it observes in `traits`".to_string());
        }
        let mut client = Vec::new();
        let mut server = Vec::new();
        for name in &names {
            match modes(name) {
                None => return Err(format!("program/live trace: `{name}` is not a registered trait")),
                Some(mode) if mode.steps_in_browser() => client.push(*name),
                Some(_) => server.push(*name),
            }
        }
        match (client.is_empty(), server.is_empty()) {
            (false, true) => Ok(RunsOn::Client),
            (true, false) => Ok(RunsOn::Server),
            _ => Err(format!(
                "program/live trace: {} run in the browser and {} on the server; one subscription observes one site",
                client.join(", "),
                server.join(", ")
            )),
        }
    }

    /// A `cancel-call` on a client of the trace streams its host holds: handed to the host as a `host-ask`. `None`
    /// when the key names none of them (the call is the server's); a mix of held and server keys is refused.
    fn host_held_streams(&self, key: &Value) -> Option<EffectResult> {
        let keys: Vec<&str> = match key {
            Value::String(only) => vec![only.as_str()],
            Value::Array(named) => named.as_boxed().unwrap_or(&[]).iter().filter_map(Value::as_str).collect(),
            _ => return None,
        };
        let mut held = self.host_streams.lock();
        let ours = keys.iter().filter(|k| held.contains(**k)).count();
        if ours == 0 {
            return None;
        }
        let effect = Effect::CancelCall { key: key.clone() };
        if ours != keys.len() {
            return Some(EffectResult::failed(effect, "cancel-call: these keys mix trace streams the browser holds with calls the server holds; cancel them apart"));
        }
        for k in keys {
            held.remove(k);
        }
        Some(EffectResult::host_asked(effect))
    }

    /// A generic `host/ask` checked against its declared contract (EXEC-DIST-13b) and carrying the contract's reply shape
    /// as a third argument, which its completion hands the host's route; `Ok(None)`: any other effect, unchanged. `Err` is the refusal.
    fn with_declared_reply(&self, effect: &Effect) -> Result<Option<Effect>, String> {
        let Effect::Custom { name, args, key, emit } = effect else { return Ok(None) };
        if name != crate::host_contract::HOST_ASK_OPERATOR {
            return Ok(None);
        }
        let Some(check) = &self.host_contracts else {
            return Err("host/ask: this kernel holds no host contracts".to_string());
        };
        match check(args) {
            Ok(reply) => {
                let mut carried = args.iter().take(2).cloned().collect::<Vec<_>>();
                carried.push(orbital_core_base::value::Value::string(reply));
                Ok(Some(Effect::Custom { name: name.clone(), args: carried, key: key.clone(), emit: emit.clone() }))
            }
            Err(reason) => Err(reason),
        }
    }

    /// A `runsOn: client` host-port effect on a client: the dispatch hands it to the client host as a `host-ask`
    /// client effect, which answers it. The host's answer is no part of this dispatch, so an effect that routes a
    /// completion (`emit`, a key) has nowhere to deliver it and fails by name.
    pub(super) fn ask_client_host(&self, effect: Effect) -> EffectResult {
        let effect = match self.with_declared_reply(&effect) {
            Ok(carried) => carried.unwrap_or(effect),
            Err(reason) => return EffectResult::failed(effect, &reason),
        };
        if let Effect::Custom { name, args, .. } = &effect {
            if name == "program/host-ask" {
                if let Err(reason) = orbital_core_base::host_ask::relayed(args.first(), &self.program_sites()) {
                    return EffectResult::failed(effect.clone(), &reason);
                }
            }
        }
        if let Effect::Custom { name, args, key, emit } = &effect {
            if orbital_core_base::runs_on::is_trace_subscription(name, args) {
                let key = key.as_ref().and_then(Value::as_str).filter(|k| !k.is_empty());
                let streamed = emit.as_ref().is_some_and(|e| e.on_message.is_some());
                return match key {
                    Some(key) if streamed => {
                        self.host_streams.lock().insert(key.to_string());
                        EffectResult::host_asked(effect)
                    }
                    _ => EffectResult::failed(effect, "program/live trace streams to its onMessage route: give it a key and an onMessage route"),
                };
            }
            let declares_events = orbital_core_base::language::registry::lookup_operator(name)
                .ok()
                .flatten()
                .and_then(|op| op.effect.as_ref())
                .is_some_and(|e| e.events.is_some());
            if declares_events && emit.as_ref().is_some_and(|e| e.on_message.is_some()) {
                let key = key.as_ref().and_then(Value::as_str).filter(|k| !k.is_empty());
                return match key {
                    Some(_) if emit.as_ref().is_some_and(|e| e.cancelled.is_some()) => {
                        EffectResult::failed(effect.clone(), &format!("{name} streams from the client host, which ends a stream by cancel-call on its key: declare no emit.cancelled"))
                    }
                    Some(key) => {
                        self.host_streams.lock().insert(key.to_string());
                        EffectResult::host_asked(effect)
                    }
                    None => EffectResult::failed(effect.clone(), &format!("{name} streams to its onMessage route from the client host: give it a key, which cancel-call ends it by")),
                };
            }
            let routed = emit.as_ref().is_some_and(|e| e.success.is_some() || e.failure.is_some());
            let declares_cancelled = orbital_core_base::language::registry::lookup_operator(name)
                .ok()
                .flatten()
                .and_then(|op| op.effect.as_ref())
                .is_some_and(|e| e.cancelled);
            let reason = if emit.as_ref().is_some_and(|e| (e.cancelled.is_some() && !declares_cancelled) || e.on_message.is_some()) {
                Some(format!("{name} runs on the client host, which answers a host ask once and cannot cancel or stream it: declare only emit.success and emit.failure"))
            } else if key.is_some() && !routed {
                Some(format!("{name} runs on the client host: a key names a completion, so declare emit.success or emit.failure"))
            } else if key.as_ref().is_some_and(|k| k.as_str().is_none_or(str::is_empty)) {
                Some(format!("{name}: the key must be one non-empty text"))
            } else {
                None
            };
            if let Some(reason) = reason {
                return EffectResult::failed(effect, &reason);
            }
        }
        EffectResult::host_asked(effect)
    }

    pub(super) fn do_emit(&self, event: &str, payload: &Value) -> EffectResult {
        let effect = Effect::Emit {
            event: event.to_string(),
            payload: payload.clone(),
        };

        EffectResult::noop(effect, "an emit is delivered by the kernel's cascade, not by the executor")
    }

    pub(super) fn do_set(&self, path: &orbital_core_base::value::Shared<String>, value: &Value, _ctx: &BindingContext) -> EffectResult {
        let effect = Effect::Set {
            path: path.clone(),
            value: value.clone(),
        };

        // Set works in both environments (modifies context)
        // In practice, the state machine manager handles this
        debug!(path = path.as_str(), "Set effect (handled by state machine)");
        EffectResult::executed(effect)
    }

    pub(super) fn do_call_service(
        &self,
        service: &str,
        method: &str,
        args: &Value,
        key: Option<&str>,
        ctx: &BindingContext,
    ) -> EffectResult {
        let effect = Effect::CallService {
            service: service.to_string(),
            method: method.to_string(),
            args: args.clone(),
            key: key.map(Value::from),
            emit: None,
        };

        if let Some(handler) = &self.service_handler {
            match handler.call(
                service,
                method,
                args,
                key,
                ServiceCaller::of_user(&ctx.user).as_ref(),
            ) {
                Ok(value) => EffectResult::executed_with_value(effect, value),
                Err(e) => EffectResult::failed(effect, &e),
            }
        } else {
            // Nobody answers the call: a failure, so the caller's failure route runs instead of waiting forever.
            EffectResult::failed(effect, "no service handler configured")
        }
    }

    pub(super) fn do_cancel_call(&self, key: &Value) -> EffectResult {
        let effect = Effect::CancelCall { key: key.clone() };

        let keys: Vec<&str> = match key {
            Value::String(only) => vec![only.as_str()],
            Value::Array(named) => {
                let Some(named_keys) = named.as_boxed_or_empty() else {
                    let first = named.view().get(0).map(|item| item.to_string_value()).unwrap_or_default();
                    return EffectResult::failed(effect, &format!("cancel-call: key resolved to {first}"));
                };
                let mut keys = Vec::with_capacity(named_keys.len());
                for each in named_keys {
                    match each {
                        Value::String(text) => keys.push(text.as_str()),
                        other => {
                            return EffectResult::failed(
                                effect,
                                &format!("cancel-call: key resolved to {}", other.to_string_value()),
                            )
                        }
                    }
                }
                keys
            }
            other => {
                return EffectResult::failed(
                    effect,
                    &format!("cancel-call: key resolved to {}", other.to_string_value()),
                )
            }
        };

        if let Some(handler) = self.service_handler.as_ref().or(self.call_canceller.as_ref()) {
            for each in keys {
                if let Err(e) = handler.cancel(each) {
                    return EffectResult::failed(effect, &e);
                }
            }
            EffectResult::executed(effect)
        } else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, "cancel-call effect failed: no service handler configured");
            EffectResult::failed(effect, "no service handler configured")
        }
    }

    pub(super) fn do_render_ui(&self, slot: &str, content: &Value) -> EffectResult {
        let effect = Effect::RenderUi {
            slot: slot.to_string(),
            content: content.clone(),
        };

        // Render is client-only
        if self.environment.is_server() {
            return EffectResult::noop(effect, "render-ui is client-only");
        }

        EffectResult::noop(effect, "render-ui reaches the client as a client effect of the step's response")
    }

    pub(super) fn do_navigate(
        &self,
        path: &Value,
        params: Option<&ValueMap>,
        options: Option<orbital_core_base::effect_types::NavigateOperands>,
    ) -> EffectResult {
        let effect = Effect::Navigate {
            path: path.clone(),
            params: params.cloned(),
            options,
        };

        // Navigate is client-only
        if self.environment.is_server() {
            return EffectResult::noop(effect, "navigate is client-only");
        }

        EffectResult::noop(effect, "navigate reaches the client as a client effect of the step's response")
    }

    pub(super) fn do_navigate_back(&self) -> EffectResult {
        let effect = Effect::NavigateBack;

        // Navigate-back is client-only, like navigate
        if self.environment.is_server() {
            return EffectResult::noop(effect, "navigate-back is client-only");
        }

        EffectResult::noop(effect, "navigate-back reaches the client as a client effect of the step's response")
    }

    pub(super) fn do_spawn(&self, entity_type: &str, props: &Value) -> EffectResult {
        let effect = Effect::Spawn {
            entity_type: entity_type.to_string(),
            props: props.clone(),
        };

        // Spawn is client/game only
        if self.environment.is_server() {
            return EffectResult::noop(effect, "spawn is client-only");
        }

        EffectResult::failed(effect, "no host runs spawn")
    }

    pub(super) fn do_despawn(&self, entity_id: &Value) -> EffectResult {
        let effect = Effect::Despawn {
            entity_id: entity_id.clone(),
        };

        // Despawn is client/game only
        if self.environment.is_server() {
            return EffectResult::noop(effect, "despawn is client-only");
        }

        EffectResult::failed(effect, "no host runs despawn")
    }

    pub(super) fn do_log(&self, level: LogLevel, message: &Value, data: Option<&Value>) -> EffectResult {
        let effect = Effect::Log {
            level,
            message: message.clone(),
            data: data.cloned(),
        };

        // Log works in both environments; a program's `(log …)` lines share one namespace.
        use orbital_core_base::logging::ns::PROGRAM;
        let message = message.to_string_value();
        match level {
            LogLevel::Debug => debug!(target: PROGRAM, data = ?data, "{message}"),
            LogLevel::Info => info!(target: PROGRAM, data = ?data, "{message}"),
            LogLevel::Warn => warn!(target: PROGRAM, data = ?data, "{message}"),
            LogLevel::Error => error!(target: PROGRAM, data = ?data, "{message}"),
        }

        EffectResult::executed(effect)
    }

    pub(super) fn do_custom(&self, name: &str, args: &[Value]) -> EffectResult {
        let effect = Effect::Custom {
            name: name.to_string(),
            args: args.to_vec(),
            key: None,
            emit: None,
        };

        if orbital_core_base::ir::effects::is_substrate_operator(name) {
            if let Some(handler) = &self.substrate_handler {
                return match handler.run(name, args) {
                    Ok(value) => EffectResult::executed_with_value(effect, value),
                    Err(failure) => {
                        let mut result = EffectResult::failed(effect, &failure.message);
                        if !failure.errors.is_empty() {
                            result.return_value = Some(Value::array(failure.errors));
                        }
                        result
                    }
                };
            }
            if self.environment.is_server() {
                let failure = crate::agent_ports::no_host_failure(format!("no substrate host configured for {name}"));
                let mut result = EffectResult::failed(effect, &failure.message);
                result.return_value = Some(Value::array(failure.errors));
                return result;
            }
            return EffectResult::noop(effect, "substrate operators run on the server leg");
        }

        let reason = format!("no executor for effect `{name}` on this host");
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, op = name, "{reason}");
        let failure = crate::agent_ports::no_host_failure(reason);
        let mut result = EffectResult::failed(effect, &failure.message);
        result.return_value = Some(Value::array(failure.errors));
        result
    }
}

#[cfg(test)]
mod no_handler_tests {
    use super::*;

    struct Canceller;

    impl ServiceHandler for Canceller {
        fn call(&self, _: &str, _: &str, _: &Value, _: Option<&str>, _: Option<&ServiceCaller>) -> Result<Value, String> {
            Ok(Value::Null)
        }

        fn cancel(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_cancel_call_on_a_host_with_no_service_handler_fails_typed_instead_of_doing_nothing() {
        let result = EffectExecutor::server().execute(&Effect::CancelCall { key: "k".into() }, &BindingContext::new());
        assert!(result.is_failed(), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("no service handler configured"));
    }

    #[test]
    fn a_spawn_or_despawn_on_a_client_fails_typed_because_no_host_runs_them() {
        let spawn = Effect::Spawn { entity_type: "Enemy".to_string(), props: Value::Null };
        let despawn = Effect::Despawn { entity_id: Value::string("e1") };
        for effect in [spawn, despawn] {
            let result = EffectExecutor::client().execute(&effect, &BindingContext::new());
            assert!(result.is_failed(), "{result:?}");
            assert!(result.error.as_deref().is_some_and(|e| e.starts_with("no host runs ")), "{result:?}");
        }
    }

    #[test]
    fn a_client_render_ui_and_navigate_are_carried_as_client_effects_not_run_by_the_executor() {
        let render = Effect::RenderUi { slot: "main".to_string(), content: Value::Null };
        let navigate = Effect::Navigate { path: Value::string("/a"), params: None, options: None };
        for effect in [render, navigate, Effect::NavigateBack] {
            let result = EffectExecutor::client().execute(&effect, &BindingContext::new());
            assert!(result.is_noop(), "{result:?}");
            assert!(format!("{:?}", result.outcome).contains("client effect"), "{result:?}");
        }
    }

    #[test]
    fn control_a_spawn_on_a_server_stays_a_client_only_noop() {
        let spawn = Effect::Spawn { entity_type: "Enemy".to_string(), props: Value::Null };
        let result = EffectExecutor::server().execute(&spawn, &BindingContext::new());
        assert!(result.is_noop(), "{result:?}");
    }

    #[test]
    fn control_a_cancel_call_on_a_host_with_a_service_handler_still_succeeds() {
        let executor = EffectExecutor::server().with_service_handler(Arc::new(Canceller));
        let result = executor.execute(&Effect::CancelCall { key: "k".into() }, &BindingContext::new());
        assert!(result.is_executed(), "{result:?}");
    }
}
