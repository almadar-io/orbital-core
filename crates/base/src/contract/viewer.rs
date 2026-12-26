//! The viewer: who `@user` is, as one typed record. `@almadar/core`'s `Viewer` is generated from this type, and a
//! provider's claims are a typed list rather than open keys. The `@user` binding holds the same viewer flat (claims as
//! keys); [`Viewer::from_user`] and [`Viewer::to_user`] convert between the two.
use crate::json_value::from_json_value;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};

use crate::value::{Value, ValueMap};

/// One provider or identity claim beyond the named viewer fields.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    pub name: String,
    /// The claim as JSON, exactly as the token carried it (a date as its ISO text).
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub value: serde_json::Value,
}

/// Who `@user` is.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Viewer {
    /// Stable subject identifier: the ownership key.
    pub id: String,
    /// A token may carry no email or name, or carry it as null (owner ruling 2026-10-24).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub name: Option<String>,
    /// Compared against a policy's allowed roles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    /// Whether the program keeps an `[identity]` roster; the kernel sets it, so a substrate rule can stay open in a
    /// program that signs no one in and scope rows where it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster: Option<bool>,
    /// Whether the step acts as the program (its `stepOwner` is `program`, EXEC-OWNER-1); the kernel stamps it in a
    /// program step's own context, so an `@update` predicate can name the program as one of its arms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<bool>,
    #[serde(default)]
    pub claims: Vec<Claim>,
}

fn texts_of(items: &[Value], at: &str) -> Result<Vec<String>, String> {
    items
        .iter()
        .map(|item| match item {
            Value::String(text) => Ok(text.to_string()),
            _ => Err(format!("viewer claim {at}: a list claim holds only text")),
        })
        .collect()
}

fn json_of(value: &Value, at: &str) -> Result<serde_json::Value, String> {
    Ok(match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(flag) => serde_json::Value::Bool(*flag),
        Value::String(text) => serde_json::Value::String(text.clone().into_inner()),
        Value::Number(number) if number.fract() == 0.0 && number.abs() < 9_007_199_254_740_992.0 => {
            serde_json::Value::from(*number as i64)
        }
        Value::Number(number) => serde_json::Number::from_f64(*number)
            .map(serde_json::Value::Number)
            .ok_or_else(|| format!("viewer claim {at}: {number} is not a JSON number"))?,
        Value::Int(i) if crate::value::exact_float(*i).is_some() => serde_json::Value::from(*i),
        Value::Int(i) => return Err(format!("viewer claim {at}: the int {i} is beyond 2^53, which a JavaScript client cannot read exactly")),
        Value::Bytes(_) => return Err(format!("viewer claim {at}: bytes are not a claim")),
        Value::Blob(_) => return Err(format!("viewer claim {at}: a blob is not a claim")),
        Value::Array(items) => serde_json::Value::Array(
            items.view().iter().map(|item| json_of(&item, at)).collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(key, item)| Ok((key.to_string(), json_of(item, &format!("{at}.{key}"))?)))
                .collect::<Result<_, String>>()?,
        ),
        Value::Lambda(_) => return Err(format!("viewer claim {at}: a function is not a claim")),
        Value::Sealed(_) => return Err(format!("viewer claim {at}: a sealed value is not a claim")),
    })
}

/// The `id` and `role` of the viewer a session has before it signs in (EXEC-IDENTITY-1).
pub const ANONYMOUS: &str = "anonymous";

/// The `@user` the kernel binds when no identity is bound. Whether a step runs as it is the run's declared fact
/// (EXEC-FIELD-4), never a reading of this value.
pub fn anonymous_user() -> Value {
    let mut map = ValueMap::default();
    map.insert("id".into(), Value::string(ANONYMOUS));
    map.insert("role".into(), Value::string(ANONYMOUS));
    Value::object(map)
}

/// Whether `user` is a held sign-in with no identity frame yet: the anonymous id and no role (EXEC-IDENTITY-4).
pub fn is_unconfirmed(user: &Value) -> bool {
    matches!(user.get("id"), Some(Value::String(id)) if id.as_str() == ANONYMOUS) && user.get("role").is_none()
}

/// The identity effects (EXEC-IDENTITY-3).
pub const SIGN_IN: &str = "identity/sign-in";
pub const SIGN_OUT: &str = "identity/sign-out";

/// Whether `operator` is an identity effect, which only a server kernel runs.
pub fn is_identity_effect(operator: &str) -> bool {
    operator == SIGN_IN || operator == SIGN_OUT
}

