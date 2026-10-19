//! Process-local trusted compilation cache. No foreign/disk bytecode accepted.
//! Bundle requires static data; retained artifacts are bounded and process-lived.
use rquickjs::{
    Ctx, Module, WriteOptions,
    loader::{
        Loader,
        bundle::{Bundle, ScaBundleData},
    },
};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};
type Artifact = ScaBundleData<&'static [u8]>;
#[derive(Default)]
struct Cache {
    entries: HashMap<(&'static str, [u8; 32]), Artifact>,
    bytes: usize,
}
fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}
pub(super) fn declare<'js>(
    ctx: &Ctx<'js>,
    name: &'static str,
    source: &str,
) -> rquickjs::Result<Module<'js>> {
    let digest = ring::digest::digest(&ring::digest::SHA256, source.as_bytes());
    let key = (
        name,
        <[u8; 32]>::try_from(digest.as_ref()).expect("SHA256 length"),
    );
    let artifact = cache()
        .lock()
        .ok()
        .and_then(|c| c.entries.get(&key).copied());
    if let Some(artifact) = artifact {
        return Bundle(artifact).load(ctx, name, None);
    }
    let module = Module::declare(ctx.clone(), name, source.as_bytes())?;
    let bytes = module.write(WriteOptions::default())?;
    if let Ok(mut cache) = cache().lock()
        && cache.entries.len() < 128
        && cache.bytes.saturating_add(bytes.len()) <= 16 * 1024 * 1024
        && !cache.entries.contains_key(&key)
    {
        cache.bytes += bytes.len();
        let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let artifact: &'static [(&'static str, &'static [u8])] =
            Box::leak(vec![(name, bytes)].into_boxed_slice());
        cache.entries.insert(key, artifact);
    }
    Ok(module)
}
pub(super) fn eval(ctx: &Ctx<'_>, name: &'static str, source: &str) -> rquickjs::Result<()> {
    let (_, promise) = declare(ctx, name, source)?.eval()?;
    promise.finish::<()>()
}
