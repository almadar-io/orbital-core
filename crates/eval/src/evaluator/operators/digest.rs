//! Encoding and digest operators. Every byte-level step is `crate::codec`.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;
use orbital_core_base::codec;
use orbital_core_base::os::SegmentEncode;

fn encode_digest(bytes: &[u8], encoding: &str) -> Option<String> {
    match encoding {
        "hex" => Some(codec::hex(bytes)),
        "base64" => Some(codec::base64_encode(bytes)),
        _ => None,
    }
}

fn digest_text(bytes: &[u8], encoding: &str, op: &str) -> EvalResult {
    encode_digest(bytes, encoding)
        .map(Value::string)
        .ok_or_else(|| {
            OrbitalError::Eval(EvalError::InvalidArgument(format!(
                "{op}: encoding must be \"hex\" or \"base64\", got \"{encoding}\""
            )))
        })
}

fn digest_or_null(bytes: &[u8], encoding: &str) -> EvalResult {
    Ok(encode_digest(bytes, encoding).map_or(Value::Null, Value::string))
}


fn string_of(value: &Value) -> Result<String, OrbitalError> {
    Ok(value.text().map(str::to_string)?)
}

/// str/encode-uri-component
pub struct StrEncodeUriComponentOp;
impl StrictOperator for StrEncodeUriComponentOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "str/encode-uri-component", == 1);
        let s = string_of(args[0])?;
        Ok(Value::string(codec::encode_uri_component(&s)))
    }
}

/// str/decode-uri-component - JS decodeURIComponent; malformed input answers null, a non-string input (null included) is a type mismatch
pub struct StrDecodeUriComponentOp;
impl StrictOperator for StrDecodeUriComponentOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "str/decode-uri-component", == 1);
        let s = string_of(args[0])?;
        Ok(codec::decode_uri_component(&s).map_or(Value::Null, Value::string))
    }
}

/// str/uri-component-valid - true iff str/decode-uri-component would succeed; a non-string input is a type mismatch
pub struct StrUriComponentValidOp;
impl StrictOperator for StrUriComponentValidOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "str/uri-component-valid", == 1);
        let s = string_of(args[0])?;
        Ok(Value::Bool(codec::decode_uri_component(&s).is_ok()))
    }
}

/// base64/encode - UTF-8 bytes, standard padded alphabet
pub struct Base64EncodeOp;
impl StrictOperator for Base64EncodeOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "base64/encode", == 1);
        let s = string_of(args[0])?;
        Ok(Value::string(codec::base64_encode(s.as_bytes())))
    }
}

/// The one base64/decode step: standard base64 then UTF-8; the error is the unprefixed reason.
fn decode_base64_text(s: &str) -> Result<String, String> {
    let bytes = codec::base64_decode(s)?;
    String::from_utf8(bytes).map_err(|e| format!("not UTF-8: {e}"))
}

/// base64/decode - to UTF-8; invalid base64 or invalid UTF-8 answers null
pub struct Base64DecodeOp;
impl StrictOperator for Base64DecodeOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "base64/decode", == 1);
        let s = string_of(args[0])?;
        Ok(decode_base64_text(&s).map_or(Value::Null, Value::string))
    }
}

/// base64/valid - true iff base64/decode would succeed; a non-string input is a type mismatch
pub struct Base64ValidOp;
impl StrictOperator for Base64ValidOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "base64/valid", == 1);
        let s = string_of(args[0])?;
        Ok(Value::Bool(decode_base64_text(&s).is_ok()))
    }
}

/// hash/sha (bits, data, encoding, input?) - SHA-2 at 256, 384 or 512 bits, or SHA-1 for bits 1 (FIPS 180-4). Input "text" (default) hashes the
/// UTF-8 of a string, "bytes" decodes standard padded base64 once and hashes the bytes (the hash/md5 reading). Another bit
/// count, encoding or input kind, or invalid base64, answers null.
pub struct HashShaOp;
owning_operator!(HashShaOp);
impl OwningOperator for HashShaOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        const OP: &str = "hash/sha";
        require_arity!(args, OP, >= 3);
        require_at_most(args, OP, 4)?;
        let bits = args[0].number().map_err(OrbitalError::Eval)?;
        let message = std::mem::take(&mut args[1]);
        let encoding = string_of(&args[2])?;
        let input = match args.get(3) {
            Some(arg) => string_of(arg)?,
            None => "text".to_string(),
        };
        let Some(data) = message_bytes(message, &input)? else {
            return Ok(Value::Null);
        };
        if bits == 256.0 {
            digest_or_null(&codec::sha256(&data), &encoding)
        } else if bits == 512.0 {
            digest_or_null(&codec::sha512(&data), &encoding)
        } else if bits == 384.0 {
            digest_or_null(&codec::sha384(&data), &encoding)
        } else if bits == 1.0 {
            digest_or_null(&codec::sha1(&data), &encoding)
        } else {
            Ok(Value::Null)
        }
    }
}

/// hash/md5 (base64 bytes, encoding) - the base64 is decoded once and the bytes are hashed
pub struct HashMd5Op;
impl StrictOperator for HashMd5Op {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "hash/md5", == 2);
        let bytes = bytes_of(args[0])?;
        let encoding = string_of(args[1])?;
        match bytes {
            Some(bytes) => digest_or_null(&codec::md5(&bytes), &encoding),
            None => Ok(Value::Null),
        }
    }
}

/// hash/scrypt (s, salt credential) - the `@almadar/auth` api-key hash: scrypt N=2^14 r=8 p=1 over the hex-decoded salt,
/// as lower-case hex. The salt argument names a credential (a `secret` knob); the kernel resolves its value into the
/// context, so the value never enters program data. The result is null when the context holds no value for that
/// credential or the value is not non-empty hex, so a program can route the failure.
pub struct HashScryptOp;
impl StrictOperator for HashScryptOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "hash/scrypt", == 2);
        let s = string_of(args[0])?;
        let credential = string_of(args[1])?;
        let Some(salt) = ctx.secret(&credential).and_then(codec::hex_decode) else {
            return Ok(Value::Null);
        };
        let key = codec::scrypt_api_key(s.as_bytes(), &salt).map_err(|e| {
            OrbitalError::Eval(EvalError::InvalidArgument(format!("hash/scrypt: {e}")))
        })?;
        Ok(Value::string(codec::hex(&key)))
    }
}

/// hash/pbkdf2 (credential, salt, iterations, length) - PBKDF2-HMAC-SHA256 (RFC 8018) answering length bytes. The password
/// is a credential slot: a secret-typed @config knob naming the credential whose value (its UTF-8 bytes) the kernel
/// resolves into the evaluation. Null when the credential is not held or an operand is not canonical base64 or a count.
pub struct HashPbkdf2Op;
impl StrictOperator for HashPbkdf2Op {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "hash/pbkdf2";
        require_arity!(args, OP, == 4);
        let password = credential_of(args[0], ctx)?;
        let salt = bytes_of(args[1])?;
        let count = |arg: &Value| -> Result<Option<u32>, OrbitalError> {
            whole_in(arg, 1, i64::from(u32::MAX)).map(|n| n.map(|n| n as u32))
        };
        let iterations = count(args[2])?;
        let length = count(args[3])?;
        let (Some(password), Some(salt), Some(iterations), Some(length)) =
            (password, salt, iterations, length)
        else {
            return Ok(Value::Null);
        };
        crate::evaluator::steps::charge(u64::from(iterations).saturating_mul(u64::from(length).div_ceil(32)))?;
        let key = codec::pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations, length as usize);
        Ok(Value::bytes(key))
    }
}

/// hash/md5-credential (credential, suffix, encoding) - MD5 (RFC 1321) of the credential's value followed by the UTF-8
/// `suffix`, as lower-case hex or standard base64: the first step of the Postgres md5 login, whose password never
/// becomes a program value. The credential is a slot as in hash/pbkdf2. Null when it is not held.
pub struct HashMd5CredentialOp;
impl StrictOperator for HashMd5CredentialOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "hash/md5-credential", == 3);
        let suffix = string_of(args[1])?;
        let encoding = string_of(args[2])?;
        let Some(value) = credential_of(args[0], ctx)? else {
            return Ok(Value::Null);
        };
        let mut data = value.as_bytes().to_vec();
        data.extend_from_slice(suffix.as_bytes());
        digest_or_null(&codec::md5(&data), &encoding)
    }
}

/// credential/byte-length (credential, encode?) - the length in UTF-8 bytes of the credential's value, after the segment
/// `encode` (base64, uri or form) when one is given, so a program can frame a wire message around a segment the host
/// fills in. The credential is a slot as in hash/pbkdf2. Null when it is not held.
pub struct CredentialByteLengthOp;
impl StrictOperator for CredentialByteLengthOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "credential/byte-length", 1);
        if args.len() > 2 {
            return Err(OrbitalError::Eval(EvalError::ArityMismatch {
                operator: "credential/byte-length".to_string(),
                expected: 2,
                actual: args.len(),
            }));
        }
        let encode = match args.get(1) {
            None => None,
            Some(arg) => {
                let name = string_of(arg)?;
                Some(SegmentEncode::from_name(&name).ok_or_else(|| {
                    OrbitalError::Eval(EvalError::InvalidArgument(format!(
                        "credential/byte-length: encode must be one of {}",
                        SegmentEncode::NAMES.join(", ")
                    )))
                })?)
            }
        };
        Ok(credential_of(args[0], ctx)?.map_or(Value::Null, |value| {
            let length = encode.map_or(value.len(), |encode| encode.apply(value).len());
            super::util::int_of(length)
        }))
    }
}

/// The bytes a bytes operand holds, or `None` when base64 text is not canonical; any other kind is a type mismatch.
fn bytes_of(value: &Value) -> Result<Option<Vec<u8>>, OrbitalError> {
    match value {
        Value::Bytes(b) => Ok(Some(b.to_vec())),
        Value::String(s) => Ok(codec::base64_decode(s).ok()),
        other => Err(other.kind_error("bytes").into()),
    }
}

/// The data a `text` or `bytes` message operand hashes: a string's UTF-8 for `text`, a bytes value (or its base64 text,
/// `None` when not canonical) for `bytes`; an unknown input kind is `None`.
fn message_bytes(message: Value, input: &str) -> Result<Option<Vec<u8>>, OrbitalError> {
    match input {
        "text" => match message {
            Value::String(s) => Ok(Some(s.into_inner().into_bytes())),
            other => Err(other.kind_error("string").into()),
        },
        "bytes" => match message {
            Value::Bytes(b) => Ok(Some(b.into_inner())),
            Value::String(s) => Ok(codec::base64_decode(&s).ok()),
            other => Err(other.kind_error("bytes").into()),
        },
        _ => Ok(None),
    }
}