/// The viewer theme effects (G-CROSS-395): bind or clear the session's theme key, as the identity effects bind `@user`.
pub const THEME_SET: &str = "theme/set";
pub const THEME_CLEAR: &str = "theme/clear";

/// Whether `operator` is a viewer theme effect, which only a server kernel runs.
pub fn is_theme_effect(operator: &str) -> bool {
    operator == THEME_SET || operator == THEME_CLEAR
}

/// The viewer locale effect (G-CROSS-941): bind one of the program's declared locales to the session, as `theme/set`
/// binds a theme; `@locale` and `i18n/t` then read it ahead of the request's locale.
pub const LOCALE_SET: &str = "locale/set";

/// Whether `operator` is the viewer locale effect.
pub fn is_locale_effect(operator: &str) -> bool {
    operator == LOCALE_SET
}

const NAMED: [&str; 7] = ["id", "email", "name", "role", "permissions", "roster", "program"];

impl Viewer {
    /// Who `@user` is for a session with no bound identity.
    pub fn anonymous() -> Viewer {
        Viewer {
            id: ANONYMOUS.to_string(),
            email: None,
            name: None,
            role: Some(ANONYMOUS.to_string()),
            permissions: None,
            roster: None,
            program: None,
            claims: Vec::new(),
        }
    }

