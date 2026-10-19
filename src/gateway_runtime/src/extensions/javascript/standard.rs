//! Deliberately bounded njs compatibility layer, not an OS/Node.js loader.
use super::ScriptConfig;
use crate::{Error, Result};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use flate2::{
    Compression,
    read::{DeflateEncoder, GzEncoder, MultiGzDecoder, ZlibEncoder},
};
use ring::{
    aead, digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use rquickjs::{
    Ctx, IntoJs, Object, TypedArray, Value,
    loader::{BuiltinLoader, BuiltinResolver},
    prelude::{Func, Promised},
};
use serde_json::{Value as Json, json};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

fn err(message: impl std::fmt::Display) -> rquickjs::Error {
    rquickjs::Error::new_from_js_message("standard library", "value", message.to_string())
}

enum Output {
    Bytes(Vec<u8>),
    Text(String),
    Number(usize),
    Signed(i64),
    Bool(bool),
    Json(Json),
    Null,
}
impl<'js> IntoJs<'js> for Output {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        match self {
            // QuickJS must own/account the backing store. External Vec-backed
            // ArrayBuffers would bypass its heap budget when retained by JS.
            Self::Bytes(v) => TypedArray::new_copy(ctx.clone(), &v).map(TypedArray::into_value),
            Self::Text(v) => v.into_js(ctx),
            Self::Number(v) => v.into_js(ctx),
            Self::Signed(v) => v.into_js(ctx),
            Self::Bool(v) => v.into_js(ctx),
            Self::Json(v) => super::engine::to_js(ctx, &v, 0).map_err(err),
            Self::Null => Ok(Value::new_null(ctx.clone())),
        }
    }
}

struct Grant {
    file: Mutex<File>,
    read: bool,
    write: bool,
}
/// Resolved once at installation: scripts never resolve user-supplied OS paths.
pub(super) struct Capabilities {
    files: HashMap<String, Arc<Grant>>,
    env: Json,
    // Shared across VMs; cancellation cannot release an in-flight OS operation.
    slots: Arc<Semaphore>,
}
impl Capabilities {
    pub(super) fn open(config: &ScriptConfig, base: &Path) -> Result<Arc<Self>> {
        let mut rights: HashMap<&str, (bool, bool)> = HashMap::new();
        for p in &config.filesystem.read_files {
            rights.entry(p).or_default().0 = true;
        }
        for p in &config.filesystem.write_files {
            rights.entry(p).or_default().1 = true;
        }
        let mut files = HashMap::new();
        for (name, (read, write)) in rights {
            let path = base.join(name).canonicalize()?;
            // No create/truncate and no directory/device/FIFO capabilities.
            if !path.metadata()?.is_file() {
                return Err(Error::Config(
                    "JS filesystem grants require existing regular files".into(),
                ));
            }
            let file = OpenOptions::new().read(read).write(write).open(path)?;
            if !file.metadata()?.is_file() {
                return Err(Error::Config("JS filesystem grant changed type".into()));
            }
            files.insert(
                name.to_owned(),
                Arc::new(Grant {
                    file: Mutex::new(file),
                    read,
                    write,
                }),
            );
        }
        let mut env = serde_json::Map::new();
        let mut bytes = 0usize;
        for name in &config.allow_env {
            if let Ok(value) = std::env::var(name) {
                bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
                if bytes > config.max_value_bytes {
                    return Err(Error::Limit("JS environment snapshot"));
                }
                env.insert(name.clone(), Json::String(value));
            }
        }
        Ok(Arc::new(Self {
            files,
            env: Json::Object(env),
            slots: Arc::new(Semaphore::new(config.filesystem.max_concurrent)),
        }))
    }
}

