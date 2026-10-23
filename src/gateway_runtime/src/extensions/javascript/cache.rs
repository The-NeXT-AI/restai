//! Process-local trusted bytecode. No foreign/disk bytecode is accepted.
//! rquickjs's safe Bundle loader requires static storage: bytecode is retained
//! up to 16 MiB for the process. Bounded lookup eviction never invalidates a
//! live generation's direct artifact handle.
use rquickjs::{
    Ctx, Module, WriteOptions,
    loader::{
        Loader,
        bundle::{Bundle, ScaBundleData},
    },
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

type Artifact = ScaBundleData<&'static [u8]>;
type Key = (&'static str, [u8; 32]);
const MAX_BYTECODE_BYTES: usize = 16 * 1024 * 1024;
const MAX_INDEX_ENTRIES: usize = 128;

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Artifact>,
    order: VecDeque<Key>,
    bytes: usize,
}
fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// A script generation owns its source and resolved artifact. Warm VM creation
/// does not hash source or lock a process-global index. Only immutable bytecode
/// is shared; module evaluation, globals, closures and state stay VM-local.
pub(super) struct Program {
    name: &'static str,
    key: Key,
    source: Arc<str>,
    artifact: OnceLock<Artifact>,
    compile: Mutex<()>,
    #[cfg(test)]
    compilations: std::sync::atomic::AtomicUsize,
}
impl Program {
    pub(super) fn prepare(name: &'static str, source: Arc<str>) -> Arc<Self> {
        let digest = ring::digest::digest(&ring::digest::SHA256, source.as_bytes());
        let key = (name, digest.as_ref().try_into().expect("SHA256 length"));
        let mut index = cache().lock().unwrap_or_else(|e| e.into_inner());
        let artifact = OnceLock::new();
        if let Some(cached) = index.entries.get(&key).copied() {
            let _ = artifact.set(cached);
            index.order.retain(|old| old != &key);
            index.order.push_back(key);
        }
        Arc::new(Self {
            name,
            key,
            source,
            artifact,
            compile: Mutex::new(()),
            #[cfg(test)]
            compilations: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    pub(super) fn declare<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Module<'js>> {
        if let Some(artifact) = self.artifact.get() {
            return Bundle(*artifact).load(ctx, self.name, None);
        }
        // Serialize first compilation for this generation, not every session.
        let _compile = self.compile.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(artifact) = self.artifact.get() {
            return Bundle(*artifact).load(ctx, self.name, None);
        }
        let module = Module::declare(ctx.clone(), self.name, self.source.as_bytes())?;
        #[cfg(test)]
        self.compilations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = module.write_atom_indexed(WriteOptions::default())?;
        let mut index = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(artifact) = index.entries.get(&self.key).copied() {
            let _ = self.artifact.set(artifact);
        } else if index.bytes.saturating_add(bytes.len()) <= MAX_BYTECODE_BYTES {
            index.bytes += bytes.len();
            // Bundle's ROM bytecode may be referenced until the VM is freed.
            // Keep the existing safe/static contract and a hard process bound.
            let bytes: &'static [u8] = Box::leak(bytes.into_boxed_slice());
            let artifact = Box::leak(vec![(self.name, bytes)].into_boxed_slice());
            let _ = self.artifact.set(artifact);
            // Evict only the lookup entry. Live generations keep their direct
            // artifact; new generations can still cache beyond 128 reloads.
            if index.entries.len() >= MAX_INDEX_ENTRIES
                && let Some(old) = index.order.pop_front()
            {
                index.entries.remove(&old);
            }
            index.entries.insert(self.key, artifact);
            index.order.push_back(self.key);
        }
        Ok(module)
    }
    pub(super) fn eval(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        let (_, promise) = self.declare(ctx)?.eval()?;
        promise.finish::<()>()
    }
}

// Each embedded call site resolves its immutable program once, not per VM.
macro_rules! eval {
    ($ctx:expr, $name:expr, $source:expr $(,)?) => {{
        static PROGRAM: std::sync::OnceLock<std::sync::Arc<$crate::javascript::cache::Program>> =
            std::sync::OnceLock::new();
        PROGRAM
            .get_or_init(|| {
                $crate::javascript::cache::Program::prepare($name, std::sync::Arc::from($source))
            })
            .eval($ctx)
    }};
}
pub(super) use eval;

#[cfg(test)]
mod tests {
    use super::*;
    use rquickjs::{Context, Runtime};
    use std::sync::atomic::Ordering;

    #[test]
    fn live_programs_share_artifacts_but_contexts_and_closures_are_fresh() {
        let source: Arc<str> = Arc::from("let count=0;export function next(){return ++count;}");
        let program = Program::prepare("cache-live-test", source.clone());
        {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            ctx.with(|ctx| {
                program.declare(&ctx).unwrap();
            });
        }
        let same = Program::prepare("cache-live-test", source);
        assert!(std::ptr::eq(
            program.artifact.get().unwrap().as_ptr(),
            same.artifact.get().unwrap().as_ptr()
        ));
        for _ in 0..3 {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            ctx.with(|ctx| {
                let (module, promise) = program.declare(&ctx).unwrap().eval().unwrap();
                promise.finish::<()>().unwrap();
                let next: rquickjs::Function = module.namespace().unwrap().get("next").unwrap();
                assert_eq!(next.call::<_, u32>(()).unwrap(), 1);
            });
        }
        assert_eq!(program.compilations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn more_than_128_retired_generations_do_not_disable_new_program_caching() {
        for n in 0..140 {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            let program = Program::prepare(
                "cache-generations-test",
                format!("export const n={n};").into(),
            );
            ctx.with(|ctx| {
                program.declare(&ctx).unwrap();
            });
        }
        let program = Program::prepare(
            "cache-after-generations-test",
            Arc::from("export const n=1000;"),
        );
        for _ in 0..2 {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            ctx.with(|ctx| {
                program.declare(&ctx).unwrap();
            });
        }
        assert_eq!(program.compilations.load(Ordering::Relaxed), 1);
        // Evict the lookup entry while retaining this generation. Its next
        // session must still use its own artifact instead of recompiling.
        for n in 0..140 {
            let p = Program::prepare(
                "cache-evict-live-test",
                format!("export const n={n};").into(),
            );
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            ctx.with(|ctx| {
                p.declare(&ctx).unwrap();
            });
        }
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            program.declare(&ctx).unwrap();
        });
        assert_eq!(program.compilations.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod indexed_tests {
    use super::*;
    use rquickjs::{Context, Function, Object, Runtime};
    const SOURCE: &str = r#"
        let count=0;
        const special={"a\u0000b":7,"世界":11};
        function inner(x){
            const local={value:x, nested:{key:'ok'}};
            return {...local,["dynamic"+x]:special['a\u0000b']+special['世界']};
        }
        export function run(){count++;return JSON.stringify({count,value:inner(count),template:`tag:${count}`});}
        export function source(){return inner.toString();}
        export function trace(){try{throw new Error('indexed-stack-marker')}catch(e){return e.stack;}}
        export function getter(){const v={get x(){return ++count}};return v.x;}
    "#;
    fn artifact(indexed: bool) -> Artifact {
        let rt = Runtime::new().unwrap();
        let cx = Context::full(&rt).unwrap();
        let bytes = cx.with(|ctx| {
            let module = Module::declare(ctx, "indexed-equivalence", SOURCE).unwrap();
            if indexed {
                module.write_atom_indexed(WriteOptions::default()).unwrap()
            } else {
                module.write(WriteOptions::default()).unwrap()
            }
        });
        Box::leak(
            vec![("indexed-equivalence", &*Box::leak(bytes.into_boxed_slice()))].into_boxed_slice(),
        )
    }
    fn run(artifact: Artifact, round: usize) -> (Vec<String>, i32) {
        let rt = Runtime::new().unwrap();
        let cx = Context::full(&rt).unwrap();
        cx.with(|ctx| {
            // Vary non-constant runtime atom IDs before relocation.
            let noise = Object::new(ctx.clone()).unwrap();
            for i in 0..round * 13 {
                noise.set(format!("noise-{i}"), i).unwrap();
            }
            let (module, promise) = Bundle(artifact)
                .load(&ctx, "indexed-equivalence", None)
                .unwrap()
                .eval()
                .unwrap();
            promise.finish::<()>().unwrap();
            let namespace = module.namespace().unwrap();
            let values = ["run", "run", "source", "trace"]
                .into_iter()
                .map(|name| {
                    namespace
                        .get::<_, Function>(name)
                        .unwrap()
                        .call::<_, String>(())
                        .unwrap()
                })
                .collect();
            let getter = namespace
                .get::<_, Function>("getter")
                .unwrap()
                .call::<_, i32>(())
                .unwrap();
            (values, getter)
        })
    }
    #[test]
    fn indexed_atoms_keep_source_stacks_closures_names_and_independent_realms() {
        let old = artifact(false);
        let indexed = artifact(true);
        for round in 0..5 {
            let a = run(old, round);
            let b = run(indexed, round);
            assert_eq!(a, b);
            assert!(b.0[0].contains("\"count\":1"));
            assert!(b.0[2].contains("function inner(x)"));
            assert!(b.0[3].contains("indexed-equivalence:"));
            assert_eq!(b.1, 3);
        }
    }
}
