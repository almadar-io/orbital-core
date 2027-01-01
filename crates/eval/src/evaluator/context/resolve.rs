//! Resolving bindings and values against a `BindingContext`.

use super::*;
use std::borrow::Cow;

/// The fixed roots of a binding; every other root names a local.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    Now,
    Entity,
    Payload,
    State,
    Config,
    User,
    CurrentTheme,
    Pages,
    Locale,
    Event,
    CallsitePayload,
    PrevEvents,
    PrevStates,
    FromState,
    ToState,
    Local,
}

/// Whether `@name` reads the context, whatever locals or parameters are called.
pub(crate) fn names_a_root(name: &str) -> bool {
    Root::of(name) != Root::Local
}

impl Root {
    fn of(name: &str) -> Self {
        match name {
            "now" => Root::Now,
            "entity" => Root::Entity,
            "payload" => Root::Payload,
            "state" => Root::State,
            "config" => Root::Config,
            "user" => Root::User,
            "currentTheme" => Root::CurrentTheme,
            "pages" => Root::Pages,
            "locale" => Root::Locale,
            "event" => Root::Event,
            "callsitePayload" => Root::CallsitePayload,
            "prevEvents" => Root::PrevEvents,
            "prevStates" => Root::PrevStates,
            "fromState" => Root::FromState,
            "toState" => Root::ToState,
            _ => Root::Local,
        }
    }

    /// Whether what the root names may hold an entity's row; a row a trait was composed over reaches its config.
    fn may_hold_rows(self) -> bool {
        match self {
            Root::Entity | Root::Payload | Root::Event | Root::CallsitePayload | Root::Config | Root::PrevEvents | Root::Local => true,
            Root::Now | Root::State | Root::User | Root::CurrentTheme | Root::Pages | Root::Locale | Root::PrevStates | Root::FromState | Root::ToState => false,
        }
    }
}

/// Whether `binding`, its sigil taken off, reads a root that may hold an entity's row.
pub fn binding_may_hold_rows(binding: &str) -> bool {
    Root::of(binding.split(['.', '[']).next().unwrap_or(binding)).may_hold_rows()
}

/// The text of a binding path after its root, as written or with its segments already split.
#[derive(Clone, Copy)]
enum Rest<'a> {
    Text(&'a str),
    Split(&'a str, &'a [std::borrow::Cow<'static, str>]),
}

impl<'a> Rest<'a> {
    fn text(self) -> &'a str {
        match self {
            Rest::Text(text) | Rest::Split(text, _) => text,
        }
    }

    fn walk_owned(self, from: &Value) -> Option<Value> {
        match self {
            Rest::Text(text) => from.get_path_owned(text),
            Rest::Split(_, segments) => from.get_segments_owned(segments),
        }
    }

    fn walk_owned_through_quotes(self, from: &Value) -> Option<Value> {
        match self {
            Rest::Text(text) => from.get_path_owned_through_quotes(text),
            Rest::Split(_, segments) => from.get_segments_owned_through_quotes(segments),
        }
    }

    fn walk_borrowed(self, from: &Value) -> Option<Cow<'_, Value>> {
        match self {
            Rest::Text(text) => from.get_path(text),
            Rest::Split(_, segments) => from.get_segments(segments),
        }
    }

    fn entity_owned(self, entity: &SharedEntity) -> Option<Value> {
        match self {
            Rest::Text(text) => entity.get_path_owned(text),
            Rest::Split(_, segments) => entity.get_segments_owned(segments),
        }
    }

    fn entity_borrowed(self, entity: &SharedEntity) -> Option<Cow<'_, Value>> {
        match self {
            Rest::Text(text) => entity.get_path(text),
            Rest::Split(_, segments) => entity.get_segments(segments),
        }
    }
}

/// A binding path (`payload.a.b`, no `@`) split once: its root, the text after the root, and that text's segments.
pub(crate) struct BindingPath {
    root: Root,
    name: String,
    rest: Option<String>,
    segments: Vec<std::borrow::Cow<'static, str>>,
}