#[derive(Clone)]
enum HashContext {
    Hash(digest::Context),
    Hmac(hmac::Context),
}
struct Decoder {
    inner: encoding_rs::Decoder,
    fatal: bool,
}
struct Native {
    limit: usize,
    hashes: Mutex<HashMap<usize, HashContext>>,
    decoders: Mutex<HashMap<usize, Decoder>>,
    next: AtomicUsize,
}
fn bytes<'a>(a: &'a TypedArray<'_, u8>) -> rquickjs::Result<&'a [u8]> {
    a.as_bytes().ok_or_else(|| err("detached buffer"))
}
fn algorithm(name: &str) -> rquickjs::Result<&'static digest::Algorithm> {
    match name.to_ascii_lowercase().replace('-', "").as_str() {
        "sha1" => Ok(&digest::SHA1_FOR_LEGACY_USE_ONLY),
        "sha256" => Ok(&digest::SHA256),
        "sha384" => Ok(&digest::SHA384),
        "sha512" => Ok(&digest::SHA512),
        _ => Err(err("unsupported digest; use SHA-1/256/384/512")),
    }
}
fn hmac_algorithm(name: &str) -> rquickjs::Result<hmac::Algorithm> {
    Ok(match algorithm(name)?.output_len() {
        20 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        32 => hmac::HMAC_SHA256,
        48 => hmac::HMAC_SHA384,
        _ => hmac::HMAC_SHA512,
    })
}
// Require StreamEnd and full input consumption: Read adapters may otherwise
// accept a truncated raw/zlib stream as EOF. Grow in bounded chunks, not limit-sized
// allocations for every tiny SSE value.
fn inflate(data: &[u8], zlib_header: bool, limit: usize) -> rquickjs::Result<Vec<u8>> {
    let mut decoder = flate2::Decompress::new(zlib_header);
    let mut out = Vec::new();
    loop {
        let before = (decoder.total_in(), decoder.total_out());
        if out.len() == out.capacity() {
            let target = if out.capacity() == 0 {
                data.len().saturating_mul(2).clamp(64, 8192)
            } else {
                out.capacity().saturating_mul(2)
            }
            .min(limit + 1);
            out.reserve_exact(target - out.len());
        }
        let status = decoder
            .decompress_vec(
                &data[before.0 as usize..],
                &mut out,
                flate2::FlushDecompress::None,
            )
            .map_err(err)?;
        if out.len() > limit {
            return Err(err("decompressed output exceeds byte budget"));
        }
        if status == flate2::Status::StreamEnd {
            if decoder.total_in() as usize != data.len() {
                return Err(err("trailing compressed data"));
            }
            return Ok(out);
        }
        if before == (decoder.total_in(), decoder.total_out()) {
            return Err(err("truncated or invalid compressed stream"));
        }
    }
}
fn bounded_read(reader: impl Read, limit: usize) -> rquickjs::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .map_err(err)?;
    if output.len() > limit {
        return Err(err("standard library output exceeds byte budget"));
    }
    Ok(output)
}
impl Native {
    fn check(&self, size: usize) -> rquickjs::Result<()> {
        if size > self.limit {
            Err(err("standard library input exceeds byte budget"))
        } else {
            Ok(())
        }
    }
    fn output(&self, v: Output) -> rquickjs::Result<Output> {
        let len = match &v {
            Output::Text(s) => s.len(),
            Output::Bytes(b) => b.len(),
            _ => 0,
        };
        self.check(len)?;
        Ok(v)
    }
    fn encode(&self, text: String, encoding: String) -> rquickjs::Result<Output> {
        self.check(text.len())?;
        let out = match encoding.as_str() {
            "utf8" => text.into_bytes(),
            "utf16le" => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            "latin1" | "ascii" => text.encode_utf16().map(|n| n as u8).collect(),
            "hex" => {
                let mut out = Vec::with_capacity(text.len() / 2);
                for pair in text.as_bytes().chunks_exact(2) {
                    let Some(hi) = (pair[0] as char).to_digit(16) else {
                        break;
                    };
                    let Some(lo) = (pair[1] as char).to_digit(16) else {
                        break;
                    };
                    out.push((hi * 16 + lo) as u8);
                }
                out
            }
            "base64" | "base64url" => {
                let normalized: Vec<u8> = text
                    .bytes()
                    .filter(|b| !b.is_ascii_whitespace())
                    .map(|b| match b {
                        b'-' => b'+',
                        b'_' => b'/',
                        _ => b,
                    })
                    .collect();
                let normalized = normalized
                    .strip_suffix(b"==")
                    .or_else(|| normalized.strip_suffix(b"="))
                    .unwrap_or(&normalized);
                STANDARD_NO_PAD.decode(normalized).map_err(err)?
            }
            _ => return Err(err("unsupported Buffer encoding")),
        };
        self.output(Output::Bytes(out))
    }
    fn call(
        &self,
        op: String,
        a: TypedArray<'_, u8>,
        b: TypedArray<'_, u8>,
        arg: String,
        n: i32,
        flag: bool,
    ) -> rquickjs::Result<Output> {
        let (a, b) = (bytes(&a)?, bytes(&b)?);
        self.check(a.len())?;
        self.check(b.len())?;
        self.check(arg.len())?;
        let id = usize::try_from(n).unwrap_or(usize::MAX);
        let output_limit = if matches!(
            op.as_str(),
            "deflate" | "deflateRaw" | "gzip" | "inflate" | "inflateRaw" | "gunzip"
        ) && !arg.is_empty()
        {
            arg.parse::<usize>().map_err(err)?.min(self.limit)
        } else {
            self.limit
        };
        let result = match op.as_str() {
            "decode" => Output::Text(match arg.as_str() {
                "utf8" => String::from_utf8_lossy(a).into_owned(),
                "utf16le" => String::from_utf16_lossy(
                    &a.chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect::<Vec<_>>(),
                ),
                "latin1" => a.iter().map(|n| char::from(*n)).collect(),
                "ascii" => a.iter().map(|n| char::from(*n & 127)).collect(),
                "hex" => {
                    self.check(a.len().saturating_mul(2))?;
                    const HEX: &[u8] = b"0123456789abcdef";
                    let mut s = String::with_capacity(a.len() * 2);
                    for v in a {
                        s.push(HEX[(v >> 4) as usize] as char);
                        s.push(HEX[(v & 15) as usize] as char);
                    }
                    s
                }
                "base64" => {
                    self.check(a.len().div_ceil(3).saturating_mul(4))?;
                    STANDARD.encode(a)
                }
                "base64url" => {
                    self.check(a.len().div_ceil(3).saturating_mul(4))?;
                    URL_SAFE_NO_PAD.encode(a)
                }
                _ => return Err(err("unsupported Buffer encoding")),
            }),
            "random" => {
                self.check(id)?;
                let mut out = vec![0; id];
                SystemRandom::new().fill(&mut out).map_err(err)?;
                Output::Bytes(out)
            }
            "digest" => Output::Bytes(digest::digest(algorithm(&arg)?, a).as_ref().to_vec()),
            "hmac" => Output::Bytes(
                hmac::sign(&hmac::Key::new(hmac_algorithm(&arg)?, b), a)
                    .as_ref()
                    .to_vec(),
            ),
            "search" => {
                let start = id.min(a.len());
                Output::Signed(
                    memchr::memmem::find(&a[start..], b)
                        .map(|i| (i + start) as i64)
                        .unwrap_or(-1),
                )
            }
            "compare" => Output::Signed(match a.cmp(b) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            }),
            "equal" => {
                if a.len() != b.len() {
                    return Err(err("timingSafeEqual requires equal lengths"));
                }
                Output::Bool(bool::from(a.ct_eq(b)))
            }
            "hash_new" | "hmac_new" => {
                let mut hashes = self.hashes.lock().map_err(err)?;
                if hashes.len() >= 64 {
                    return Err(err("too many live hash contexts"));
                }
                let context = if op == "hash_new" {
                    HashContext::Hash(digest::Context::new(algorithm(&arg)?))
                } else {
                    HashContext::Hmac(hmac::Context::with_key(&hmac::Key::new(
                        hmac_algorithm(&arg)?,
                        b,
                    )))
                };
                let id = self.next.fetch_add(1, Ordering::Relaxed);
                hashes.insert(id, context);
                Output::Number(id)
            }
            "hash_update" => {
                self.hash_update(id, a)?;
                Output::Null
            }
            "hash_finish" => {
                let h = self
                    .hashes
                    .lock()
                    .map_err(err)?
                    .remove(&id)
                    .ok_or_else(|| err("invalid or finalized hash"))?;
                Output::Bytes(match h {
                    HashContext::Hash(h) => h.finish().as_ref().to_vec(),
                    HashContext::Hmac(h) => h.sign().as_ref().to_vec(),
                })
            }
            "decoder_label" => {
                let enc = encoding_rs::Encoding::for_label(arg.as_bytes())
                    .filter(|e| *e != encoding_rs::REPLACEMENT)
                    .ok_or_else(|| err("unsupported TextDecoder encoding"))?;
                Output::Text(enc.name().to_ascii_lowercase())
            }
            "decoder_new" => {
                let enc = encoding_rs::Encoding::for_label(arg.as_bytes())
                    .filter(|e| *e != encoding_rs::REPLACEMENT)
                    .ok_or_else(|| err("unsupported TextDecoder encoding"))?;
                let mut decoders = self.decoders.lock().map_err(err)?;
                if decoders.len() >= 64 {
                    return Err(err("too many live TextDecoders"));
                }
                let inner = if flag {
                    enc.new_decoder_without_bom_handling()
                } else {
                    enc.new_decoder_with_bom_removal()
                };
                let id = self.next.fetch_add(1, Ordering::Relaxed);
                decoders.insert(
                    id,
                    Decoder {
                        inner,
                        fatal: n != 0,
                    },
                );
                Output::Number(id)
            }
            "decoder_decode" => {
                let mut decoders = self.decoders.lock().map_err(err)?;
                let decoder = decoders
                    .get_mut(&id)
                    .ok_or_else(|| err("invalid TextDecoder"))?;
                let capacity = decoder
                    .inner
                    .max_utf8_buffer_length(a.len())
                    .ok_or_else(|| err("decoder size overflow"))?
                    .min(self.limit);
                let mut out = String::with_capacity(capacity);
                let failed = if decoder.fatal {
                    let (result, read) = decoder
                        .inner
                        .decode_to_string_without_replacement(a, &mut out, !flag);
                    !matches!(result, encoding_rs::DecoderResult::InputEmpty) || read != a.len()
                } else {
                    let (result, read, _) = decoder.inner.decode_to_string(a, &mut out, !flag);
                    !matches!(result, encoding_rs::CoderResult::InputEmpty) || read != a.len()
                };
                if !flag || failed {
                    decoders.remove(&id);
                }
                if failed {
                    return Err(err("invalid encoded text or decoded output exceeds budget"));
                }
                Output::Text(out)
            }
            "deflate" | "deflateRaw" | "gzip" => {
                let level = match n {
                    -1 => Compression::default(),
                    0..=9 => Compression::new(n as u32),
                    _ => return Err(err("compression level must be -1..9")),
                };
                Output::Bytes(match op.as_str() {
                    "deflate" => bounded_read(ZlibEncoder::new(a, level), output_limit)?,
                    "deflateRaw" => bounded_read(DeflateEncoder::new(a, level), output_limit)?,
                    _ => bounded_read(GzEncoder::new(a, level), output_limit)?,
                })
            }
            "inflate" => Output::Bytes(inflate(a, true, output_limit)?),
            "inflateRaw" => Output::Bytes(inflate(a, false, output_limit)?),
            "gunzip" => Output::Bytes(bounded_read(MultiGzDecoder::new(a), output_limit)?),
            "xml" => Output::Json(xml(a, self.limit)?),
            "unescape" => Output::Text(
                percent_encoding::percent_decode_str(&arg)
                    .decode_utf8_lossy()
                    .into_owned(),
            ),
            _ => return Err(err("unknown native standard library operation")),
        };
        self.output(result)
    }
    fn hash_update(&self, id: usize, data: &[u8]) -> rquickjs::Result<()> {
        self.check(data.len())?;
        match self
            .hashes
            .lock()
            .map_err(err)?
            .get_mut(&id)
            .ok_or_else(|| err("invalid or finalized hash"))?
        {
            HashContext::Hash(h) => h.update(data),
            HashContext::Hmac(h) => h.update(data),
        }
        Ok(())
    }
    fn aead(
        &self,
        encrypt: bool,
        key: TypedArray<'_, u8>,
        iv: TypedArray<'_, u8>,
        aad: TypedArray<'_, u8>,
        data: TypedArray<'_, u8>,
    ) -> rquickjs::Result<Output> {
        let (key, iv, aad, data) = (bytes(&key)?, bytes(&iv)?, bytes(&aad)?, bytes(&data)?);
        self.check(aad.len())?;
        self.check(data.len().saturating_add(if encrypt { 16 } else { 0 }))?;
        let algorithm = match key.len() {
            16 => &aead::AES_128_GCM,
            32 => &aead::AES_256_GCM,
            _ => return Err(err("AES-GCM key must be 128 or 256 bits")),
        };
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(algorithm, key).map_err(err)?);
        let nonce = aead::Nonce::try_assume_unique_for_key(iv)
            .map_err(|_| err("AES-GCM requires a 12-byte IV"))?;
        let mut out = data.to_vec();
        if encrypt {
            key.seal_in_place_append_tag(nonce, aead::Aad::from(aad), &mut out)
                .map_err(err)?;
        } else {
            let length = key
                .open_in_place(nonce, aead::Aad::from(aad), &mut out)
                .map_err(|_| err("AES-GCM authentication failed"))?
                .len();
            out.truncate(length);
        }
        Ok(Output::Bytes(out))
    }
}