/// A whole number within `min..=max`, `None` when it is another number; a non-number is a type mismatch.
fn whole_in(value: &Value, min: i64, max: i64) -> Result<Option<i64>, OrbitalError> {
    if !value.is_numeric() {
        return Err(value.kind_error("number").into());
    }
    Ok(value.as_int().filter(|n| (min..=max).contains(n)))
}

fn codec_options(
    args: &[&Value],
    index: usize,
    _ctx: &BindingContext,
    op: &str,
    keys: &[&str],
) -> Result<Option<Value>, OrbitalError> {
    let value = match args.get(index).copied() {
        Some(arg) => arg.clone(),
        None => Value::Object(Default::default()),
    };
    let Value::Object(fields) = &value else {
        return Err(OrbitalError::Eval(value.kind_error("object")));
    };
    for (key, value) in fields {
        if key == "result" && !matches!(value, Value::Bool(_)) {
            return Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
                "{op}: invalid option {key}"
            ))));
        }
        if !keys.contains(&key.as_str()) {
            return Ok(None);
        }
    }
    Ok(Some(value))
}

fn codec_setting(
    options: &Value,
    key: &str,
    default: u32,
    max: u32,
    min: u32,
) -> Result<Option<u32>, OrbitalError> {
    let Some(value) = options.as_object().and_then(|fields| fields.get(key)) else {
        return Ok(Some(default));
    };
    Ok(whole_in(value, i64::from(min), i64::from(max))?.map(|n| n as u32))
}

fn codec_answer(
    answer: Result<codec::CodecDecoded, codec::CodecFailure>,
    options: &Value,
) -> EvalResult {
    if options.as_object().and_then(|fields| fields.get("result")) == Some(&Value::Bool(true)) {
        let (ok, data, crc, code) = match answer {
            Ok(decoded) => (
                true,
                Value::bytes(decoded.data),
                decoded
                    .crc
                    .map(|crc| Value::Int(i64::from(crc)))
                    .unwrap_or(Value::Null),
                Value::Null,
            ),
            Err(error) => (
                false,
                Value::Null,
                Value::Null,
                Value::string(error.code().to_string()),
            ),
        };
        return Ok(Value::Object(
            [
                ("ok", Value::Bool(ok)),
                ("data", data),
                ("crc", crc),
                ("code", code),
            ]
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
        ));
    }
    Ok(answer.map_or(Value::Null, |decoded| Value::bytes(decoded.data)))
}

fn compress(args: &[&Value], ctx: &BindingContext, op: &str) -> EvalResult {
    require_arity!(args, op, >= 1);
    if args.len() > 2 {
        require_arity!(args, op, == 2);
    }
    let data = bytes_of(args[0])?;
    let gzip = op == "gzip/compress";
    let options = codec_options(
        args,
        1,
        ctx,
        op,
        if gzip {
            &["result", "level"]
        } else {
            &["result", "quality", "window"]
        },
    )?;
    let (Some(data), Some(options)) = (data, options) else {
        return Ok(Value::Null);
    };
    let packed = if gzip {
        let Some(level) = codec_setting(&options, "level", 6, 9, 0)? else {
            return Ok(Value::Null);
        };
        codec::gzip_compress_level(&data, level)
    } else {
        let (Some(quality), Some(window)) = (
            codec_setting(&options, "quality", 11, 11, 0)?,
            codec_setting(&options, "window", 22, 24, 10)?,
        ) else {
            return Ok(Value::Null);
        };
        brotli_compress(&data, quality as i32, window as i32, op)?
    };
    let crc = if gzip {
        Some(u32::from_le_bytes(
            packed[packed.len() - 8..packed.len() - 4]
                .try_into()
                .expect("gzip trailer"),
        ))
    } else {
        None
    };
    codec_answer(Ok(codec::CodecDecoded { data: packed, crc }), &options)
}

fn decompress(args: &[&Value], ctx: &BindingContext, op: &str) -> EvalResult {
    require_arity!(args, op, >= 2);
    if args.len() > 3 {
        require_arity!(args, op, == 3);
    }
    let data = bytes_of(args[0])?;
    let max = whole_in(args[1], 0, i64::from(u32::MAX))?.map(|n| n as usize);
    let gzip = op == "gzip/decompress";
    let keys: &[&str] = if gzip { &["result", "format"] } else { &["result"] };
    let options = codec_options(args, 2, ctx, op, keys)?;
    let (Some(data), Some(max), Some(options)) = (data, max, options) else {
        return Ok(Value::Null);
    };
    let answer = if gzip {
        let zlib = match options.as_object().and_then(|fields| fields.get("format")) {
            None => false,
            Some(Value::String(format)) if format.as_ref() == "gzip" => false,
            Some(Value::String(format)) if format.as_ref() == "zlib" => true,
            Some(_) => {
                return Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
                    "{op}: invalid option format"
                ))))
            }
        };
        if zlib { codec::zlib_decode(&data, max) } else { codec::gzip_decode(&data, max) }
    } else {
        brotli_decode(&data, max, op)?
    };
    codec_answer(answer, &options)
}

#[cfg(feature = "std")]
fn brotli_compress(
    data: &[u8],
    quality: i32,
    window: i32,
    _op: &str,
) -> Result<Vec<u8>, OrbitalError> {
    Ok(codec::brotli_compress_options(data, quality, window))
}

#[cfg(feature = "std")]
fn brotli_decode(data: &[u8], max: usize, _op: &str) -> Result<codec::CodecResult, OrbitalError> {
    Ok(codec::brotli_decode(data, max))
}

/// Brotli runs through the codec's `std::io` streams, which a bare-metal host does not have.
#[cfg(not(feature = "std"))]
fn brotli_compress(
    _data: &[u8],
    _quality: i32,
    _window: i32,
    op: &str,
) -> Result<Vec<u8>, OrbitalError> {
    Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
        "{op}: brotli is not available on a bare-metal host"
    ))))
}

#[cfg(not(feature = "std"))]
fn brotli_decode(_data: &[u8], _max: usize, op: &str) -> Result<codec::CodecResult, OrbitalError> {
    Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
        "{op}: brotli is not available on a bare-metal host"
    ))))
}

pub struct GzipCompressOp;
impl StrictOperator for GzipCompressOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        compress(args, ctx, "gzip/compress")
    }
}
pub struct GzipDecompressOp;
impl StrictOperator for GzipDecompressOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        decompress(args, ctx, "gzip/decompress")
    }
}
/// tar/entries (data, maxEntries, options?) - the regular files of a ustar archive as [{ path, data, executable }] in
/// archive order (data is bytes). Refusals are the closed codes of `codec::TarFailure`; with options { result: true } the
/// answer is { ok, entries, code }, otherwise a refusal, invalid base64 or a maxEntries that is not a whole number from 0
/// answers null.
pub struct TarEntriesOp;
impl StrictOperator for TarEntriesOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "tar/entries";
        require_arity!(args, OP, >= 2);
        require_at_most(args, OP, 3)?;
        let data = bytes_of(args[0])?;
        let max = whole_in(args[1], 0, i64::from(u32::MAX))?.map(|n| n as usize);
        let options = codec_options(args, 2, ctx, OP, &["result"])?;
        let (Some(data), Some(max), Some(options)) = (data, max, options) else {
            return Ok(Value::Null);
        };
        let answer = codec::tar_files(&data, max).map(|files| {
            Value::array(
                files
                    .into_iter()
                    .map(|file| {
                        Value::Object(
                            [
                                ("path", Value::string(file.path)),
                                ("data", Value::bytes(file.data)),
                                ("executable", Value::Bool(file.executable)),
                            ]
                            .into_iter()
                            .map(|(key, value)| (key.into(), value))
                            .collect(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        });
        if options.as_object().and_then(|fields| fields.get("result")) != Some(&Value::Bool(true)) {
            return Ok(answer.unwrap_or(Value::Null));
        }
        let (ok, entries, code) = match answer {
            Ok(entries) => (true, entries, Value::Null),
            Err(failure) => (false, Value::Null, Value::string(failure.code().to_string())),
        };
        Ok(Value::Object(
            [("ok", Value::Bool(ok)), ("entries", entries), ("code", code)]
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        ))
    }
}

pub struct BrotliCompressOp;
impl StrictOperator for BrotliCompressOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        compress(args, ctx, "brotli/compress")
    }
}
pub struct BrotliDecompressOp;
impl StrictOperator for BrotliDecompressOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        decompress(args, ctx, "brotli/decompress")
    }
}

/// The value of the credential an operator operand names, held in the evaluation by the kernel; `None` when it holds none.
fn credential_of<'a>(value: &Value, ctx: &'a BindingContext) -> Result<Option<&'a str>, OrbitalError> {
    let name = string_of(value)?;
    Ok(ctx.secret(&name))
}

/// The operand count of a call form that takes `max` operands at most, the operator name excluded; more is a typed arity error.
fn require_at_most<T>(args: &[T], op: &str, max: usize) -> Result<(), OrbitalError> {
    if args.len() > max {
        return Err(OrbitalError::Eval(EvalError::ArityMismatch {
            operator: op.to_string(),
            expected: max,
            actual: args.len(),
        }));
    }
    Ok(())
}