impl BindingPath {
    pub(crate) fn parse(path: &str) -> Self {
        let (name, rest) = split_root(path);
        let segments = rest
            .map(|rest| {
                orbital_core_base::value::path_segments(rest)
                    .map(|part| std::borrow::Cow::Owned(part.into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            root: Root::of(name),
            name: name.to_owned(),
            rest: rest.map(str::to_owned),
            segments,
        }
    }

    fn rest(&self) -> Option<Rest<'_>> {
        self.rest.as_deref().map(|text| Rest::Split(text, &self.segments))
    }
}

fn split_root(path: &str) -> (&str, Option<&str>) {
    match path.find('.') {
        Some(idx) => (&path[..idx], Some(&path[idx + 1..])),
        None => (path, None),
    }
}

impl BindingContext {
    /// Resolve a binding path (e.g., "payload.data.email")
    ///
    /// Returns the value at the specified path, or None if not found.
    pub fn resolve(&self, path: &str) -> Option<Value> {
        let (name, rest) = split_root(path);
        self.resolve_rooted(Root::of(name), name, rest.map(Rest::Text))
    }

    /// [`Self::resolve_binding`] of the binding text `binding`, whose path is split once per allocation of the text.
    pub fn resolve_binding_shared(&self, binding: &Shared<String>) -> Option<Value> {
        if !binding.starts_with('@') {
            return None;
        }
        let path = self.program_memo().binding_path(binding);
        self.resolve_rooted(path.root, &path.name, path.rest())
    }

    /// [`Self::resolve_borrowed`] of the binding text `binding` (with its `@`), split once per allocation of the text.
    pub fn resolve_borrowed_shared(&self, binding: &Shared<String>) -> Option<Cow<'_, Value>> {
        if !binding.starts_with('@') {
            return None;
        }
        let path = self.program_memo().binding_path(binding);
        self.resolve_rooted_borrowed(path.root, &path.name, path.rest())
    }

    /// [`Self::resolve`] by reference, for a reader that needs part of the bound value: `None` for `@now`, the
    /// dispatch logs and states (computed, not held), and for a path the borrowed walk cannot finish (a virtual
    /// `length`/`count`), where the caller reads the owned value as [`Self::resolve`] gives it.
    pub fn resolve_borrowed(&self, path: &str) -> Option<Cow<'_, Value>> {
        let (name, rest) = split_root(path);
        self.resolve_rooted_borrowed(Root::of(name), name, rest.map(Rest::Text))
    }

    fn resolve_rooted(&self, root: Root, name: &str, rest: Option<Rest<'_>>) -> Option<Value> {
        let held = |state: Option<&str>| Some(state.map_or(Value::Null, |state| Value::string(state.to_owned())));
        let root_value = match root {
            // @now is an ISO-8601 instant, the same text `time/now` answers.
            Root::Now if rest.is_none() => {
                return crate::evaluator::operators::system::instant_value(self.now_millis()).ok()
            }
            Root::Entity => {
                return match rest {
                    Some(rest) => rest.entity_owned(&self.entity),
                    None => Some(self.entity.to_value()),
                }
            }
            Root::Payload => &self.payload,
            Root::State => &self.state,
            Root::Config => &self.config,
            Root::User if rest.map(Rest::text) != Some("id") && self.viewer_unread() => return None,
            Root::User => &self.user,
            Root::CurrentTheme => &self.current_theme,
            Root::Pages if self.pages.is_null() => return None,
            Root::Pages => &self.pages,
            Root::Locale => &self.locale,
            Root::Event => &self.event,
            Root::CallsitePayload => &self.callsite_payload,
            Root::PrevEvents if rest.is_none() => {
                return Some(Value::Array(self.prev_events.iter().map(|d| Value::clone(d)).collect()))
            }
            Root::PrevStates if rest.is_none() => {
                return Some(Value::Array(self.prev_states.iter().cloned().map(Value::string).collect()))
            }
            Root::FromState if rest.is_none() => return held(self.from_state.as_deref()),
            Root::ToState if rest.is_none() => return held(self.to_state.as_deref()),
            // Check locals, then the scope's read-once local
            _ => match self.locals.get(name) {
                Some(local) => local,
                None => return self.read_linear(name, rest.map(Rest::text)),
            },
        };

        // If there's a rest path, traverse it (owned walk so array `length`/
        // `count` resolve — `@payload.data.length`).
        match rest {
            Some(rest) if root == Root::Config => rest.walk_owned_through_quotes(root_value),
            Some(rest) => rest.walk_owned(root_value),
            None => Some(root_value.clone()),
        }
    }