fn xml(data: &[u8], limit: usize) -> rquickjs::Result<Json> {
    let text = simdutf8::basic::from_utf8(data).map_err(err)?;
    let doc = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 8192,
        },
    )
    .map_err(err)?;
    fn node(
        n: roxmltree::Node<'_, '_>,
        depth: usize,
        budget: &mut usize,
    ) -> rquickjs::Result<Json> {
        if depth > 16 {
            return Err(err("XML depth exceeds 16"));
        }
        let attrs = n
            .attributes()
            .map(|a| json!({"name":a.name(),"ns":a.namespace(),"value":a.value()}))
            .collect::<Vec<_>>();
        let mut children = Vec::new();
        for c in n.children() {
            if c.is_element() {
                children.push(node(c, depth + 1, budget)?);
            } else if c.is_text() {
                children.push(Json::String(c.text().unwrap_or_default().to_owned()));
            }
        }
        // Each source text is held once. Descendant $text is computed on demand in JS.
        *budget = budget.saturating_add(64 + attrs.len() * 32 + children.len() * 8);
        if *budget > 4 * 1024 * 1024 {
            return Err(err("XML tree exceeds budget"));
        }
        Ok(
            json!({"name":n.tag_name().name(),"ns":n.tag_name().namespace(),"attrs":attrs,"children":children}),
        )
    }
    let mut budget = 0;
    if data.len() > limit {
        return Err(err("XML input exceeds budget"));
    }
    node(doc.root_element(), 0, &mut budget)
}