/// hmac/sha (bits, keyForm, key, message, encoding, input?, prefix?) - HMAC (RFC 2202, RFC 4231) over SHA-1 (bits 1) or SHA-2 at
/// 256, 384 or 512 bits; another bit count answers null. `keyForm` is the literal "credential" or "bytes", any other is an
/// error. "credential": the key is a credential slot, a secret-typed @config knob naming the credential whose value the kernel
/// resolves into the evaluation; the optional literal `prefix` goes in front of the credential value to form the key (SigV4
/// `"AWS4" + secret`), the value never leaves the evaluation, and the result is null when the credential is not held. "bytes":
/// the key is a program value (Value::Bytes or canonical padded base64, a derived key such as a SigV4 chain step), never looked
/// up as a credential, and a `prefix` is an error. `input` "text" (default) signs the UTF-8 of the message, "bytes" decodes it
/// as standard padded base64 first (the hash/sha reading). A non-canonical base64 key or message, or an unknown `input`, answers null.
pub struct HmacShaOp;
impl StrictOperator for HmacShaOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        const OP: &str = "hmac/sha";
        require_arity!(args, OP, >= 5);
        require_at_most(args, OP, 7)?;
        let bits = args[0].number().map_err(OrbitalError::Eval)?;
        let key_form = string_of(args[1])?;
        let message = args[3].clone();
        let encoding = string_of(args[4])?;
        // A null input holds its place before `prefix` and reads as the default (Signature::rejects_null).
        let input = match args.get(5).copied() {
            None | Some(Value::Null) => "text".to_string(),
            Some(Value::String(text)) => text.to_string(),
            Some(_) => return Err(OrbitalError::Eval(EvalError::InvalidArgument("hmac/sha: input is \"text\" or \"bytes\"".into()))),
        };
        let prefix = match args.get(6) {
            Some(arg) => Some(string_of(arg)?),
            None => None,
        };
        let key = match key_form.as_str() {
            "credential" => credential_of(args[2], ctx)?.map(|value| {
                let mut keyed = prefix.unwrap_or_default().into_bytes();
                keyed.extend_from_slice(value.as_bytes());
                keyed
            }),
            "bytes" => {
                if prefix.is_some() {
                    return Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
                        "{OP}: a prefix joins a credential value, the \"bytes\" key form takes none"
                    ))));
                }
                bytes_of(args[2])?
            }
            other => {
                return Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
                    "{OP}: keyForm must be \"credential\" or \"bytes\", got \"{other}\""
                ))));
            }
        };
        let data = message_bytes(message, &input)?;
        let (Some(key), Some(data)) = (key, data) else {
            return Ok(Value::Null);
        };
        let mac = if bits == 256.0 {
            codec::hmac_sha256(&key, &data).to_vec()
        } else if bits == 384.0 {
            codec::hmac_sha384(&key, &data)
        } else if bits == 512.0 {
            codec::hmac_sha512(&key, &data)
        } else if bits == 1.0 {
            codec::hmac_sha1(&key, &data)
        } else {
            return Ok(Value::Null);
        };
        digest_text(&mac, &encoding, OP)
    }
}

/// ecdsa/p256-sign (credential, message) - ECDSA P-256 / SHA-256, RFC 6979 deterministic, 64 raw r||s bytes. The key is a
/// credential slot holding a PKCS#8 PEM private key. Null when the credential is not held or is not such a key.
pub struct EcdsaP256SignOp;
impl StrictOperator for EcdsaP256SignOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ecdsa/p256-sign", == 2);
        let message = string_of(args[1])?;
        let Some(pem) = credential_of(args[0], ctx)? else {
            return Ok(Value::Null);
        };
        Ok(codec::ecdsa_p256_sha256_sign(pem, message.as_bytes())
            .map_or(Value::Null, |signature| Value::bytes(signature.to_vec())))
    }
}

/// rsa/sign (credential, message) - RSASSA-PKCS1-v1_5 / SHA-256, blinded; the signature is as long as the modulus. The key
/// is a credential slot holding a PKCS#8 PEM private key of at least 2048 bits. Null when the credential is not held or is
/// not such a key.
pub struct RsaSignOp;
impl StrictOperator for RsaSignOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "rsa/sign", == 2);
        let name = string_of(args[0])?;
        let message = string_of(args[1])?;
        let Some(pem) = ctx.secret(&name) else {
            return Ok(Value::Null);
        };
        ctx.sealed("rsa/sign", &[Value::string(name.clone()), Value::string(message.clone())], |seed| {
            codec::rsa_pkcs1_sha256_sign(pem, message.as_bytes(), seed)
                .map_or(Value::Null, Value::bytes)
        })
    }
}

/// ecdsa/p384-sign (credential, message) - ECDSA P-384 / SHA-384, RFC 6979 deterministic, 96 raw r||s bytes. The key is a
/// credential slot holding a PKCS#8 PEM private key. Null when the credential is not held or is not such a key.
pub struct EcdsaP384SignOp;
impl StrictOperator for EcdsaP384SignOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ecdsa/p384-sign", == 2);
        let message = string_of(args[1])?;
        let Some(pem) = credential_of(args[0], ctx)? else {
            return Ok(Value::Null);
        };
        Ok(codec::ecdsa_p384_sha384_sign(pem, message.as_bytes())
            .map_or(Value::Null, |signature| Value::bytes(signature.to_vec())))
    }
}

/// ed25519/sign (credential, message) - Ed25519 (RFC 8032), deterministic, 64 bytes. The key is a credential slot holding the
/// 32-byte seed as standard padded base64. Null when the credential is not held or is not such a seed.
pub struct Ed25519SignOp;
impl StrictOperator for Ed25519SignOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ed25519/sign", == 2);
        let message = string_of(args[1])?;
        let Some(held) = credential_of(args[0], ctx)? else {
            return Ok(Value::Null);
        };
        let seed = codec::base64_decode(held).ok().and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
        Ok(seed.map_or(Value::Null, |seed| Value::bytes(codec::ed25519_sign(&seed, message.as_bytes()).to_vec())))
    }
}

/// rsa-pss/sign (credential, message) - RSASSA-PSS / SHA-256 with a 32-byte salt, blinded; the salt and blinding are the
/// kernel's sealed entropy, so the journal records the signature and a replay returns it. The key is a credential slot holding a
/// PKCS#8 PEM private key of at least 2048 bits. Null when the credential is not held or is not such a key.
pub struct RsaPssSignOp;
impl StrictOperator for RsaPssSignOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "rsa-pss/sign", == 2);
        let name = string_of(args[0])?;
        let message = string_of(args[1])?;
        let Some(pem) = ctx.secret(&name) else {
            return Ok(Value::Null);
        };
        ctx.sealed("rsa-pss/sign", &[Value::string(name.clone()), Value::string(message.clone())], |seed| {
            codec::rsa_pss_sha256_sign(pem, message.as_bytes(), seed).map_or(Value::Null, Value::bytes)
        })
    }
}

/// ecdh/p256-ephemeral (peer) - generate an ephemeral P-256 key inside the operator and answer { public, shared }: the
/// 65-byte SEC1 public key and the 32-byte shared x coordinate with the SEC1 `peer` point. The ephemeral secret never
/// leaves the operator. Null when the peer is not a point on the curve.
pub struct EcdhP256EphemeralOp;
impl StrictOperator for EcdhP256EphemeralOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ecdh/p256-ephemeral", == 1);
        let Some(peer) = bytes_of(args[0])? else {
            return Ok(Value::Null);
        };
        ctx.sealed("ecdh/p256-ephemeral", &[Value::string(codec::base64_encode(&peer))], |seed| {
            codec::ecdh_p256_ephemeral(&peer, seed).map_or(Value::Null, |exchange| {
                Value::Object(
                    [
                        ("public", Value::bytes(exchange.public.to_vec())),
                        ("shared", Value::bytes(exchange.shared.to_vec())),
                    ]
                    .into_iter()
                    .map(|(key, value)| (key.into(), value))
                    .collect(),
                )
            })
        })
    }
}

fn gcm(args: &[&Value], _ctx: &BindingContext, op: &str, seal: bool) -> EvalResult {
    require_arity!(args, op, == 4);
    let (key, nonce, data, aad) = (
        bytes_of(args[0])?,
        bytes_of(args[1])?,
        bytes_of(args[2])?,
        bytes_of(args[3])?,
    );
    let (Some(key), Some(nonce), Some(data), Some(aad)) = (key, nonce, data, aad) else {
        return Ok(Value::Null);
    };
    let out = if seal {
        codec::aes128_gcm_seal(&key, &nonce, &data, &aad)
    } else {
        codec::aes128_gcm_open(&key, &nonce, &data, &aad)
    };
    Ok(out.map_or(Value::Null, Value::bytes))
}

/// aes-gcm/seal (key, nonce, plaintext, aad) - AES-128-GCM; ciphertext followed by the 16-byte tag. Null when the key is not
/// 16 bytes, the nonce not 12, or an operand is not canonical base64.
pub struct AesGcmSealOp;
impl StrictOperator for AesGcmSealOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        gcm(args, ctx, "aes-gcm/seal", true)
    }
}

/// aes-gcm/open (key, nonce, sealed, aad) - AES-128-GCM open of ciphertext followed by its tag. Null when the tag does not
/// verify or an operand is malformed.
pub struct AesGcmOpenOp;
impl StrictOperator for AesGcmOpenOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        gcm(args, ctx, "aes-gcm/open", false)
    }
}

/// rsa/verify (n, e, message, signature) - RSASSA-PKCS1-v1_5 SHA-256; answers the verdict code, a non-canonical base64 operand is invalid
pub struct RsaVerifyOp;
impl StrictOperator for RsaVerifyOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "rsa/verify", == 4);
        let n = bytes_of(args[0])?;
        let e = bytes_of(args[1])?;
        let message = string_of(args[2])?;
        let signature = bytes_of(args[3])?;
        let (Some(n), Some(e), Some(signature)) = (n, e, signature) else {
            return Ok(Value::string("invalid"));
        };
        Ok(Value::string(codec::rsa_pkcs1_sha256_verify(&n, &e, message.as_bytes(), &signature).as_str()))
    }
}

/// ecdsa/p256-verify (x, y, message, signature) - ECDSA P-256 SHA-256 over a raw r||s signature; answers the verdict code
pub struct EcdsaP256VerifyOp;
impl StrictOperator for EcdsaP256VerifyOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ecdsa/p256-verify", == 4);
        let x = bytes_of(args[0])?;
        let y = bytes_of(args[1])?;
        let message = string_of(args[2])?;
        let signature = bytes_of(args[3])?;
        let (Some(x), Some(y), Some(signature)) = (x, y, signature) else {
            return Ok(Value::string("invalid"));
        };
        Ok(Value::string(codec::ecdsa_p256_sha256_verify(&x, &y, message.as_bytes(), &signature).as_str()))
    }
}

/// rsa-pss/verify (n, e, message, signature) - RSASSA-PSS SHA-256, salt 32; answers the verdict code of rsa/verify
pub struct RsaPssVerifyOp;
impl StrictOperator for RsaPssVerifyOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "rsa-pss/verify", == 4);
        let n = bytes_of(args[0])?;
        let e = bytes_of(args[1])?;
        let message = string_of(args[2])?;
        let signature = bytes_of(args[3])?;
        let (Some(n), Some(e), Some(signature)) = (n, e, signature) else {
            return Ok(Value::string("invalid"));
        };
        Ok(Value::string(codec::rsa_pss_sha256_verify(&n, &e, message.as_bytes(), &signature).as_str()))
    }
}

