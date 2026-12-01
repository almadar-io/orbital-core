//! A session's bound locale (G-CROSS-941), the twin of the bound theme: `locale/set` binds one of the program's declared
//! locales to the session, and `@locale` and `i18n/t` for a dispatch in a bound session read it ahead of the request's
//! locale. The kernel the step runs on binds it (`runsOn: any`); a server binding reaches the client in its frames, and
//! the client mirrors it into the same session map. Whether a pick is kept beyond the session is the program's.

use super::step_effects::push_with_completion;
use super::*;
use crate::effects::frame_delta::FrameLocale;
use orbital_core_base::viewer::is_locale_effect;

/// The session key of the program session (ticks, boot, hooks).
const PROGRAM_SESSION: &str = "";

impl RuntimeKernel {
    fn locale_session_key(&self) -> Arc<str> {
        self.thread_session().unwrap_or_else(|| Arc::from(PROGRAM_SESSION))
    }

    /// The locale this thread's session is bound to; `None` when none is bound and the request's locale applies.
    pub fn session_locale(&self) -> Option<Arc<str>> {
        self.sessions.locales.read().get(&*self.locale_session_key()).cloned()
    }

    /// The locale the run this thread drives reads, fixed for its life (EXEC-SEED-1); the session's binding now when no
    /// run is driven here.
    pub(super) fn run_locale(&self) -> Option<Arc<str>> {
        let Some(run) = self.run_identity() else { return self.session_locale() };
        let session = self.thread_session();
        run.fixed_locale(session.as_ref(), || self.live_locale(session.as_ref()))
    }

    /// `session`'s bound locale as the table holds it now; `None` is the program session.
    pub(super) fn live_locale(&self, session: Option<&Arc<str>>) -> Option<Arc<str>> {
        self.sessions.locales.read().get(session.map_or(PROGRAM_SESSION, |session| &**session)).cloned()
    }

    /// The locale a response's frame delta carries to the client; `None` on a client kernel (it mirrors, never owns).
    pub(super) fn mirrored_locale(&self) -> Option<FrameLocale> {
        if self.effect_executor.environment().is_client() {
            return None;
        }
        Some(FrameLocale { code: self.session_locale().map(|code| code.to_string()) })
    }

    /// A client kernel takes the server's bound locale as its own.
    pub(super) fn mirror_locale(&self, locale: &FrameLocale) {
        let session = self.locale_session_key().to_string();
        if let Some(run) = self.run_identity() {
            run.commit_locale(&session, locale.code.as_deref().map(Arc::from));
        }
        let mut locales = self.sessions.locales.write();
        match &locale.code {
            Some(code) => locales.insert(session, Arc::from(code.as_str())),
            None => locales.remove(&session),
        };
    }

    /// `locale/set code { emit }`: a code the program declares in `locales` is bound to the session when the step
    /// commits; any other value answers failure kind `undeclared-locale` (or `invalid` for a non-string).
    pub(super) fn exec_locale(&self, effect: &Effect, ctx: &BindingContext, effect_results: &mut Vec<EffectResult>) {
        let Effect::Custom { name, emit, .. } = effect else {
            return;
        };
        debug_assert!(is_locale_effect(name));
        let Some(resolved) = resolved_custom_or_failed(effect, ctx, effect_results) else {
            return;
        };
        let Effect::Custom { args, .. } = &resolved else {
            return;
        };
        let routes = emit.clone().unwrap_or_default();
        let (result, completion) = match self.locale_set(args) {
            Ok(code) => {
                let payload = locale_payload([("locale", Value::string(code))]);
                let completion = routes.success.clone().map(|event| EffectResult::executed(Effect::Emit { event, payload }));
                (EffectResult::executed(effect.clone()), completion)
            }
            Err((kind, error)) => {
                tracing::error!(site = %self.effect_site(), effect = %name, kind, error = %error, "kernel: locale effect refused");
                let payload = locale_payload([("error", Value::string(error.as_str())), ("kind", Value::string(kind))]);
                let completion = routes.failure.clone().map(|event| EffectResult::executed(Effect::Emit { event, payload }));
                (EffectResult::failed(effect.clone(), &error), completion)
            }
        };
        push_with_completion(effect_results, result, completion);
    }

    /// End the step: its locale binding takes hold when `committed`, and is dropped otherwise.
    pub(super) fn settle_locale(&self, committed: bool) {
        let change = self.step.locale_change.write().take();
        if let (true, Some((session, code))) = (committed, change) {
            if let Some(run) = self.run_identity() {
                run.commit_locale(&session, Some(Arc::clone(&code)));
            }
            self.sessions.locales.write().insert(session, code);
        }
    }

    fn locale_set(&self, args: &[Value]) -> Result<String, (&'static str, String)> {
        let code = match args {
            [Value::String(code)] => code.to_string(),
            _ => return Err(("invalid", "locale/set takes one locale code string".to_string())),
        };
        if code.is_empty() || !self.i18n.read().locales.iter().any(|declared| *declared == code) {
            return Err(("undeclared-locale", format!("locale/set: `{code}` is not one of the program's `locales`")));
        }
        *self.step.locale_change.write() = Some((self.locale_session_key().to_string(), Arc::from(code.as_str())));
        Ok(code)
    }
}

fn locale_payload<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}