pub(super) fn loader() -> (BuiltinResolver, BuiltinLoader) {
    let mut resolver = BuiltinResolver::default();
    let mut loader = BuiltinLoader::default();
    for (name, exports) in [
        ("buffer", "Buffer"),
        (
            "crypto",
            "createHash,createHmac,randomBytes,randomFillSync,timingSafeEqual,webcrypto",
        ),
        ("fs", "promises,readFile,writeFile,appendFile,stat"),
        (
            "querystring",
            "parse,stringify,escape,unescape,encode,decode",
        ),
        (
            "xml",
            "parse,c14n,exclusiveC14n,serialize,serializeToString",
        ),
        (
            "zlib",
            "deflateSync,deflateRawSync,inflateSync,inflateRawSync,gzipSync,gunzipSync,constants",
        ),
        ("process", "env,pid,platform,arch,version,versions"),
        ("util", "TextEncoder,TextDecoder"),
    ] {
        for alias in [name.to_string(), format!("node:{name}")] {
            resolver.add_module(&alias);
            let source = format!(
                "__stdLoad('{name}');const m=globalThis.__stdModules['{name}'];export default m;export const {{{exports}}}=m;"
            );
            loader.add_module(alias, source.into_bytes());
        }
    }
    for (name, source) in [
        (
            "restai:json",
            "const m=__hostModules.json;export default m;export const {parse,stringify,get,raw,pick,pickRaw,replace,wrap}=m;",
        ),
        (
            "restai:protocol",
            "const m=__hostModules.protocols;export default m;export const {convertRequest,convertResponse,decodeRequest,encodeRequest,decodeResponse,encodeResponse,createDecoder,createEncoder,createTranscoder}=m;",
        ),
        (
            "restai",
            "export const {json,protocols,state}=__hostModules;export default __hostModules;",
        ),
    ] {
        resolver.add_module(name);
        loader.add_module(name, source.as_bytes().to_vec());
    }
    resolver.add_module("restai:state");
    loader.add_module(
        "restai:state",
        b"const m=__hostModules.state;export default m;export const {append}=m;".to_vec(),
    );
    (resolver, loader)
}