/// ecdsa/p384-verify (x, y, message, signature) - ECDSA P-384 SHA-384 over a raw r||s signature; answers the verdict code
pub struct EcdsaP384VerifyOp;
impl StrictOperator for EcdsaP384VerifyOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ecdsa/p384-verify", == 4);
        let x = bytes_of(args[0])?;
        let y = bytes_of(args[1])?;
        let message = string_of(args[2])?;
        let signature = bytes_of(args[3])?;
        let (Some(x), Some(y), Some(signature)) = (x, y, signature) else {
            return Ok(Value::string("invalid"));
        };
        Ok(Value::string(codec::ecdsa_p384_sha384_verify(&x, &y, message.as_bytes(), &signature).as_str()))
    }
}

/// ed25519/verify (publicKey, message, signature) - Ed25519 (RFC 8032) over a 32-byte public key and a 64-byte signature;
/// answers valid, mismatch (the signature, or a key that is not a curve point, does not verify), length (a key not 32 bytes
/// or a signature not 64) or invalid (an operand is not canonical padded base64)
pub struct Ed25519VerifyOp;
impl StrictOperator for Ed25519VerifyOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "ed25519/verify", == 3);
        let public = bytes_of(args[0])?;
        let message = string_of(args[1])?;
        let signature = bytes_of(args[2])?;
        let (Some(public), Some(signature)) = (public, signature) else {
            return Ok(Value::string("invalid"));
        };
        let (Ok(public), Ok(signature)) = (<[u8; 32]>::try_from(public), <[u8; 64]>::try_from(signature)) else {
            return Ok(Value::string("length"));
        };
        let verdict = if codec::ed25519_verify(&public, message.as_bytes(), &signature) { "valid" } else { "mismatch" };
        Ok(Value::string(verdict))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(form: serde_json::Value) -> EvalResult {
        let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).expect("s-expression");
        eval_expr(&expr, &BindingContext::default())
    }

    fn pbkdf2_hex(password: &[u8], salt: &[u8], iterations: i64, length: i64) -> String {
        let form = serde_json::json!([
            "hash/pbkdf2",
            "PW",
            codec::base64_encode(salt),
            iterations,
            length
        ]);
        let ctx = held("PW", std::str::from_utf8(password).expect("text"));
        match eval_in(&ctx, form) {
            Ok(Value::Bytes(bytes)) => codec::hex(&bytes),
            other => panic!("expected bytes, got {other:?}"),
        }
    }

    fn sha256(form: serde_json::Value) -> String {
        match eval(form) {
            Ok(Value::String(s)) => s.into_inner(),
            other => panic!("expected a digest, got {other:?}"),
        }
    }

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn sha256_bytes_input_hashes_the_decoded_bytes() {
        assert_eq!(
            sha256(serde_json::json!(["hash/sha", 256, "YWJj", "hex", "bytes"])),
            ABC
        );
        assert_eq!(
            sha256(serde_json::json!(["hash/sha", 256, "abc", "hex"])),
            ABC
        );
        assert_eq!(
            sha256(serde_json::json!(["hash/sha", 256, "abc", "hex", "text"])),
            ABC
        );
        assert_eq!(
            sha256(serde_json::json!(["hash/sha", 256, "", "hex", "bytes"])),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256(serde_json::json!([
                "hash/sha",
                256,
                "//4AgA==",
                "hex",
                "bytes"
            ])),
            "5a741968f40e57485ed6e1a1af381adeb2714223c35acedf1ad0670e42df2eb5"
        );
        assert_eq!(
            sha256(serde_json::json!([
                "hash/sha",
                256,
                "YWJj",
                "base64",
                "bytes"
            ])),
            codec::base64_encode(&codec::hex_decode(ABC).expect("hex"))
        );
    }

    #[test]
    fn sha256_control_text_reading_and_refusals() {
        assert_ne!(
            sha256(serde_json::json!(["hash/sha", 256, "YWJj", "hex"])),
            ABC
        );
        for form in [
            serde_json::json!(["hash/sha", 256, 42, "hex"]),
        ] {
            let err = eval(form).expect_err("refused");
            assert!(err.to_string().contains("expected string, got int"), "{err}");
        }
        let err = eval(serde_json::json!(["hash/sha", 256, 42, "hex", "bytes"])).expect_err("refused");
        assert!(err.to_string().contains("expected bytes, got int"), "{err}");
        for form in [
            serde_json::json!(["hash/sha", 256, "abc", "hex", "utf16"]),
            serde_json::json!(["hash/sha", 256, "%%not base64", "hex", "bytes"]),
            serde_json::json!(["hash/sha", 256, "abc", "octal"]),
        ] {
            assert_eq!(eval(form).unwrap(), Value::Null);
        }
    }

    const HELLO3: &[u8] = b"hello hello hello";
    const GZIP_CLI: &str = "H4sIAAAAAAAAA8tIzcnJV8hAkACAiPnlEQAAAA==";
    const BROTLI_CLI: &str = "HxAA+I2Ubt5EVYaWbCBvAU8cYBw=";

    fn bytes_of(form: serde_json::Value) -> Vec<u8> {
        match eval(form) {
            Ok(Value::Bytes(bytes)) => bytes.to_vec(),
            other => panic!("expected bytes, got {other:?}"),
        }
    }

    fn compression_cases(algo: &str, cli: &str) {
        let (compress, decompress) = (format!("{algo}/compress"), format!("{algo}/decompress"));
        let text = codec::base64_encode(HELLO3);
        let packed = codec::base64_encode(&bytes_of(serde_json::json!([compress, text])));
        assert_eq!(
            bytes_of(serde_json::json!([decompress, packed, 17])),
            HELLO3,
            "round trip"
        );
        assert_eq!(
            bytes_of(serde_json::json!([decompress, cli, 17])),
            HELLO3,
            "the CLI vector"
        );
        let empty = codec::base64_encode(&bytes_of(serde_json::json!([compress, ""])));
        assert!(
            bytes_of(serde_json::json!([decompress, empty, 0])).is_empty(),
            "edge: empty input"
        );
        assert_eq!(
            eval(serde_json::json!([decompress, cli, 16])).unwrap(),
            Value::Null
        );
        let mut corrupt = codec::base64_decode(cli).unwrap();
        corrupt.truncate(corrupt.len() / 2);
        assert_eq!(
            eval(serde_json::json!([
                decompress,
                codec::base64_encode(&corrupt),
                1024
            ]))
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            eval(serde_json::json!([
                decompress,
                codec::base64_encode(b"not compressed at all"),
                1024
            ]))
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            eval(serde_json::json!([decompress, "%%", 1024])).unwrap(),
            Value::Null
        );
        for max in [serde_json::json!(-1), serde_json::json!(1.5)] {
            assert_eq!(
                eval(serde_json::json!([decompress, cli, max])).unwrap(),
                Value::Null
            );
        }
        assert!(
            eval(serde_json::json!([decompress, cli])).is_err(),
            "no implicit limit"
        );
        for typed in [
            serde_json::json!([decompress, cli, "17"]),
            serde_json::json!([compress, 42]),
        ] {
            assert!(
                eval(typed.clone()).is_err(),
                "the signature refuses {typed}"
            );
        }
    }

    #[test]
    fn gzip_round_trips_reads_the_cli_vector_and_refuses_past_the_limit() {
        compression_cases("gzip", GZIP_CLI);
        let twice = [
            codec::base64_decode(GZIP_CLI).unwrap(),
            codec::base64_decode(GZIP_CLI).unwrap(),
        ]
        .concat();
        assert_eq!(
            bytes_of(serde_json::json!([
                "gzip/decompress",
                codec::base64_encode(&twice),
                34
            ])),
            [HELLO3, HELLO3].concat(),
            "edge: two members"
        );
    }

    #[test]
    fn brotli_round_trips_reads_the_cli_vector_and_refuses_past_the_limit() {
        compression_cases("brotli", BROTLI_CLI);
    }

    #[test]
    fn control_the_two_formats_do_not_read_each_other() {
        assert_eq!(
            eval(serde_json::json!(["gzip/decompress", BROTLI_CLI, 1024])).unwrap(),
            Value::Null
        );
        assert_eq!(
            eval(serde_json::json!(["brotli/decompress", GZIP_CLI, 1024])).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn structured_codec_results_keep_plain_bytes_and_failure_codes() {
        for family in ["gzip", "brotli"] {
            let packed = eval(serde_json::json!([
                format!("{family}/compress"),
                "aGVsbG8="
            ]))
            .unwrap();
            let structured = eval(
                serde_json::json!([format!("{family}/compress"), "aGVsbG8=", { "result": true }]),
            )
            .unwrap();
            assert_eq!(structured.as_object().unwrap().get("data"), Some(&packed));
            let refused = eval(
                serde_json::json!([format!("{family}/decompress"), packed, 4, { "result": true }]),
            )
            .unwrap();
            assert_eq!(
                refused.as_object().unwrap().get("ok"),
                Some(&Value::Bool(false))
            );
            assert_eq!(
                refused.as_object().unwrap().get("code"),
                Some(&Value::string("output-limit"))
            );
            assert_eq!(refused.as_object().unwrap().get("data"), Some(&Value::Null));
        }
        for call in [
            serde_json::json!(["gzip/compress", "", { "level": 10 }]),
            serde_json::json!(["brotli/compress", "", { "quality": 12 }]),
            serde_json::json!(["brotli/compress", "", { "window": 9 }]),
            serde_json::json!(["gzip/compress", "", { "unknown": 1 }]),
            serde_json::json!(["gzip/compress", "%%"]),
        ] {
            assert_eq!(eval(call).unwrap(), Value::Null);
        }
        assert!(
            eval(serde_json::json!(["gzip/decompress", GZIP_CLI, 100, { "result": "true" }]))
                .is_err()
        );
    }

    #[test]
    fn pbkdf2_answers_the_rfc_vectors_as_bytes() {
        assert_eq!(
            pbkdf2_hex(b"password", b"salt", 1, 32),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            pbkdf2_hex(b"password", b"salt", 4096, 32),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
        assert_eq!(pbkdf2_hex(b"password", b"salt", 1, 40).len(), 80);
        assert_eq!(pbkdf2_hex(b"password", b"salt", 1, 1), "12");
    }

    #[test]
    fn pbkdf2_control_differs_by_salt_and_answers_null_for_bad_counts() {
        assert_ne!(
            pbkdf2_hex(b"password", b"pepper", 1, 32),
            pbkdf2_hex(b"password", b"salt", 1, 32)
        );
        let salt = codec::base64_encode(b"salt");
        let ctx = held("PW", "password");
        for (iterations, length) in [
            (0.0, 32.0),
            (1.5, 32.0),
            (-1.0, 32.0),
            (1.0, 0.0),
            (1.0, 2.5),
        ] {
            assert_eq!(
                eval_in(&ctx, serde_json::json!(["hash/pbkdf2", "PW", salt, iterations, length])).unwrap(),
                Value::Null
            );
        }
        assert_eq!(
            eval_in(&ctx, serde_json::json!(["hash/pbkdf2", "PW", "%%", 1, 32])).unwrap(),
            Value::Null
        );
        assert_eq!(
            eval(serde_json::json!(["hash/pbkdf2", "PW", salt, 1, 32])).unwrap(),
            Value::Null,
            "an evaluation holding no credential never derives from the name"
        );
        assert!(eval_in(&ctx, serde_json::json!(["hash/pbkdf2", serde_json::Value::Null, salt, 1, 32])).is_err());
    }

    #[test]
    fn md5_credential_hashes_the_held_value_then_the_suffix_and_is_null_without_it() {
        let ctx = held("PW", "pass");
        let form = |suffix: &str| serde_json::json!(["hash/md5-credential", "PW", suffix, "hex"]);
        let md5_hex = |bytes: &[u8]| codec::hex(&codec::md5(bytes));
        assert_eq!(text(eval_in(&ctx, form("word"))), md5_hex(b"password"));
        assert_ne!(text(eval_in(&ctx, form("word"))), text(eval_in(&ctx, form("words"))), "control: the suffix is hashed");
        assert_eq!(text(eval_in(&ctx, form(""))), md5_hex(b"pass"));
        assert_eq!(eval_in(&held("OTHER", "pass"), form("word")).unwrap(), Value::Null);
        assert_eq!(eval(form("word")).unwrap(), Value::Null);
        assert_eq!(eval_in(&ctx, serde_json::json!(["hash/md5-credential", "PW", "word", "base32"])).unwrap(), Value::Null, "as hash/md5 answers an unknown encoding");
        assert!(eval_in(&ctx, serde_json::json!(["hash/md5-credential", serde_json::Value::Null, "word", "hex"])).is_err());
    }

    #[test]
    fn credential_byte_length_counts_utf8_bytes_of_the_held_value_and_is_null_without_it() {
        let form = serde_json::json!(["credential/byte-length", "PW"]);
        assert_eq!(eval_in(&held("PW", "pass"), form.clone()).unwrap(), Value::Number(4.0));
        assert_eq!(eval_in(&held("PW", "pässwörd"), form.clone()).unwrap(), Value::Number(10.0), "bytes, not characters");
        assert_eq!(eval_in(&held("PW", ""), form.clone()).unwrap(), Value::Number(0.0));
        assert_eq!(eval_in(&held("OTHER", "pass"), form.clone()).unwrap(), Value::Null);
        assert_eq!(eval(form).unwrap(), Value::Null);
        assert!(eval_in(&held("PW", "pass"), serde_json::json!(["credential/byte-length", serde_json::Value::Null])).is_err());
    }

    #[test]
    fn credential_byte_length_with_an_encode_counts_the_encoded_bytes_and_refuses_an_unknown_one() {
        let value = "a b&c/é";
        let len = |encode: &str| direct(&held("PW", value), serde_json::json!(["credential/byte-length", "PW", encode])).unwrap();
        assert_eq!(len("base64"), Value::Number(12.0));
        assert_eq!(len("uri"), Value::Number(18.0));
        assert_eq!(len("form"), Value::Number(16.0), "a + for the space, %XX for the rest");
        assert_eq!(direct(&held("PW", "a b"), serde_json::json!(["credential/byte-length", "PW", "form"])).unwrap(), Value::Number(3.0));
        assert_eq!(direct(&held("PW", "a b"), serde_json::json!(["credential/byte-length", "PW", "uri"])).unwrap(), Value::Number(5.0));
        assert_eq!(direct(&held("OTHER", value), serde_json::json!(["credential/byte-length", "PW", "uri"])).unwrap(), Value::Null);
        assert!(direct(&held("PW", value), serde_json::json!(["credential/byte-length", "PW", "rot13"])).is_err());
        assert!(direct(&held("PW", value), serde_json::json!(["credential/byte-length", "PW", "uri", "x"])).is_err());
        assert_eq!(direct(&held("PW", value), serde_json::json!(["credential/byte-length", "PW"])).unwrap(), Value::Number(8.0), "control: no encode is the raw length");
    }

    #[test]
    fn a_null_text_operand_is_a_type_mismatch_and_a_text_one_is_answered() {
        for op in [
            "str/decode-uri-component",
            "str/uri-component-valid",
            "base64/valid",
        ] {
            assert!(eval(serde_json::json!([op, null])).is_err(), "{op}");
            assert!(eval(serde_json::json!([op, "abc"])).is_ok(), "{op}");
        }
        assert_eq!(
            eval(serde_json::json!(["str/uri-component-valid", "%E0%A4%A"])).unwrap(),
            Value::Bool(false)
        );
    }

    const RSA_N: &str = "pCJTqfijo+dyUDx+uHmap/Y5yXaRg99QNf+AUbAjWRKsgBhvqMknk2SpB9A40VwydKdtoHbWp0z4bHSNmlHooqeFd7mAxpmtsuumAiE+ICdkcPZ63j2OvqlrJna3xB4PX677BZhFYhDhYCjjlLTDwmZRBymA8vSCtDLQZ7MRkX1fxVHML+wJi1LzTwniItB/hoSKx8b4i0w4ZuesAB+/RPTjR8ktRGsUWyzW83Bcfg5IR+8bZLMNyx6XwsAuZ7nQ2+qJXSFXoq2O/a+jdtfagyJBGAD26wx6bnuReRg2x57t6nB3CYYUREhcAJAJR9BLKkNZgk/peUKeb8QHwQBgPw==";
    const RSA_SIGNATURE: &str = "RA4mgYzrg/dfjqlRbUcGMN4Vr7k7ChWG3Jsbpkz93OKGJfIJ8D8zpGCOvaMfc1WN0pWnwuPuSxHgsOMaC4bh1qH5tS1FJWFxL//Lg28IIrWHM/olBCAUXbhsqNvf3g7m50XNVmM8RvmMDZOXuBJkLm4GLAptJaSgUyK2pPFV0CCKx4zIFjtoL1ZvtZvwgT6er9VWheX+3wNm7MQwtHKYTH77z4XVi2K/+rkY7QNdh9GohExwK6cDy8sCuLG7Kjb1YykNxEcZxR8k/1X6NqZC1svDj1ghejKGi+Tkkf7nCfVH7lDIzE+FisrCetfZG8eNQ4ROWAmAA4gWv2Hjd+isWg==";
    const EC_X: &str = "DWCBVhKCGPAV0CVSa7Nu/svWxAWs1ejOo2PZPNjNAHE=";
    const EC_Y: &str = "786l0mh1J2aMm6STYLEz60poSi5F6aNJi4BnV6yCOMY=";
    const EC_SIGNATURE: &str = "eAQcvqokeZHzlZ0shvZjYSxtc12OnlR9IZgH9nCRSoqlNKyYQx0YNoLL0SpkJkGsbGfmF1a4OIfG0VncqUiwgQ==";

    fn verdict(form: serde_json::Value) -> String {
        match eval(form) {
            Ok(Value::String(s)) => s.into_inner(),
            other => panic!("expected a verdict, got {other:?}"),
        }
    }

    fn flipped(signature: &str) -> String {
        let mut bytes = codec::base64_decode(signature).expect("bytes");
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        codec::base64_encode(&bytes)
    }

    #[test]
    fn rsa_verify_answers_the_verdict_code() {
        let call = |n: &str, e: &str, message: &str, signature: &str| verdict(serde_json::json!(["rsa/verify", n, e, message, signature]));
        assert_eq!(call(RSA_N, "AQAB", "header.payload", RSA_SIGNATURE), "valid");
        assert_eq!(call(RSA_N, "AQAB", "header.payload", &flipped(RSA_SIGNATURE)), "mismatch");
        assert_eq!(call(RSA_N, "AQAB", "header.payloaD", RSA_SIGNATURE), "mismatch");
        assert_eq!(call("AQAB", "AQAB", "header.payload", RSA_SIGNATURE), "key-size");
        assert_eq!(call(RSA_N, "AQAB", "header.payload", "c2ln"), "signature-length");
        assert_eq!(call(RSA_N, "AQAB", "header.payload", RSA_N), "signature-range");
    }

    #[test]
    fn rsa_verify_refuses_an_operand_that_is_not_canonical_base64_and_raises_on_null() {
        for form in [
            serde_json::json!(["rsa/verify", "%%not base64", "AQAB", "header.payload", RSA_SIGNATURE]),
            serde_json::json!(["rsa/verify", RSA_N, "AR==", "header.payload", RSA_SIGNATURE]),
            serde_json::json!(["rsa/verify", RSA_N, "AQAB", "header.payload", &RSA_SIGNATURE[..RSA_SIGNATURE.len() - 1]]),
        ] {
            assert_eq!(verdict(form.clone()), "invalid", "{form}");
        }
        for position in 1..=4 {
            let mut form = serde_json::json!(["rsa/verify", RSA_N, "AQAB", "header.payload", RSA_SIGNATURE]);
            form[position] = serde_json::Value::Null;
            assert!(eval(form.clone()).is_err(), "{form}");
        }
        assert!(eval(serde_json::json!(["rsa/verify", RSA_N, "AQAB", "header.payload"])).is_err());
    }

    #[test]
    fn ecdsa_p256_verify_answers_the_verdict_code() {
        let call = |x: &str, y: &str, message: &str, signature: &str| verdict(serde_json::json!(["ecdsa/p256-verify", x, y, message, signature]));
        assert_eq!(call(EC_X, EC_Y, "header.payload", EC_SIGNATURE), "valid");
        assert_eq!(call(EC_X, EC_Y, "header.payload", &flipped(EC_SIGNATURE)), "mismatch");
        assert_eq!(call(EC_X, EC_Y, "header.payloaD", EC_SIGNATURE), "mismatch");
        assert_eq!(call("AQAB", EC_Y, "header.payload", EC_SIGNATURE), "length");
        assert_eq!(call(EC_X, EC_Y, "header.payload", "c2ln"), "length");
        assert_eq!(call(EC_Y, EC_X, "header.payload", EC_SIGNATURE), "point");
        assert_eq!(call(EC_X, EC_Y, "header.payload", &codec::base64_encode(&[0u8; 64])), "range");
    }

    #[test]
    fn ecdsa_p256_verify_refuses_an_operand_that_is_not_canonical_base64_and_raises_on_null() {
        assert_eq!(
            verdict(serde_json::json!(["ecdsa/p256-verify", "%%not base64", EC_Y, "header.payload", EC_SIGNATURE])),
            "invalid"
        );
        for position in 1..=4 {
            let mut form = serde_json::json!(["ecdsa/p256-verify", EC_X, EC_Y, "header.payload", EC_SIGNATURE]);
            form[position] = serde_json::Value::Null;
            assert!(eval(form.clone()).is_err(), "{form}");
        }
        assert!(eval(serde_json::json!(["ecdsa/p256-verify", EC_X, EC_Y, "header.payload"])).is_err());
    }

    const SIGN_RSA_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDBmj4cs/1X1KKS\nd7w4cQLXwY2/zQSivWFyZTFem1GZVnlg223x1KbrF+XtLGmIlWw4U6Ily/uiz645\nZFKwDJ4IRAGs89pnrAB8gR46c0aLRNYKfOpsu0ox0QZre8hgBQF5oUTdGXFQW4Sv\ndGVkM4zMtWCcb+nWWeM1+G86ghU57hjMj/5cnYEwv+waqAOnC7aMGQBNfol9lk4r\n48QKWa5TCibIbo3Hcs5UkqNZYsX+rJrUBtOk1f1/1fhXTAvWsMFudkcYH+M5hmif\nI+O20LVfOV7C2N4DhuWuk/sHHNyJVtwBnZjo3uAdEH2z1lK09JJSFwxkza6QYSRI\ndLC56SAlAgMBAAECggEALGnQhvAplc0TcItkVARk9Q8TkCUdw6GzabVaMoxqF0W1\nuakNG1W/5x3H4vV1zl4NAgz5nTci5pJDMypXJ8j1Ngs34S/d8juMrwNF5n3MeKWV\nfrlyY/hBSJVdpimy6YgscvUyoZA1JQyhr0iB/A8xZULUw36PA9wCGj8AcUknSm70\npQZHB+58X0JG+M+XlU6xW+Tb0V8r6CFGWSxhdOYaXwIBhdBJKvh1KiIHkCDPqX5i\nPsP09EsX7oDsS/+S/INVgqX/q89+ehPdzY19hXgWRD9sbH2h75ImIh/Axy52tJl/\nKCFptgFIf7WBuzJ93iMOVriCR+vncNSj1Gdm0pBq3wKBgQDx7kUsc23zRs8ca+30\n8OpMc81q/qcWBGzs+Fj941hdMRzYzUpk1+Re36Dj5PH1HPc6/h1c/Ip7c8dN1zds\nnJjbhCTpOMuLxhXy81jtWwVr9O4arc0rKH5ZjrDAmTeGtoPMhFjxKdWuljrB/1VA\ndZVhp2S4DPzPJcYu9RUs0JkkvwKBgQDM3H0Z6qiJwUSXVka9kY8rv0ntjr76UUWI\n+E7aHvENElt/YYFeaAG+Suib+bEJ6yqfJlrfF2Gut5PrC14jc9heO2CKkHa5R/8M\nzNALNZ3YSYwAaGlRLrAlRhc7Xe2uPww+Nev4X3O+NUO5MKgLzxgBzWjl+ND6K9Ck\nrsOon43AGwKBgQCsz5MPvmASf0jft2ShKxlhhPJ9c+sr+ftIhdkjeaqb3sIJRxLV\n17Tj4/+L6fS/LnKW6/9TdX0B0+DQhGOtrGovm0O2aABVFiiFgzfJS9QimjEeU3mT\nU3h1RkyRNqCIFIUuqHbTxRtCe0L7YgSmZ5dNywFRys0mtofK8PuwKEzMBwKBgQDJ\nP20SEajBsv/r35Cc16qbIk7AtTM9eqthk/T6Z90Lp1YFO8c389qKktIRr+fQQ5pa\nP/aTJEgMuEDybPdswnfykkgTtzk6aNTQQT+7U0+d0xpaqDeVzdSyuTlHU82TGFKx\npo0KMNLmLzM5cOgUubvuwVhkWtsIeBR+Q0TomN1KswKBgGtczq6Jm7Ic4+WZGzh7\nNVqwdthUdR5EdBjxi5I9SVIS1Rb6pH4Y2cUOBGCz55STj4heV3d0IRS0QCw3TtFi\n0coDp2D6a2eEZDeqdywBQVg8NYpKJI74XyXu+Ogkn0T3vQZtN+BH1fHrTfbSdTa/\nAM812eZIeiLOTXTbKy88Y2Xy\n-----END PRIVATE KEY-----\n";
    const SIGN_RSA_N: &str = "wZo+HLP9V9Sikne8OHEC18GNv80Eor1hcmUxXptRmVZ5YNtt8dSm6xfl7SxpiJVsOFOiJcv7os+uOWRSsAyeCEQBrPPaZ6wAfIEeOnNGi0TWCnzqbLtKMdEGa3vIYAUBeaFE3RlxUFuEr3RlZDOMzLVgnG/p1lnjNfhvOoIVOe4YzI/+XJ2BML/sGqgDpwu2jBkATX6JfZZOK+PEClmuUwomyG6Nx3LOVJKjWWLF/qya1AbTpNX9f9X4V0wL1rDBbnZHGB/jOYZonyPjttC1XzlewtjeA4blrpP7BxzciVbcAZ2Y6N7gHRB9s9ZStPSSUhcMZM2ukGEkSHSwuekgJQ==";
    const SIGN_RSA_SIGNATURE: &str = "ZNheFwSQUoc3hijIwW3RCdNxljDrGANFey5HEtyMvYys8RMSrC3Unkq7ya6CpBJEltkF6/tpaBoglMlH9TSxZolEThukPFL8+vtR7EEch6I4oceaDqjOE6lxhKJfbU3v8elFyaMaxByOxklNcoKnqzNLBdH/waaJhkyLHg9gQ0beE5L1aKe90US3pjdAO3RCPp3kWUHeQSEm697MS5DJjlW/m1G8292iJaYf53B9hPPP9XcC9EVvRRf57ZwJJ3/RnVexo4UFEPkyqvmaPzL6h324ArZdV2veCtloWOG+fhOWM2LzDKRJwUS/7u8mdcmX8Z/ETOkbXQ946nfuXHOXLQ==";
    const SIGN_EC_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgmw9yTiz7OigR+moX\newgXsK22MQNuX+kaIXWFYCkTrWOhRANCAAQR4vtdQBhGwJ5fkkPa7e+gusRThJWP\nfyd8sRcpFm95DUKDGQqcgdOUFry+OqdrGs+pLubBE9jFwRtIf63TxheS\n-----END PRIVATE KEY-----\n";
    const SIGN_EC_PUBLIC: &str = "BBHi+11AGEbAnl+SQ9rt76C6xFOElY9/J3yxFykWb3kNQoMZCpyB05QWvL46p2saz6ku5sET2MXBG0h/rdPGF5I=";

    fn held(name: &str, value: &str) -> BindingContext {
        let mut ctx = BindingContext::default().with_secret(name, value.to_string());
        ctx.set_sealed_outputs(seeded(0x5e));
        ctx
    }

    fn seeded(byte: u8) -> crate::evaluator::context::SealedOutputs {
        crate::evaluator::context::SealedOutputs::new(move |_, _, compute| Ok(compute([byte; 32])))
    }

    fn direct(ctx: &BindingContext, form: serde_json::Value) -> EvalResult {
        let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).expect("s-expression");
        let SExpression::Array(items) = &expr else { panic!("a call form") };
        CredentialByteLengthOp.evaluate(&items[1..], ctx)
    }

    fn eval_in(ctx: &BindingContext, form: serde_json::Value) -> EvalResult {
        let expr: SExpression = orbital_core_base::json_value::from_json_value(&form).expect("s-expression");
        eval_expr(&expr, ctx)
    }

    fn wire(result: EvalResult) -> String {
        match result {
            Ok(Value::Bytes(b)) => codec::base64_encode(&b),
            other => panic!("expected bytes, got {other:?}"),
        }
    }

    fn text(result: EvalResult) -> String {
        match result {
            Ok(Value::String(s)) => s.into_inner(),
            other => panic!("expected a string, got {other:?}"),
        }
    }

    const JEFE_MESSAGE: &str = "what do ya want for nothing?";
    const JEFE_SHA256: &str = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";

    #[test]
    fn hmac_sha_credential_form_reads_its_key_from_the_held_credential_and_is_null_without_it() {
        let form = serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", JEFE_MESSAGE, "hex"]);
        assert_eq!(text(eval_in(&held("SIGNING", "Jefe"), form.clone())), JEFE_SHA256);
        assert_eq!(eval_in(&held("OTHER", "Jefe"), form.clone()).unwrap(), Value::Null);
        assert_eq!(eval(form).unwrap(), Value::Null, "an evaluation holding no credential never signs with the name as a key");
        let bad = serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "m", "base32"]);
        assert!(eval_in(&held("SIGNING", "Jefe"), bad).is_err());
    }

    #[test]
    fn hmac_sha_bytes_form_takes_a_bytes_key_and_never_asks_for_a_secret() {
        let jefe = codec::base64_encode(b"Jefe");
        let form = serde_json::json!(["hmac/sha", 256, "bytes", jefe, JEFE_MESSAGE, "hex"]);
        assert_eq!(text(eval(form.clone())), JEFE_SHA256);
        assert_eq!(text(eval_in(&held(&jefe, "not-the-key"), form)), JEFE_SHA256, "a held credential named like the key text is never read by the bytes form");
        assert_eq!(eval(serde_json::json!(["hmac/sha", 256, "bytes", "%not base64", "m", "hex"])).unwrap(), Value::Null);
        assert!(eval(serde_json::json!(["hmac/sha", 256, "bytes", serde_json::Value::Null, "m", "hex"])).is_err());
    }

    #[test]
    fn hmac_sha_the_same_key_text_is_a_credential_name_in_one_form_and_base64_in_the_other() {
        let ctx = held("SmVmZQ==", "other-key");
        let credential = serde_json::json!(["hmac/sha", 256, "credential", "SmVmZQ==", JEFE_MESSAGE, "hex"]);
        let bytes = serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", JEFE_MESSAGE, "hex"]);
        let by_credential = text(eval_in(&ctx, credential.clone()));
        assert_ne!(by_credential, JEFE_SHA256, "credential form: the key is the held value, not the decoded name");
        assert_eq!(by_credential, text(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, "bytes", codec::base64_encode(b"other-key"), JEFE_MESSAGE, "hex"]))));
        assert_eq!(text(eval_in(&ctx, bytes)), JEFE_SHA256, "bytes form: the key is the decoded text");
        assert_eq!(eval(credential).unwrap(), Value::Null, "control: nothing held, nothing signed");
    }

    #[test]
    fn hmac_sha_rejects_a_bad_key_form_a_prefix_in_bytes_form_and_extra_operands() {
        let ctx = held("SIGNING", "Jefe");
        for form in ["base64", "Credential", ""] {
            assert!(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, form, "SIGNING", "m", "hex"])).is_err(), "{form:?}");
        }
        assert!(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", "m", "hex", "text", "AWS4"])).is_err());
        assert!(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", "m", "hex", "text", ""])).is_err());
        assert!(matches!(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "m", "hex", "text", "AWS4"])), Ok(Value::String(_))), "control: a prefix is the credential form's");
        assert!(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "m", "hex", "text", "AWS4", "extra"])).is_err());
        assert_eq!(eval_in(&ctx, serde_json::json!(["hmac/sha", 224, "credential", "SIGNING", "m", "hex"])).unwrap(), Value::Null, "another bit count answers null");
    }

    #[test]
    fn hmac_sha_prefix_joins_the_credential_value_into_the_key_and_the_value_stays_out_of_the_result() {
        const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        let ctx = held("SIGNING", SECRET);
        let k_date = |ctx: &BindingContext| eval_in(ctx, serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "20150830", "hex", "text", "AWS4"]));
        assert_eq!(text(k_date(&ctx)), "0138c7a6cbd60aa727b2f653a522567439dfb9f3e72b21f9b25941a42f04a7cd");
        let chain = serde_json::json!(["hmac/sha", 256, "bytes",
            ["hmac/sha", 256, "bytes",
                ["hmac/sha", 256, "bytes",
                    ["hmac/sha", 256, "credential", "SIGNING", "20150830", "base64", "text", "AWS4"], "us-east-1", "base64"],
                "iam", "base64"],
            "aws4_request", "hex"]);
        assert_eq!(text(eval_in(&ctx, chain)), "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9");
        let plain = serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "20150830", "hex"]);
        assert_ne!(text(eval_in(&ctx, plain.clone())), text(k_date(&ctx)), "control: no prefix signs under the bare value");
        let empty = serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "20150830", "hex", "text", ""]);
        assert_eq!(text(eval_in(&ctx, empty)), text(eval_in(&ctx, plain)));
        assert_eq!(k_date(&BindingContext::default()).unwrap(), Value::Null, "a credential that is not held never signs under the prefix alone");
        assert!(eval_in(&ctx, serde_json::json!(["hmac/sha", 256, "credential", "SIGNING", "m", "base32", "text", "AWS4"])).is_err());
    }

    #[test]
    fn hmac_sha_input_bytes_decodes_the_message_in_both_key_forms_and_matches_rfc_4231() {
        for (key, message, want) in [
            ("CwsLCwsLCwsLCwsLCwsLCwsLCws=", "SGkgVGhlcmU=", "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"),
            ("SmVmZQ==", "d2hhdCBkbyB5YSB3YW50IGZvciBub3RoaW5nPw==", JEFE_SHA256),
            ("qqqqqqqqqqqqqqqqqqqqqqqqqqo=", "3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d0=", "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"),
            ("AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGQ==", "zc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc0=", "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"),
        ] {
            let form = serde_json::json!(["hmac/sha", 256, "bytes", key, message, "hex", "bytes"]);
            assert_eq!(text(eval(form)), want, "{key}");
            let raw = String::from_utf8(codec::base64_decode(key).unwrap()).unwrap_or_default();
            if !raw.is_empty() && !raw.contains('\u{0}') && raw.is_ascii() {
                let credential = serde_json::json!(["hmac/sha", 256, "credential", "K", message, "hex", "bytes"]);
                assert_eq!(text(eval_in(&held("K", &raw), credential)), want, "credential form agrees: {key}");
            }
        }
        let as_text = serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", JEFE_MESSAGE, "hex", "text"]);
        assert_eq!(text(eval(as_text)), JEFE_SHA256, "control: text is the default reading");
        let base64_text = serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", "d2hhdCBkbyB5YSB3YW50IGZvciBub3RoaW5nPw==", "hex"]);
        assert_ne!(text(eval(base64_text)), JEFE_SHA256, "control: without input the message is text");
        assert_eq!(eval(serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", "%not base64", "hex", "bytes"])).unwrap(), Value::Null);
        assert_eq!(eval(serde_json::json!(["hmac/sha", 256, "bytes", "SmVmZQ==", "m", "hex", "octets"])).unwrap(), Value::Null);
    }

    #[test]
    fn ecdsa_p256_sign_matches_rfc6979_and_verifies_under_the_public_key() {
        const RFC6979_KEY: &str = "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721";
        let mut der = codec::hex_decode("3041020100301306072a8648ce3d020106082a8648ce3d030107042730250201010420").expect("hex");
        der.extend(codec::hex_decode(RFC6979_KEY).expect("hex"));
        let body = codec::base64_encode(&der);
        let (first, rest) = body.split_at(64);
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{first}\n{rest}\n-----END PRIVATE KEY-----\n");
        let signature = wire(eval_in(&held("EC", &pem), serde_json::json!(["ecdsa/p256-sign", "EC", "sample"])));
        let raw = codec::base64_decode(&signature).expect("base64");
        assert_eq!(
            codec::hex(&raw),
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8"
        );
        let public = codec::base64_decode(SIGN_EC_PUBLIC).expect("base64");
        let (x, y) = (codec::base64_encode(&public[1..33]), codec::base64_encode(&public[33..65]));
        let ctx = held("EC", SIGN_EC_PEM);
        let first = wire(eval_in(&ctx, serde_json::json!(["ecdsa/p256-sign", "EC", "header.payload"])));
        assert_eq!(first, wire(eval_in(&ctx, serde_json::json!(["ecdsa/p256-sign", "EC", "header.payload"]))), "RFC 6979 is deterministic");
        assert_eq!(verdict(serde_json::json!(["ecdsa/p256-verify", x, y, "header.payload", first])), "valid");
        assert_eq!(verdict(serde_json::json!(["ecdsa/p256-verify", x, y, "header.payloaD", first])), "mismatch");
    }

    #[test]
    fn ecdsa_p256_sign_is_null_without_a_key_and_for_a_key_that_is_not_pkcs8_ec() {
        let form = serde_json::json!(["ecdsa/p256-sign", "EC", "m"]);
        assert_eq!(eval(form.clone()).unwrap(), Value::Null);
        assert_eq!(eval_in(&held("EC", "not a pem"), form.clone()).unwrap(), Value::Null);
        assert_eq!(eval_in(&held("EC", SIGN_RSA_PEM), form.clone()).unwrap(), Value::Null, "an RSA key is not an EC key");
        assert!(eval_in(&held("EC", SIGN_EC_PEM), serde_json::json!(["ecdsa/p256-sign", serde_json::Value::Null, "m"])).is_err());
    }

    #[test]
    fn rsa_sign_matches_openssl_and_verifies_under_the_public_key() {
        let ctx = held("RSA", SIGN_RSA_PEM);
        let signature = wire(eval_in(&ctx, serde_json::json!(["rsa/sign", "RSA", "sign me"])));
        assert_eq!(signature, SIGN_RSA_SIGNATURE, "PKCS#1 v1.5 is deterministic: blinding must not change the bytes");
        let mut other = held("RSA", SIGN_RSA_PEM);
        other.set_sealed_outputs(seeded(1));
        assert_eq!(wire(eval_in(&other, serde_json::json!(["rsa/sign", "RSA", "sign me"]))), SIGN_RSA_SIGNATURE);
        assert_eq!(verdict(serde_json::json!(["rsa/verify", SIGN_RSA_N, "AQAB", "sign me", signature])), "valid");
        assert_eq!(verdict(serde_json::json!(["rsa/verify", SIGN_RSA_N, "AQAB", "sign mE", signature])), "mismatch");
    }

    #[test]
    fn rsa_sign_is_null_without_a_key_and_for_a_key_that_is_not_pkcs8_rsa_and_needs_an_entropy_source() {
        let form = serde_json::json!(["rsa/sign", "RSA", "m"]);
        assert_eq!(eval(form.clone()).unwrap(), Value::Null);
        assert_eq!(eval_in(&held("RSA", SIGN_EC_PEM), form.clone()).unwrap(), Value::Null);
        let no_entropy = BindingContext::default().with_secret("RSA", SIGN_RSA_PEM.to_string());
        assert!(eval_in(&no_entropy, form).is_err(), "blinding needs the kernel's sealed boundary");
        assert!(eval_in(&held("RSA", SIGN_RSA_PEM), serde_json::json!(["rsa/sign", "RSA", serde_json::Value::Null])).is_err());
    }

    #[test]
    fn ecdh_p256_ephemeral_answers_the_public_key_and_the_shared_secret_from_one_seed() {
        let ctx = held("UNUSED", "x");
        let form = serde_json::json!(["ecdh/p256-ephemeral", SIGN_EC_PUBLIC]);
        let Ok(Value::Object(fields)) = eval_in(&ctx, form.clone()) else { panic!("expected an exchange") };
        let field = |name: &str| match fields.get(name) {
            Some(Value::Bytes(b)) => b.to_vec(),
            other => panic!("{name}: {other:?}"),
        };
        let (public, shared) = (field("public"), field("shared"));
        assert_eq!((public.len(), public[0], shared.len()), (65, 4, 32));
        let again = eval_in(&ctx, form.clone()).unwrap();
        assert_eq!(again, Value::Object(fields.clone()), "one seed, one ephemeral key");
        let mut other = held("UNUSED", "x");
        other.set_sealed_outputs(seeded(2));
        assert_ne!(eval_in(&other, form).unwrap(), again, "another seed, another key");
        let unseeded = BindingContext::default();
        assert!(eval_in(&unseeded, serde_json::json!(["ecdh/p256-ephemeral", SIGN_EC_PUBLIC])).is_err());
    }

    #[test]
    fn ecdh_p256_ephemeral_is_null_for_a_peer_that_is_not_a_curve_point_or_not_base64() {
        let ctx = held("UNUSED", "x");
        let off_curve = codec::base64_encode(&[4u8; 65]);
        assert_eq!(eval_in(&ctx, serde_json::json!(["ecdh/p256-ephemeral", off_curve])).unwrap(), Value::Null);
        assert_eq!(eval_in(&ctx, serde_json::json!(["ecdh/p256-ephemeral", "%not base64"])).unwrap(), Value::Null);
        assert!(eval_in(&ctx, serde_json::json!(["ecdh/p256-ephemeral", serde_json::Value::Null])).is_err());
    }

    #[test]
    fn aes_gcm_seal_and_open_match_the_nist_vector_and_refuse_a_forged_tag() {
        let zero16 = codec::base64_encode(&[0u8; 16]);
        let zero12 = codec::base64_encode(&[0u8; 12]);
        let empty = codec::base64_encode(&[]);
        let sealed = wire(eval(serde_json::json!(["aes-gcm/seal", zero16, zero12, zero16, empty])));
        assert_eq!(
            codec::hex(&codec::base64_decode(&sealed).expect("base64")),
            "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf"
        );
        assert_eq!(wire(eval(serde_json::json!(["aes-gcm/open", zero16, zero12, sealed, empty]))), zero16);
        let mut forged = codec::base64_decode(&sealed).expect("base64");
        forged[0] ^= 1;
        assert_eq!(
            eval(serde_json::json!(["aes-gcm/open", zero16, zero12, codec::base64_encode(&forged), empty])).unwrap(),
            Value::Null
        );
        let aad = codec::base64_encode(b"a");
        assert_eq!(eval(serde_json::json!(["aes-gcm/open", zero16, zero12, sealed, aad])).unwrap(), Value::Null, "the aad is bound");
        let short = codec::base64_encode(&[0u8; 15]);
        assert_eq!(eval(serde_json::json!(["aes-gcm/seal", short, zero12, zero16, empty])).unwrap(), Value::Null);
        assert_eq!(eval(serde_json::json!(["aes-gcm/seal", zero16, short, zero16, empty])).unwrap(), Value::Null);
        for position in 1..=4 {
            let mut form = serde_json::json!(["aes-gcm/seal", zero16, zero12, zero16, empty]);
            form[position] = serde_json::Value::Null;
            assert!(eval(form.clone()).is_err(), "{form}");
        }
    }

    #[test]
    fn bytes_values_are_accepted_wherever_base64_text_is_and_results_are_bytes() {
        let mut ctx = BindingContext::default();
        ctx.set_local("b", Value::bytes(b"abc".to_vec()));
        assert_eq!(
            text(eval_in(&ctx, serde_json::json!(["hash/sha", 256, "@b", "hex", "bytes"]))),
            ABC
        );
        assert_eq!(text(eval_in(&ctx, serde_json::json!(["hash/md5", "@b", "hex"]))), "900150983cd24fb0d6963f7d28e17f72");
        let zero16 = Value::bytes(vec![0u8; 16]);
        ctx.set_local("k", zero16.clone());
        ctx.set_local("n", Value::bytes(vec![0u8; 12]));
        ctx.set_local("e", Value::bytes(Vec::new()));
        let sealed = eval_in(&ctx, serde_json::json!(["aes-gcm/seal", "@k", "@n", "@k", "@e"])).unwrap();
        assert!(matches!(sealed, Value::Bytes(_)));
        ctx.set_local("s", sealed);
        assert_eq!(eval_in(&ctx, serde_json::json!(["aes-gcm/open", "@k", "@n", "@s", "@e"])).unwrap(), zero16);
        assert!(
            eval_in(&ctx, serde_json::json!(["hash/sha", 256, "@b", "hex"])).is_err(),
            "control: bytes are not text input"
        );
    }

    #[test]
    fn codec_crc_is_an_int_and_tar_and_codec_data_are_bytes() {
        let structured = eval(serde_json::json!(["gzip/compress", "aGVsbG8=", { "result": true }])).unwrap();
        let fields = structured.as_object().unwrap();
        assert!(matches!(fields.get("crc"), Some(Value::Int(_))));
        assert!(matches!(fields.get("data"), Some(Value::Bytes(_))));
    }

    // PROVE lane, G-ORBITAL-CORE-108..112: red tests state the missing capability with published vectors. Operator names for the
    // new primitives (ecdsa/p384-verify, ed25519/verify, rsa-pss/verify) are placeholders pending an owner ruling.
    const G112_PSS_SIGNATURE: &str = "pVqynRz4FGNxWXoIKr8r0FOX7fXgoaO6miX+YGf/4JYE94oOI6uWiAcSt8ubmiVvm9MDiSnOyQTrQrKOVI3wQ3HSfftVoGqyZNnTg2+7eCzgVJB31t44k7KHztmZoTfQJXnSx0rWLT1+HjUVI0G91pBo4KRwMwjjHihMtoCd98ecMFM1MreCaXvX9PRF/iLstxyKbgxHBGGZdEwHp8ldsYRsxs0W46bDQeBHzu+6Pa63FebgOYFFY7kVntqYwIzI+LeByIOdSnXf0uNuBg5M2ai3eLsKE8EWb07jFKThNADIWuzhd6sbWn+DXZv5iwNEuXa4slKgY05o56Bn1zdb4w==";
    const G110_P384_X: &str = "yd9yXA0fkWGXEtFBoAnQFpUyvBp+sGiTpARdOXHSuh2N9VSV6DsaHz5lowkbiVLj";
    const G110_P384_Y: &str = "x3DiU/NXVERvT2s1IuTCNtx9Y3o/maWza5d3j5Rom8aVgJQZAHqmI8CnMP87Vw7I";
    const G110_P384_SIGNATURE: &str = "kAc02ujFHAJL+PPOvC3nAIZLmzebZCawi6I0DZYw5Irdj+WDRQX47HSX5F0JNPG7IIr39eEbOlWL484mcopoNoXg6osQQpiXDUImKKeJDxxUMSET7jbYgNCtUf22KIP3";

    #[test]
    fn g_orbital_core_108_hash_sha_answers_384_and_1() {
        let sha = |bits: i64| eval(serde_json::json!(["hash/sha", bits, "abc", "hex"]));
        assert_eq!(
            sha(384).ok(),
            Some(Value::string("cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7")),
            "FIPS 180-4 SHA-384(abc)"
        );
        assert_eq!(sha(1).ok(), Some(Value::string("a9993e364706816aba3e25717850c26c9cd0d89d")), "FIPS 180-4 SHA-1(abc)");
    }

    #[test]
    fn g_orbital_core_108_control_hash_sha_256_and_512_are_answered_and_unsupported_counts_are_null() {
        assert_eq!(sha256(serde_json::json!(["hash/sha", 256, "abc", "hex"])), ABC);
        assert!(matches!(eval(serde_json::json!(["hash/sha", 512, "abc", "hex"])), Ok(Value::String(_))));
        assert_eq!(eval(serde_json::json!(["hash/sha", 224, "abc", "hex"])).ok(), Some(Value::Null));
        assert_eq!(eval(serde_json::json!(["hash/sha", 160, "abc", "hex"])).ok(), Some(Value::Null));
    }

    #[test]
    fn g_orbital_core_109_hmac_sha_answers_the_rfc_vectors_at_every_bit_count_in_both_key_forms() {
        let message = "what do ya want for nothing?";
        for (bits, expected) in [
            (1, "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"),
            (256, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"),
            (
                384,
                "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649",
            ),
            (
                512,
                "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737",
            ),
        ] {
            assert_eq!(eval(serde_json::json!(["hmac/sha", bits, "bytes", "SmVmZQ==", message, "hex"])).ok(), Some(Value::string(expected)), "bytes, {bits} (RFC 2202 / 4231 case 2)");
            let credential = serde_json::json!(["hmac/sha", bits, "credential", "K", message, "hex"]);
            assert_eq!(eval_in(&held("K", "Jefe"), credential).ok(), Some(Value::string(expected)), "credential, {bits}");
        }
    }

    #[test]
    fn g_orbital_core_109_control_hmac_sha_a_different_bit_count_signs_differently() {
        let at = |bits: i64| eval(serde_json::json!(["hmac/sha", bits, "bytes", "SmVmZQ==", "m", "hex"])).unwrap();
        assert_ne!(at(256), at(512));
        assert_eq!(at(160), Value::Null);
    }

    #[test]
    fn g_orbital_core_110_ecdsa_p384_verifies_an_es384_signature() {
        let form = serde_json::json!(["ecdsa/p384-verify", G110_P384_X, G110_P384_Y, "header.payload", G110_P384_SIGNATURE]);
        assert_eq!(eval(form).ok(), Some(Value::string("valid")), "openssl-made ECDSA P-384 / SHA-384 raw r||s signature");
    }

    #[test]
    fn g_orbital_core_110_control_p256_verify_refuses_a_p384_key() {
        let verdict = verdict(serde_json::json!(["ecdsa/p256-verify", G110_P384_X, G110_P384_Y, "header.payload", G110_P384_SIGNATURE]));
        assert_ne!(verdict, "valid");
    }

    #[test]
    fn g_orbital_core_111_ed25519_verifies_the_rfc_8032_vector() {
        let form = serde_json::json!([
            "ed25519/verify",
            "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
            "",
            "5VZDAMNgrHKQhuLMgG6CioSHfx645dl02HPgZSJJAVVfuIIVkKM7rMYeOXAc+bRr0lv18FlbviRlUUFDjnoQCw=="
        ]);
        assert_eq!(eval(form).ok(), Some(Value::string("valid")), "RFC 8032 section 7.1 test 1 (empty message)");
    }

    #[test]
    fn g_orbital_core_112_rsa_pss_verifies_a_pss_sha256_signature() {
        let form = serde_json::json!(["rsa-pss/verify", SIGN_RSA_N, "AQAB", "header.payload", G112_PSS_SIGNATURE]);
        assert_eq!(eval(form).ok(), Some(Value::string("valid")), "openssl RSASSA-PSS SHA-256, salt 32, same key as rsa/sign");
    }

    #[test]
    fn g_orbital_core_112_rsa_verify_is_pkcs1_v15_only_so_a_valid_pss_signature_is_a_mismatch() {
        let verdict = verdict(serde_json::json!(["rsa/verify", SIGN_RSA_N, "AQAB", "header.payload", G112_PSS_SIGNATURE]));
        assert_eq!(verdict, "mismatch", "rsa/verify has arity 4 and no padding selector: a PSS signature cannot verify through it");
    }
}
