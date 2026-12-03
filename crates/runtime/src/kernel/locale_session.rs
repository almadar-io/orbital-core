//! A session's bound locale (G-CROSS-941), the twin of the bound theme: `locale/set` binds one of the program's declared
//! locales to the session, and `@locale` and `i18n/t` for a dispatch in a bound session read it ahead of the request's
//! locale. The kernel the step runs on binds it (`runsOn: any`); a server binding reaches the client in its frames, and
//! the client mirrors it into the same session map. Whether a pick is kept beyond the session is the program's.

use super::step_effects::push_with_completion;
use super::*;
use crate::effects::frame_delta::FrameLocale;
use orbital_core_base::viewer::is_locale_effect;


impl RuntimeKernel {
    pub fn session_locale(&self) -> Option<Arc<str>> {
        self.turn_here().session_locale()
    }

    pub(super) fn run_locale(&self) -> Option<Arc<str>> {
        self.turn_here().run_locale()
    }

    /// `session`'s bound locale as the table holds it now; `None` is the program session.
    pub(super) fn live_locale(&self, session: Option<&Arc<str>>) -> Option<Arc<str>> {
        self.records.locale(&table_key(session.map(|session| &**session))?)
    }

    pub(super) fn mirrored_locale(&self) -> Option<FrameLocale> {
        self.turn_here().mirrored_locale()
    }

    pub(super) fn mirror_locale(&self, locale: &FrameLocale) {
        self.turn_here().mirror_locale(locale)
    }

    pub(super) fn exec_locale(&self, effect: &Effect, ctx: &BindingContext, effect_results: &mut Vec<EffectResult>) {
        self.turn_here().exec_locale(effect, ctx, effect_results)
    }

    pub fn seed_cached_locale(&self, code: &str) -> bool {
        self.turn_here().seed_cached_locale(code)
    }

    pub(super) fn settle_locale(&self, committed: bool) {
        self.turn_here().settle_locale(committed)
    }

    fn locale_set(&self, args: &[Value]) -> Result<String, (&'static str, String)> {
        let (code, if_unbound) = match args {
            [Value::String(code)] => (code.to_string(), false),
            [Value::String(code), Value::Object(options)] => {
                (code.to_string(), matches!(options.get("ifUnbound"), Some(Value::Bool(true))))
            }
            _ => return Err(("invalid", "locale/set takes one locale code string".to_string())),
        };
        if code.is_empty() || !self.i18n.read().locales.iter().any(|declared| *declared == code) {
            return Err(("undeclared-locale", format!("locale/set: `{code}` is not one of the program's `locales`")));
        }
        // `ifUnbound`: a restore (the viewer's kept language on a page's open) never undoes the session's own pick.
        if let Some(bound) = self.session_locale().filter(|_| if_unbound) {
            return Ok(bound.to_string());
        }
        let session = self.session_key().ok_or_else(|| ("reserved-session", "the session this step runs in has a reserved id".to_string()))?;
        *self.scratch().locale_change.write() = Some((session.record().to_string(), Arc::from(code.as_str())));
        Ok(code)
    }
}

impl crate::kernel::Turn<'_> {
    /// The locale this thread's session is bound to; `None` when none is bound and the request's locale applies.
    pub fn session_locale(&self) -> Option<Arc<str>> {
        self.records.locale(&self.session_key()?)
    }

    /// The locale the run this thread drives reads, fixed for its life (EXEC-SEED-1); the session's binding now when no
    /// run is driven here.
    pub(super) fn run_locale(&self) -> Option<Arc<str>> {
        let Some(run) = self.run_identity() else { return self.session_locale() };
        let session = self.thread_session();
        run.fixed_locale(session.as_ref(), || self.live_locale(session.as_ref()))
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
        let Some(session) = self.session_key() else {
            return;
        };
        if let Some(run) = self.run_identity() {
            run.commit_locale(&session, locale.code.as_deref().map(Arc::from));
        }
        self.records.set_locale(&session, locale.code.as_deref().map(Arc::from));
    }

    /// `locale/set code { emit, ifUnbound }`: a code the program declares in `locales` is bound to the session when the
    /// step commits (with `ifUnbound`, only when the session has none yet); any other value answers failure kind
    /// `undeclared-locale` (or `invalid` for a non-string).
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

    /// The locale the browser kept from the last visit, taken before the first paint while this client holds none, so a
    /// page is not painted in another language until the server's first frame (G-CROSS-941). A display value only: the
    /// server's frames replace it, and a code the program does not declare is refused.
    pub fn seed_cached_locale(&self, code: &str) -> bool {
        if !self.effect_executor.environment().is_client() || self.session_locale().is_some() {
            return false;
        }
        if !self.i18n.read().locales.iter().any(|declared| declared == code) {
            return false;
        }
        self.mirror_locale(&FrameLocale { code: Some(code.to_string()) });
        true
    }

    /// End the step: its locale binding takes hold when `committed`, and is dropped otherwise.
    pub(super) fn settle_locale(&self, committed: bool) {
        let change = self.scratch().locale_change.write().take();
        if let (true, Some((session, code))) = (committed, change) {
            let Ok(session) = SessionKey::from_record(&session) else {
                return;
            };
            if let Some(run) = self.run_identity() {
                run.commit_locale(&session, Some(Arc::clone(&code)));
            }
            self.records.set_locale(&session, Some(code));
        }
    }
}

fn locale_payload<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}