pub(super) fn install(
    ctx: &Ctx<'_>,
    config: &ScriptConfig,
    caps: Arc<Capabilities>,
    enabled: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> rquickjs::Result<()> {
    let native = Arc::new(Native {
        limit: config.max_value_bytes,
        hashes: Mutex::new(HashMap::new()),
        decoders: Mutex::new(HashMap::new()),
        next: AtomicUsize::new(1),
    });
    let n = native.clone();
    ctx.globals().set(
        "__stdEncode",
        Func::from(move |s: String, e: String| n.encode(s, e)),
    )?;
    let n = native.clone();
    ctx.globals().set(
        "__stdNative",
        Func::from(
            move |op: String,
                  a: TypedArray<'_, u8>,
                  b: TypedArray<'_, u8>,
                  arg: String,
                  id: i32,
                  flag: bool| n.call(op, a, b, arg, id, flag),
        ),
    )?;
    let n = native.clone();
    ctx.globals().set(
        "__stdAead",
        Func::from(
            move |encrypt: bool,
                  key: TypedArray<'_, u8>,
                  iv: TypedArray<'_, u8>,
                  aad: TypedArray<'_, u8>,
                  data: TypedArray<'_, u8>| n.aead(encrypt, key, iv, aad, data),
        ),
    )?;
    let n = native.clone();
    ctx.globals().set(
        "__stdUtf8Length",
        Func::from(move |text: String| -> rquickjs::Result<usize> {
            n.check(text.len())?;
            Ok(text.len())
        }),
    )?;
    let n = native.clone();
    ctx.globals().set(
        "__stdHashText",
        Func::from(move |id: usize, text: String| n.hash_update(id, text.as_bytes())),
    )?;
    ctx.globals().set("__stdLimit", config.max_value_bytes)?;
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        p => p,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        p => p,
    };
    let process = json!({"env":caps.env,"pid":std::process::id(),"platform":platform,"arch":arch,"version":env!("CARGO_PKG_VERSION"),"versions":{"restai":env!("CARGO_PKG_VERSION"),"rquickjs":"0.12.2"}});
    ctx.globals().set(
        "__stdProcess",
        super::engine::to_js(ctx, &process, 0).map_err(err)?,
    )?;
    let filesystem = Arc::new(Filesystem {
        caps,
        enabled,
        cancel,
        limit: config.max_value_bytes,
        operations: AtomicUsize::new(0),
        max_operations: config.filesystem.max_operations,
    });
    ctx.globals().set(
        "__stdFs",
        Func::from(move |op: String, path: String, data: TypedArray<'_, u8>| {
            let fs = filesystem.clone();
            // Copy once before await. No borrowed JS pointer lives in an OS future.
            let data = bytes(&data).and_then(|b| {
                if b.len() > fs.limit {
                    return Err(err("filesystem input exceeds byte budget"));
                }
                Ok(b.to_vec())
            });
            Promised::from(async move { fs.call(op, path, data?).await })
        }),
    )?;
    ctx.globals().set("__stdLoad", Func::from(load_standard))?;
    ctx.eval::<(),_>(r#"
        globalThis.__stdModules=Object.create(null);
        for(const [name,module] of [['Buffer','buffer'],['TextEncoder','util'],['TextDecoder','util'],['crypto','crypto'],['process','process']])
            Object.defineProperty(globalThis,name,{configurable:true,get(){__stdLoad(module);return globalThis[name];}});
    "#)
}