    fn resolve_rooted_borrowed(&self, root: Root, name: &str, rest: Option<Rest<'_>>) -> Option<Cow<'_, Value>> {
        let root_value: &Value = match root {
            Root::Now | Root::PrevEvents | Root::PrevStates | Root::FromState | Root::ToState => return None,
            Root::Entity => {
                return match rest {
                    Some(rest) => rest.entity_borrowed(&self.entity),
                    None => Some(Cow::Borrowed(self.entity.as_value())),
                }
            }
            Root::Payload => &self.payload,
            Root::State => &self.state,
            Root::Config => &self.config,
            Root::User if rest.map(Rest::text) != Some("id") && self.viewer_unread() => return None,
            Root::User => &self.user,
            Root::CurrentTheme => &self.current_theme,
            Root::Pages if self.pages.is_null() => return None,
            Root::Pages => &self.pages,
            Root::Locale => &self.locale,
            Root::Event => &self.event,
            Root::CallsitePayload => &self.callsite_payload,
            Root::Local => self.locals.get(name)?,
        };
        match rest {
            Some(rest) => rest.walk_borrowed(root_value),
            None => Some(Cow::Borrowed(root_value)),
        }
    }

    /// Whether the root of the binding `token` (`@user` of `@user.name`) holds a non-null value.
    pub fn root_is_held(&self, token: &str) -> bool {
        let path = token.strip_prefix('@').unwrap_or(token);
        let root = path.split(['.', '[']).next().unwrap_or(path);
        self.resolve(root).is_some_and(|v| !v.is_null())
    }

    /// The operator call `value` (the list `source`) read into an expression: the one this slot read it into before
    /// when a map memo is held, so a callback in it is the same allocation from one render to the next.
    fn call_expression(
        &self,
        source: &orbital_core_base::value::Shared<orbital_core_base::array_data::ArrayData>,
        value: &Value,
    ) -> Result<Arc<orbital_core_base::schema::sexpr::SExpression>, EvalError> {
        if let Some(kept) = self
            .map_memo()
            .and_then(|memo| memo.lock().expression(source))
        {
            return Ok(kept);
        }
        let expression = Arc::new(orbital_core_base::schema::sexpr::SExpression::try_from(
            value.clone(),
        )?);
        if let Some(memo) = self.map_memo() {
            memo.lock().keep_expression(source, Arc::clone(&expression));
        }
        Ok(expression)
    }

    /// Resolve a binding reference string (starting with @)
    ///
    /// E.g., "@payload.data.email" -> resolve("payload.data.email")
    pub fn resolve_binding(&self, binding: &str) -> Option<Value> {
        if let Some(rest) = binding.strip_prefix('@') {
            self.resolve(rest)
        } else {
            None
        }
    }

    /// If a binding token starts at `at` (which must be `@`), return the index just past
    /// it; otherwise `None` (a bare `@` not followed by a word char). Grammar mirrors the
    /// JS runtime's binding token: `@[\w]+(\[\d+\])*(\.[\w]+(\[\d+\])*)*`. Hand-rolled (no
    /// `regex` dep) so orbital-core stays lean.
    pub fn binding_token_end(s: &str, at: usize) -> Option<usize> {
        let bytes = s.as_bytes();
        if at >= bytes.len() || bytes[at] != b'@' {
            return None;
        }
        // root: [\w]+
        let mut j = at + 1;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        if j == at + 1 {
            return None; // lone '@'
        }
        // optional bracket index + zero-or-more `.word[bracket]?` segments.
        loop {
            if j < bytes.len() && bytes[j] == b'[' {
                let k = j + 1;
                let mut m = k;
                while m < bytes.len() && bytes[m].is_ascii_digit() {
                    m += 1;
                }
                if m > k && m < bytes.len() && bytes[m] == b']' {
                    j = m + 1;
                }
            }
            if j + 1 < bytes.len()
                && bytes[j] == b'.'
                && (bytes[j + 1].is_ascii_alphanumeric() || bytes[j + 1] == b'_')
            {
                j += 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                continue;
            }
            break;
        }
        Some(j)
    }

    /// Interpolate every embedded `@`-binding token inside `s`, mirroring the JS
    /// runtime's `interpolateEmbeddedBindings` (`packages/almadar-runtime/src/
    /// BindingResolver.ts`). Client-only roots (`@trait.*`) pass through verbatim —
    /// the client render layer substitutes those frames. Unresolved tokens are left
    /// as-is.
    pub(super) fn interpolate_embedded(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        let mut i = 0;
        let bytes = s.as_bytes();
        while i < bytes.len() {
            let Some(end) = Self::binding_token_end(s, i) else {
                i += 1;
                continue;
            };
            let token = &s[i..end];
            out.push_str(&s[last..i]);
            // Client-only binding roots round-trip verbatim (the client substitutes).
            if token.starts_with("@trait.") {
                out.push_str(token);
            } else {
                match self.resolve_binding(token) {
                    Some(resolved) => out.push_str(&resolved.to_string_value()),
                    None => out.push_str(token),
                }
            }
            i = end;
            last = end;
        }
        out.push_str(&s[last..]);
        out
    }

    /// Resolve EVERY `@`-binding inside a value, recursively, against this context.
    ///
    /// This is THE canonical value-resolver: any `@payload.X` / `@entity.X` / `@config.X`
    /// / `@state` / `@user.X` string anywhere in the tree is replaced with its resolved
    /// value (nested paths included). Effects (render-ui content, navigate/notify/emit
    /// payloads) must be run through this — never special-case one binding downstream.
    /// Binding-free subtrees are borrowed, not cloned.
    pub fn resolve_value<'v>(&self, value: &'v Value) -> std::borrow::Cow<'v, Value> {
        self.resolve_value_guarded(value, &mut Walk::default())
    }

    /// [`Self::resolve_value`] that reports the failure of an operator call embedded in the value (a typed
    /// argument mismatch, D-12, or any other evaluation error), as the JS runtime's `interpolateArray` does by
    /// letting it throw (G-ORBITAL-CORE-033).
    pub fn resolve_value_checked<'v>(
        &self,
        value: &'v Value,
    ) -> Result<std::borrow::Cow<'v, Value>, EvalError> {
        let mut walk = Walk::default();
        let resolved = self.resolve_value_guarded(value, &mut walk);
        match walk.fault {
            Some(fault) => Err(fault),
            None => Ok(resolved),
        }
    }

    /// An effect's data resolved: as [`Self::resolve_value`], except that a whole-string binding that holds no value
    /// is null wherever it is written (EXEC-EVAL-9), never left out of its record and never kept as its own text. A
    /// `@trait.X` frame stays. A render pattern is not data: it goes through [`Self::resolve_value`].
    pub fn resolve_data<'v>(&self, value: &'v Value) -> std::borrow::Cow<'v, Value> {
        self.resolve_value_guarded(
            value,
            &mut Walk {
                data: true,
                ..Walk::default()
            },
        )
    }

    /// [`Self::resolve_data`] with [`Self::resolve_value_checked`]'s report of a failed embedded call.
    pub fn resolve_data_checked<'v>(
        &self,
        value: &'v Value,
    ) -> Result<std::borrow::Cow<'v, Value>, EvalError> {
        let mut walk = Walk {
            data: true,
            ..Walk::default()
        };
        let resolved = self.resolve_value_guarded(value, &mut walk);
        match walk.fault {
            Some(fault) => Err(fault),
            None => Ok(resolved),
        }
    }

    /// Resolve only `@config.*` leaves inside a render-time lambda body, mirror
    /// of the JS runtime's `resolveConfigLeavesInLambdaBody`
    /// (`packages/almadar-runtime/src/BindingResolver.ts` ~232-266). A lambda
    /// body (`["fn", "item", ...]`) is otherwise raw — `@almadar/ui`'s renderer
    /// beta-reduces `@item`/`@index` per row at render time, and nothing else
    /// walks it — so `@config.*` would reach the DOM as literal text with no
    /// layer to resolve it, unlike outside a lambda where it resolves through
    /// the ordinary `resolve_value` path.
    pub(super) fn resolve_config_leaves_in_lambda_body(
        value: &Value,
        ctx: &BindingContext,
    ) -> Value {
        match value {
            Value::String(s) => {
                if s.starts_with("@config.") && Self::binding_token_end(s, 0) == Some(s.len()) {
                    ctx.resolve_binding(s).unwrap_or_else(|| value.clone())
                } else {
                    value.clone()
                }
            }
            Value::Array(arr) => Value::Array(
                arr.view()
                    .iter()
                    .map(|v| Self::resolve_config_leaves_in_lambda_body(&v, ctx))
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            Self::resolve_config_leaves_in_lambda_body(v, ctx),
                        )
                    })
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// `resolve_value` body with an occurs-check. `expanding` is the stack of
    /// pure-binding tokens whose resolved STRUCTURES are currently being
    /// re-resolved. A runtime value can contain its own binding token (e.g.
    /// `(set @entity.audit (concat @entity.audit …))` on an entity whose
    /// `audit` was still the unresolved literal stores `"@entity.audit"`
    /// INSIDE the new array) — re-expanding that token inside its own
    /// expansion recurses forever. An ancestor-token match leaves the string
    /// literal instead; the same token in SIBLING positions still resolves.
    pub(super) fn resolve_value_guarded<'v>(
        &self,
        value: &'v Value,
        walk: &mut Walk,
    ) -> std::borrow::Cow<'v, Value> {
        use std::borrow::Cow;
        match value {
            Value::String(s) => {
                if self.viewer_unread() {
                    let refused = s.match_indices('@').find_map(|(at, _)| {
                        let end = Self::binding_token_end(s, at)?;
                        self.refuse_unread(&s[at..end]).err()
                    });
                    if let Some(refused) = refused {
                        walk.fault.get_or_insert(refused);
                        return Cow::Owned(Value::Null);
                    }
                }
                // Pure binding (the WHOLE string is one `@`-token, matching the JS
                // `isPureBinding`) → typed value (a number stays a number). A string
                // that merely starts with `@` but carries trailing text (e.g.
                // `"@entity.name = @entity.count"`) is NOT pure and falls through to
                // embedded interpolation — otherwise the resolver tries to resolve the
                // whole string as one path and leaves it literal.
                let is_pure = Self::binding_token_end(s, 0) == Some(s.len());
                if is_pure {
                    if walk.expanding.iter().any(|t| t == s) {
                        // Self-referential value: this token is already being
                        // expanded higher up the same chain. Leave it literal.
                        return Cow::Borrowed(value);
                    }
                    // Runtime data (`@payload`, `@entity`, `@user`, …) is a value: it is never walked again,
                    // so an array whose head names an operator, or a string shaped like a binding, stays the
                    // caller's data. Only authored roots carry structure to resolve further.
                    if !(s.starts_with("@config.") || s.starts_with("@trait.")) {
                        return match self.resolve_binding(s) {
                            Some(resolved) => Cow::Owned(resolved),
                            // A held root missing only the path reads null, as an expression does; a root the kernel
                            // has not populated keeps its token.
                            None if walk.data || self.root_is_held(s) => Cow::Owned(Value::Null),
                            None => Cow::Borrowed(value),
                        };
                    }
                    match self.resolve_binding(s) {
                        // A config-held render-ui tree (e.g. `@config.bodyContent`) is a
                        // structure whose own strings may carry `@entity.*`/`@config.*`
                        // bindings. Recurse so those resolve too. A declared config
                        // default can likewise forward to ANOTHER pure binding scalar
                        // (`theme : string = @currentTheme`, `viewerName = @user.name`)
                        // — the same one-more-hop recursion, not a special case per
                        // forwarded root. The `expanding` stack is the cycle bound for
                        // both shapes.
                        Some(resolved) => match resolved {
                            Value::Object(_) | Value::Array(_) => {
                                walk.expanding.push(s.clone().into_inner());
                                let out = self.resolve_value_guarded(&resolved, walk).into_owned();
                                walk.expanding.pop();
                                Cow::Owned(out)
                            }
                            Value::String(ref rs)
                                if Self::binding_token_end(rs, 0) == Some(rs.len()) =>
                            {
                                if walk.expanding.iter().any(|t| t == s) {
                                    Cow::Borrowed(value)
                                } else {
                                    walk.expanding.push(s.clone().into_inner());
                                    let out =
                                        self.resolve_value_guarded(&resolved, walk).into_owned();
                                    walk.expanding.pop();
                                    Cow::Owned(out)
                                }
                            }
                            other => Cow::Owned(other),
                        },
                        None if walk.data && s.starts_with("@config.") => Cow::Owned(Value::Null),
                        None => Cow::Borrowed(value),
                    }
                } else if s.contains('@') {
                    // Embedded bindings (e.g. "Count: @entity.count") → interpolate.
                    // Parity with the JS runtime's `interpolateString`; without this
                    // the Rust path left prefixed bindings literal (Count: @entity.count).
                    let interpolated = self.interpolate_embedded(s);
                    if interpolated == *s {
                        Cow::Borrowed(value)
                    } else {
                        Cow::Owned(Value::string(interpolated))
                    }
                } else {
                    Cow::Borrowed(value)
                }
            }
            Value::Object(map) => {
                let mut resolved_map: Option<ValueMap> = None;
                for (key, val) in map {
                    if !walk.data && self.is_unset_config_binding(val) {
                        resolved_map
                            .get_or_insert_with(|| map.clone().into_inner())
                            .shift_remove(key);
                        continue;
                    }
                    if let Cow::Owned(new_val) = self.resolve_value_guarded(val, walk) {
                        resolved_map
                            .get_or_insert_with(|| map.clone().into_inner())
                            .insert(key.clone(), new_val);
                    }
                }
                match resolved_map {
                    Some(m) => Cow::Owned(Value::object(m)),
                    None => Cow::Borrowed(value),
                }
            }
            Value::Array(arr) => {
                // Operator forms embedded as VALUES inside render-ui content
                // (`["if", ["==", "@entity.status", "draft"], "Draft", "Published"]`)
                // are calls, not literal lists — mirror the JS runtime's
                // `interpolateArray` (`packages/almadar-runtime/src/BindingResolver.ts`
                // `isSExpression` ~533-543 + the eval dispatch ~464-476): an array whose
                // head is a REGISTERED operator name is evaluated through the one
                // evaluator against this same context. `fn`/`lambda` are themselves
                // registered operators (they build a `Value::Lambda`) but are render-time
                // lambdas the renderer beta-reduces per row later — the JS side special-
                // cases the flat `["fn", <arg>, body]` form to stay raw
                // (`BindingResolver.ts` ~445-462); mirrored here by excluding both
                // spellings from evaluation so the body passes through unevaluated (still
                // walked recursively below for its own `@`-token substitutions).
                if let Some(Value::String(op)) = arr.as_boxed().and_then(|call| call.first()) {
                    if op.as_str() == "fn" {
                        // Render-time lambda: stays raw for the renderer to beta-reduce
                        // per row. Only `@config.*` leaves resolve here, the same
                        // asymmetry the JS side documents (`resolveConfigLeavesInLambdaBody`,
                        // `BindingResolver.ts` ~232-266) — nothing else walks a lambda body.
                        let resolved = Self::resolve_config_leaves_in_lambda_body(value, self);
                        return if resolved == *value {
                            Cow::Borrowed(value)
                        } else {
                            Cow::Owned(resolved)
                        };
                    }
                    if super::operators::get_operator(op.as_str()).is_some() {
                        // An operator-headed array is a call: its failure is a fault the checked
                        // resolution reports (G-ORBITAL-CORE-033); the unchecked one keeps the value.
                        let call = self.call_expression(arr, value).map_err(OrbitalError::Eval).and_then(|sexpr| {
                            // EXEC-RENDER-9a: a call of the slot's source answers what it answered last time while
                            // what it reads is the same.
                            let Some(memo) = self.map_memo() else {
                                return super::operators::eval_expr(&sexpr, self);
                            };
                            match crate::evaluator::map_memo::KeptCall::open(memo, arr, &sexpr, self) {
                                crate::evaluator::map_memo::KeptCall::Answered(result) => Ok(result),
                                crate::evaluator::map_memo::KeptCall::Unkept => super::operators::eval_expr(&sexpr, self),
                                crate::evaluator::map_memo::KeptCall::Run(run) => {
                                    let result = super::operators::eval_expr(&sexpr, self);
                                    run.keep(memo, result.as_ref().ok());
                                    result
                                }
                            }
                        });
                        match call {
                            Ok(result) => return Cow::Owned(result),
                            Err(OrbitalError::Eval(fault)) => {
                                walk.fault.get_or_insert(fault);
                            }
                            Err(other) => {
                                walk.fault
                                    .get_or_insert(EvalError::InvalidArgument(other.to_string()));
                            }
                        }
                        // Evaluation failed (e.g. malformed args) — fall through to
                        // per-element binding resolution rather than losing the value.
                    }
                }
                let mut resolved_arr: Option<Vec<Value>> = None;
                for (i, val) in arr.view().iter().enumerate() {
                    if !walk.data && self.is_unset_config_binding(&val) {
                        resolved_arr.get_or_insert_with(|| arr.view().to_vec())[i] =
                            Value::Null;
                        continue;
                    }
                    if let Cow::Owned(new_val) = self.resolve_value_guarded(&val, walk) {
                        resolved_arr.get_or_insert_with(|| arr.view().to_vec())[i] = new_val;
                    }
                }
                match resolved_arr {
                    Some(a) => Cow::Owned(Value::array(a)),
                    None => Cow::Borrowed(value),
                }
            }
            _ => Cow::Borrowed(value),
        }
    }

    /// A whole-string binding that holds no value, which a render pattern leaves out as an absent prop:
    /// an `@config.<knob>` that is unset (declared without a default, or never declared) or forwards to an
    /// unset `@callsitePayload.<path>`, an `@callsitePayload.<path>` of a trait not yet composed, and an
    /// `@event.<path>` the delivery in flight does not carry. In an effect's data it is null ([`Self::resolve_data`]).
    pub fn is_unset_config_binding(&self, value: &Value) -> bool {
        let Value::String(s) = value else {
            return false;
        };
        if Self::binding_token_end(s, 0) != Some(s.len()) {
            return false;
        }
        let rooted = s.starts_with("@config.")
            || s.starts_with("@callsitePayload.")
            || (s.starts_with("@event.") && matches!(&*self.event, Value::Object(_)));
        rooted && self.resolves_to_nothing(s)
    }

    /// Whether the whole-string binding `token` ends in no value, following knobs that forward to another
    /// `@config.` / `@callsitePayload.` binding.
    pub(super) fn resolves_to_nothing(&self, token: &str) -> bool {
        let mut current = token.to_string();
        for _ in 0..8 {
            match self.resolve_binding(&current) {
                None => return true,
                Some(Value::String(next))
                    if Self::binding_token_end(&next, 0) == Some(next.len())
                        && (next.starts_with("@config.")
                            || next.starts_with("@callsitePayload.")) =>
                {
                    current = next.into_inner();
                }
                Some(_) => return false,
            }
        }
        false
    }
}
