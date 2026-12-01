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
        let mut locales = self.sessions.locales.write();
        match &locale.code {
            Some(code) => locales.insert(session, Arc::from(code.as_str())),
            None => locales.remove(&session),
        };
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
        let change = self.step.locale_change.write().take();
        if let (true, Some((session, code))) = (committed, change) {
            self.sessions.locales.write().insert(session, code);
        }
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
        *self.step.locale_change.write() = Some((self.locale_session_key().to_string(), Arc::from(code.as_str())));
        Ok(code)
    }
}

fn locale_payload<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}