struct Filesystem {
    caps: Arc<Capabilities>,
    enabled: Arc<AtomicBool>,
    cancel: CancellationToken,
    limit: usize,
    operations: AtomicUsize,
    max_operations: usize,
}
impl Filesystem {
    async fn call(&self, op: String, path: String, data: Vec<u8>) -> rquickjs::Result<Output> {
        if !self.enabled.load(Ordering::Relaxed) || self.cancel.is_cancelled() {
            return Err(err(
                "filesystem I/O disabled during initialization or cancellation",
            ));
        }
        if self.operations.fetch_add(1, Ordering::Relaxed) >= self.max_operations {
            return Err(err("filesystem operation quota exceeded"));
        }
        let grant = self
            .caps
            .files
            .get(&path)
            .cloned()
            .ok_or_else(|| err("file path is not explicitly granted"))?;
        match op.as_str() {
            "read" if grant.read => {}
            "write" | "append" if grant.write => {}
            "stat" => {}
            _ => return Err(err("filesystem operation is not granted")),
        }
        let slot = self
            .caps
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| err("too many concurrent filesystem operations"))?;
        let limit = self.limit;
        let cancel = self.cancel.clone();
        let job = tokio::task::spawn_blocking(move || {
            // The permit lives in the OS task, even when the JS hook is dropped.
            let _slot = slot;
            if cancel.is_cancelled() {
                return Err(err("filesystem operation cancelled before I/O"));
            }
            let mut file = grant.file.lock().map_err(err)?;
            if cancel.is_cancelled() {
                return Err(err("filesystem operation cancelled before I/O"));
            }
            file_io(&mut file, &op, &data, limit)
        });
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(err("filesystem operation cancelled; an already running OS write may still finish")),
            r = job => r.map_err(err)?,
        }
    }
}
fn file_io(file: &mut File, op: &str, data: &[u8], limit: usize) -> rquickjs::Result<Output> {
    if !file.metadata().map_err(err)?.is_file() {
        return Err(err("not a regular file"));
    }
    match op {
        "read" => {
            if file.metadata().map_err(err)?.len() > limit as u64 {
                return Err(err("file exceeds byte budget"));
            }
            file.seek(SeekFrom::Start(0)).map_err(err)?;
            Ok(Output::Bytes(bounded_read(file, limit)?))
        }
        "write" | "append" => {
            if op == "append" {
                if file
                    .metadata()
                    .map_err(err)?
                    .len()
                    .saturating_add(data.len() as u64)
                    > limit as u64
                {
                    return Err(err("appended file exceeds byte budget"));
                }
                file.seek(SeekFrom::End(0)).map_err(err)?;
            } else {
                file.seek(SeekFrom::Start(0)).map_err(err)?;
                file.set_len(0).map_err(err)?;
            }
            file.write_all(data).map_err(err)?;
            Ok(Output::Null)
        }
        "stat" => {
            let m = file.metadata().map_err(err)?;
            let ms = |t: std::io::Result<std::time::SystemTime>| {
                t.ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64() * 1000.0)
            };
            Ok(Output::Json(
                json!({"size":m.len(),"mtimeMs":ms(m.modified()),"atimeMs":ms(m.accessed()),"birthtimeMs":ms(m.created())}),
            ))
        }
        _ => Err(err("unsupported filesystem operation")),
    }
}