    /// The viewer the flat `@user` value names. `Err` when it has no text `id`, a named field of the wrong kind, or a
    /// claim that is not JSON (a function, a non-finite number). A null claim is an absent one.
    pub fn from_user(user: &Value) -> Result<Viewer, String> {
        let Value::Object(map) = user else {
            return Err("viewer: @user is not a record".to_string());
        };
        let text = |key: &str| -> Result<Option<String>, String> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone().into_inner())),
                Some(_) => Err(format!("viewer: @user.{key} is not text")),
            }
        };
        let id = text("id")?
            .filter(|id| !id.is_empty())
            .ok_or("viewer: @user carries no id")?;
        let permissions = match map.get("permissions") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(texts_of(
                items.as_boxed().ok_or("viewer claim permissions: a list claim holds only text")?,
                "permissions",
            )?),
            Some(_) => return Err("viewer: @user.permissions is not a list of text".to_string()),
        };
        let roster = match map.get("roster") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(flag)) => Some(*flag),
            Some(_) => return Err("viewer: @user.roster is not a boolean".to_string()),
        };
        let mut claims = Vec::new();
        for (name, value) in map.iter().filter(|(key, _)| !NAMED.contains(&key.as_str())) {
            if !matches!(value, Value::Null) {
                claims.push(Claim {
                    name: name.to_string(),
                    value: json_of(value, name)?,
                });
            }
        }
        let program = match map.get("program") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(flag)) => Some(*flag),
            Some(_) => return Err("viewer: @user.program is not a boolean".to_string()),
        };
        Ok(Viewer {
            id,
            email: text("email")?,
            name: text("name")?,
            role: text("role")?,
            permissions,
            roster,
            program,
            claims,
        })
    }

    /// The flat `@user` value of this viewer. `Err` when a claim repeats a named field or another claim.
    pub fn to_user(&self) -> Result<Value, String> {
        let mut map = ValueMap::default();
        map.insert("id".into(), Value::string(self.id.clone()));
        for (key, field) in [
            ("email", &self.email),
            ("name", &self.name),
            ("role", &self.role),
        ] {
            if let Some(text) = field {
                map.insert(key.to_string().into(), Value::string(text.clone()));
            }
        }
        if let Some(permissions) = &self.permissions {
            map.insert(
                "permissions".into(),
                Value::Array(permissions.iter().cloned().map(Value::string).collect()),
            );
        }
        if let Some(roster) = self.roster {
            map.insert("roster".into(), Value::Bool(roster));
        }
        if let Some(program) = self.program {
            map.insert("program".into(), Value::Bool(program));
        }
        for claim in &self.claims {
            if map.contains_key(&claim.name) {
                return Err(format!("viewer claim {}: appears twice", claim.name));
            }
            let value: Value = from_json_value(&claim.value)
                .map_err(|e| format!("viewer claim {}: {e}", claim.name))?;
            map.insert(claim.name.clone().into(), value);
        }
        Ok(Value::object(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(json: serde_json::Value) -> Value {
        from_json_value(&json).unwrap()
    }

    fn issuer_user() -> Value {
        user(json!({
            "id": "u1",
            "email": "a@b.co",
            "name": "Ada",
            "role": "admin",
            "permissions": ["read", "write"],
            "teamId": "t9",
            "approvalLimit": 5000,
            "email_verified": true,
            "amr": ["pwd"],
            "identity": { "sign_in_provider": "password", "identities": { "email": ["a@b.co"] } },
            "tenant": null
        }))
    }

    #[test]
    fn claim_values_are_lossless() {
        let source = user(json!({
            "id": "u1",
            "org": { "team": { "unit": { "code": "x7", "size": 3, "tags": ["a", 1, true, null] } } },
            "scores": [1, 2],
            "grid": [[1, 2], [{ "k": "v" }]]
        }));
        let viewer = Viewer::from_user(&source).unwrap();
        assert_eq!(viewer.to_user().unwrap(), source);
        let wire = serde_json::to_value(&viewer).unwrap();
        assert!(wire["claims"].as_array().unwrap().contains(&json!({ "name": "scores", "value": [1, 2] })));
        let back: Viewer = from_json_value(&wire).unwrap();
        assert_eq!(back.to_user().unwrap(), source);
    }

    #[test]
    fn viewer_serde_round_trips_with_claims() {
        let viewer = Viewer::from_user(&issuer_user()).unwrap();
        let wire = serde_json::to_value(&viewer).unwrap();
        let claim = |name: &str| {
            wire["claims"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == name)
                .unwrap()["value"]
                .clone()
        };
        assert_eq!(claim("teamId"), json!("t9"));
        assert_eq!(claim("approvalLimit"), json!(5000));
        assert_eq!(claim("email_verified"), json!(true));
        assert_eq!(claim("amr"), json!(["pwd"]));
        assert_eq!(
            claim("identity"),
            json!({ "sign_in_provider": "password", "identities": { "email": ["a@b.co"] } })
        );
        let back: Viewer = from_json_value(&wire).unwrap();
        assert_eq!(back, viewer);
    }

    #[test]
    fn viewer_wire_omits_absent_fields_and_defaults_claims() {
        let viewer: Viewer = from_json_value(&json!({ "id": "anonymous" })).unwrap();
        assert_eq!(viewer.claims, Vec::new());
        assert_eq!(viewer.role, None);
        assert_eq!(
            serde_json::to_value(&viewer).unwrap(),
            json!({ "id": "anonymous", "claims": [] })
        );
    }

    #[test]
    fn viewer_user_value_round_trips_and_drops_only_null_claims() {
        let viewer = Viewer::from_user(&issuer_user()).unwrap();
        assert_eq!(
            viewer.permissions,
            Some(vec!["read".to_string(), "write".to_string()])
        );
        assert!(
            viewer.claims.iter().all(|c| c.name != "tenant"),
            "a null claim is an absent one"
        );
        let mut expected = issuer_user();
        if let Value::Object(map) = &mut expected {
            map.shift_remove("tenant");
        }
        assert_eq!(viewer.to_user().unwrap(), expected);
    }

    #[test]
    fn viewer_refuses_what_no_claim_holds() {
        assert!(Viewer::from_user(&user(json!({ "role": "admin" })))
            .unwrap_err()
            .contains("no id"));
        assert!(Viewer::from_user(&user(json!({ "id": "" }))).is_err());
        assert!(Viewer::from_user(&user(json!({ "id": "u", "role": 3 })))
            .unwrap_err()
            .contains("@user.role"));
        assert!(Viewer::from_user(&user(json!({ "id": "u", "permissions": "all" }))).is_err());
        let mut nan = user(json!({ "id": "u" }));
        if let Value::Object(map) = &mut nan {
            map.insert("score".into(), Value::array(vec![Value::Number(f64::NAN)]));
        }
        assert!(Viewer::from_user(&nan).unwrap_err().contains("score"));
        assert!(Viewer::from_user(&user(json!([]))).is_err());
    }

    #[test]
    fn the_anonymous_viewer_is_anonymous_with_the_anonymous_role() {
        assert_eq!(
            Viewer::anonymous().to_user().unwrap(),
            user(json!({ "id": "anonymous", "role": "anonymous" }))
        );
        assert!(is_identity_effect("identity/sign-in") && is_identity_effect("identity/sign-out"));
        assert!(!is_identity_effect("identity/other"));
        assert!(is_theme_effect("theme/set") && is_theme_effect("theme/clear"));
        assert!(!is_theme_effect("theme/other") && !is_identity_effect("theme/set"));
    }

    #[test]
    fn viewer_to_user_refuses_a_claim_that_shadows_a_field() {
        let viewer = Viewer {
            id: "u".to_string(),
            email: None,
            name: None,
            role: Some("admin".to_string()),
            permissions: None,
            roster: None,
            program: None,
            claims: vec![Claim {
                name: "role".to_string(),
                value: json!("owner"),
            }],
        };
        assert!(viewer.to_user().unwrap_err().contains("role"));
    }
}
