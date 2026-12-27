//! EXEC-DIST-16b: an answer framed for a browser host, each SExpr-typed emit payload value carried as a blob.

use super::RuntimeKernel;
use crate::effects::response::EventResponse;
use crate::effects::StreamItem;
use orbital_core_base::blobs::{frame, BLOB_MARKER};
use orbital_core_base::json_value::{js_json_bytes_with_repeats, value_json_string_with_defs};
use orbital_core_base::value::{Value, ValueMap};

impl RuntimeKernel {
    /// `response` as a framed body, and its head: the head names each top-level emit payload field its emitter declares
    /// `SExpr` as `{ "$blob": n }`, and the value's JSON text is blob `n`; a list or record the head holds more than once is
    /// written once (`$def`). Decoded, the body is the plain answer exactly.
    pub fn framed_answer(
        &self,
        mut head: EventResponse,
    ) -> Result<(EventResponse, Vec<u8>), String> {
        let mut blobs = Vec::new();
        let definitions = self.program().trait_definitions.clone();
        for emitted in &mut head.emitted_events {
            let Some(trait_name) = emitted.source.as_ref().and_then(|s| s.r#trait.as_deref())
            else {
                continue;
            };
            let Some(fields) = definitions
                .get(trait_name)
                .and_then(|def| def.emits.as_ref())
                .and_then(|emits| emits.iter().find(|e| e.event == emitted.event))
                .and_then(|contract| contract.payload_schema.as_ref())
            else {
                continue;
            };
            let Some(Value::Object(payload)) = emitted.payload.as_mut() else {
                continue;
            };
            for field in fields.iter().filter(|f| f.field_type == "SExpr") {
                let Some(value) = payload
                    .get_mut(field.name.as_str())
                    .filter(|v| !v.is_null())
                else {
                    continue;
                };
                blobs.push(value_json_string_with_defs(value).into_bytes());
                let mut marker = ValueMap::default();
                marker.insert(BLOB_MARKER.into(), Value::Int(blobs.len() as i64 - 1));
                *value = Value::object(marker);
            }
        }
        drop(definitions);
        let body = frame(&js_json_bytes_with_repeats(&head), &blobs)?;
        Ok((head, body))
    }

    /// A judged answer as its asker's options name it: the response, with `items` (ending in the whole response) when
    /// `stream` holds the items told so far, or `{ framed, rejections? }` when `framed`.
    pub fn shaped_answer(&self, response: EventResponse, stream: Option<Vec<StreamItem>>, framed: bool) -> Result<Value, String> {
        use orbital_core_base::value_serialize::to_value;
        let items = match stream {
            Some(mut items) => {
                items.push(StreamItem::complete(response.clone()));
                Some(to_value(&items).map_err(|e| e.to_string())?)
            }
            None => None,
        };
        if framed {
            // The head travels in the body; only `rejections` rides beside it, for a status the dispatch atom answers.
            let (head, body) = self.framed_answer(response)?;
            let mut fields = ValueMap::default();
            fields.insert("framed".to_string().into(), Value::bytes(body));
            if let Some(rejections) = &head.rejections {
                fields.insert("rejections".to_string().into(), to_value(rejections).map_err(|e| e.to_string())?);
            }
            return Ok(Value::object(fields));
        }
        let mut answer = to_value(&response).map_err(|e| e.to_string())?;
        if let (Some(items), Value::Object(fields)) = (items, &mut answer) {
            fields.insert("items".to_string().into(), items);
        }
        Ok(answer)
    }
}