fn load_standard(ctx: Ctx<'_>, name: String) -> rquickjs::Result<()> {
    let modules: Object = ctx.globals().get("__stdModules")?;
    if modules.contains_key(name.as_str())? {
        return Ok(());
    }
    if !ctx.globals().contains_key("__stdCore")? {
        for name in ["Buffer", "TextEncoder", "TextDecoder"] {
            ctx.globals().remove(name)?;
        }
        super::cache::eval(
            &ctx,
            "restai-stdlib-core",
            include_str!("scripts/stdlib/core.js"),
        )?;
    }
    let source = match name.as_str() {
        "buffer" | "util" => return Ok(()),
        "crypto" => {
            ctx.globals().remove("crypto")?;
            include_str!("scripts/stdlib/crypto.js")
        }
        "process" => {
            ctx.globals().remove("process")?;
            include_str!("scripts/stdlib/process.js")
        }
        "fs" => include_str!("scripts/stdlib/fs.js"),
        "querystring" => include_str!("scripts/stdlib/querystring.js"),
        "xml" => include_str!("scripts/stdlib/xml.js"),
        "zlib" => include_str!("scripts/stdlib/zlib.js"),
        _ => return Err(err("unknown built-in module")),
    };
    let module = match name.as_str() {
        "crypto" => "restai-stdlib-crypto",
        "process" => "restai-stdlib-process",
        "fs" => "restai-stdlib-fs",
        "querystring" => "restai-stdlib-querystring",
        "xml" => "restai-stdlib-xml",
        _ => "restai-stdlib-zlib",
    };
    super::cache::eval(&ctx, module, source)
}

#[cfg(test)]
#[path = "tests/filesystem.rs"]
mod tests;
