use super::*;
use rquickjs::{CatchResultExt, Context, Runtime};
use serde_json::json;
fn fixture() -> Json {
    json!({"model":"original","rows":(0..64).map(|i|json!({"id":i,"content":"x".repeat(512)})).collect::<Vec<_>>(),"unused":{"text":"z".repeat(16384)},"__proto__":{"own":true},"floats":[-0.0,1.0,1.25],"numeric":{"9":"nine","2":"two","a":1,"01":"one"}})
}
fn run(input: Json, source: &str, shared: bool) -> (Json, usize, usize) {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        let store = Store::new(16 * 1024 * 1024);
        let input = Arc::new(input);
        let mut budget = Budget::new(1024 * 1024);
        let (value, registry) = if shared {
            to_js(&ctx, &input, &mut budget, &store).unwrap()
        } else {
            (bridge::to_js(&ctx, &*input, &mut budget).unwrap(), None)
        };
        let function: Function = ctx.eval(format!("v=>{{{source}}}")).unwrap();
        let output: Value = function.call((value,)).catch(&ctx).unwrap();
        let (output, bytes) =
            bridge::from_js_reusing(output, 1024 * 1024, registry.as_deref()).unwrap();
        let recovered = registry
            .as_ref()
            .map_or(0, |r| r.recovered.load(Ordering::Relaxed));
        (output, bytes, recovered)
    })
}
#[test]
fn unchanged_subtrees_reuse_host_visitors_and_match_eager_numbers_and_order() {
    for source in [
        "return v;",
        "v.model='new';return v;",
        "return {left:v.unused,right:v.rows};",
        "return v.rows;",
    ] {
        let a = run(fixture(), source, true);
        let b = run(fixture(), source, false);
        assert_eq!(a.0, b.0, "{source}");
        assert_eq!(a.1, b.1, "{source}");
        assert!(a.2 > 0, "no host subtree reused: {source}");
        assert_eq!(
            serde_json::to_string(&a.0).unwrap(),
            serde_json::to_string(&b.0).unwrap(),
            "key order: {source}"
        );
    }
}
#[test]
fn reads_aliases_writes_getters_outer_proxies_and_prototypes_never_bypass_js() {
    for source in [
        "const row=v.rows[0];row.id=999;return v;",
        "const x=v.unused;Object.defineProperty(x,'text',{get(){return 'getter'},enumerable:true});return v;",
        "Object.defineProperty(v,'rows',{get(){return ['replace']},enumerable:true});return v;",
        "v.rows.push({id:99});v.rows[1]=undefined;delete v.rows[2];return v;",
        "Object.setPrototypeOf(v,{toJSON(){return {custom:1}}});return v;",
        "Object.prototype.toJSON=function(k){return k==='unused'?'custom':this};return v;",
        "let calls=0;Object.defineProperty(Object.prototype,'toJSON',{get(){calls++;return undefined},configurable:true});return {v,get calls(){return calls}};",
        "Array.prototype.toJSON=function(){return ['custom']};return v;",
        "return new Proxy(v,{get(t,k,r){return k==='model'?'outer':Reflect.get(t,k,r)}});",
        "return new Proxy(v.rows,{get(t,k,r){return k==='0'?{id:123}:Reflect.get(t,k,r)}});",
        "const x=v.unused;Object.setPrototypeOf(x,{toJSON(){return 'prototype'}});return v;",
        "Object.freeze(v);Object.seal(v.rows);return v;",
        "Object.preventExtensions(v);Reflect.set(v,'extra',1);return v;",
        "const x=v.rows[0];for(let i=1;i<8;i++)v.rows[i];x.id=7;return v;",
        "let reads=0;v.unused.toJSON=function(key){reads++;return {key,text:this.text}};return {v,get reads(){return reads}};",
        "Object.defineProperty(Object.prototype,'__bad',{get(){throw Error('must not read unrelated prototype getters')}});return v;",
    ] {
        let a = run(fixture(), source, true);
        let b = run(fixture(), source, false);
        assert_eq!((a.0, a.1), (b.0, b.1), "{source}");
    }
}
#[test]
fn validation_budgets_and_capture_release_match() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    let store = Store::new(2 * 1024 * 1024);
    cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        for input in [fixture(), json!({"unsafe":9007199254740992u64}), {
            let mut v = json!({});
            for _ in 0..66 {
                v = json!([v]);
            }
            v
        }] {
            for limit in [0, 1024, 100000] {
                let mut a = Budget::new(limit);
                let mut b = Budget::new(limit);
                let eager = bridge::to_js(&ctx, &input, &mut a);
                let shared = to_js(&ctx, &Arc::new(input.clone()), &mut b, &store);
                assert_eq!(eager.is_ok(), shared.is_ok());
                if eager.is_ok() {
                    assert_eq!(a.remaining, b.remaining);
                }
            }
        }
        let input = Arc::new(fixture());
        let weak = Arc::downgrade(&input);
        let (value, registry) = to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
        ctx.globals().set("held", value).unwrap();
        drop(registry);
        drop(input);
        assert!(weak.upgrade().is_some());
        assert_eq!(
            ctx.eval::<usize, _>("held.rows.length").unwrap(),
            64,
            "weak registry may have expired, loaders must still work"
        );
        ctx.globals().remove("held").unwrap();
        ctx.run_gc();
        assert!(weak.upgrade().is_none());
        let input = Arc::new(fixture());
        let (value, registry) = to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
        assert!(bridge::from_js_reusing::<Json>(value, 100, registry.as_deref()).is_err());
        let tiny = Store::new(1);
        let (value, registry) = to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &tiny).unwrap();
        assert!(registry.is_none());
        assert!(!value.is_proxy());
    });
}
#[test]
fn reused_subtree_obeys_its_new_output_depth() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        let store = Store::new(16 * 1024 * 1024);
        let input = Arc::new(json!({"text":"x".repeat(16384)}));
        let (value, registry) = to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
        let f: Function = ctx
            .eval("v=>{let x=v;for(let i=0;i<65;i++)x=[x];return x}")
            .unwrap();
        let out: Value = f.call((value,)).unwrap();
        assert!(bridge::from_js_reusing::<Json>(out, 1024 * 1024, registry.as_deref()).is_err());
    });
}

#[test]
fn original_dom_is_shared_and_registry_is_call_scoped_not_a_vm_retention_root() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        let store = Store::new(16 * 1024 * 1024);
        let input = Arc::new(fixture());
        let (value, registry) = to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
        let registry = registry.unwrap();
        assert!(Arc::ptr_eq(
            &registry.entries.borrow().get(&value).unwrap().root.value,
            &input
        ));
        let weak = Rc::downgrade(&registry);
        ctx.globals().set("v", value.clone()).unwrap();
        let (_, bytes) =
            bridge::from_js_reusing::<Json>(value, 1024 * 1024, Some(&registry)).unwrap();
        assert_eq!(
            registry.recovered.load(Ordering::Relaxed),
            1,
            "the entire untouched root should export at once"
        );
        assert!(bytes > 16384);
        drop(registry);
        assert!(
            weak.upgrade().is_none(),
            "retained JS callbacks may only hold WEAK provenance"
        );
        let v: Value = ctx.eval("v.unused").unwrap();
        assert_eq!(
            bridge::from_js::<Json>(v, 1024 * 1024).unwrap(),
            input["unused"]
        );
        ctx.globals().remove("v").unwrap();
        ctx.run_gc();
        assert_eq!(Arc::strong_count(&input), 1);
    });
}

#[test]
fn mixed_mutations_and_reflection_differential() {
    for seed in 0..32 {
        let source = format!(
            r#"
            let s={seed}+1;
            const random=()=>{{s=(s*1664525+1013904223)>>>0;return s}};
            const a=v.rows;
            for(let i=0;i<30;i++){{
                const n=random()%20;
                switch(random()%8){{
                    case 0: a[n]={{id:n,content:'new'}};break;
                    case 1: delete a[n];break;
                    case 2: a.push({{id:i}});break;
                    case 3: if(a[n])a[n].id=i;break;
                    case 4: Object.keys(v);break;
                    case 5: Object.defineProperty(a,String(n),{{value:{{id:-n}},enumerable:true,writable:true,configurable:true}});break;
                    case 6: a.length=Math.max(1,a.length-1);break;
                    case 7: v.extra=i;break;
                }}
            }}
            return {{v,keys:Object.keys(a)}};
        "#
        );
        let a = run(fixture(), &source, true);
        let b = run(fixture(), &source, false);
        assert_eq!((a.0, a.1), (b.0, b.1), "seed {seed}");
    }
}

#[test]
fn ownership_transfer_compacts_maps_without_copying_string_storage() {
    let mut fields = serde_json::Map::with_capacity(65536);
    let text = "x".repeat(16384);
    let text_ptr = text.as_ptr();
    let key = String::from("large");
    let key_ptr = key.as_ptr();
    fields.insert(key, Json::String(text));
    let input = Input::new(Json::Object(fields));
    let Input::Shared(value) = input else {
        panic!("large input must share")
    };
    assert!(
        value.value.get().is_none(),
        "preparation must stay on the worker"
    );
    let value = value.get();
    assert_eq!(value["large"].as_str().unwrap().as_ptr(), text_ptr);
    assert_eq!(
        value.as_object().unwrap().keys().next().unwrap().as_ptr(),
        key_ptr
    );
    let mut budget = Budget::new(32768);
    let heap = scan(value, &mut budget, 0).unwrap();
    assert!(
        heap < 32768,
        "map capacity must be compact before retention"
    );
}

#[test]
fn read_only_host_branches_recover_but_writes_reorder_and_descendants_do_not() {
    for source in [
        "const model=v.model;return v;",
        "const rows=v.rows;const length=rows.length;return v;",
        "const text=v.unused.text;return v;",
        "const model=v.model;v.model='temporary';v.model=model;return v;",
    ] {
        let a = run(fixture(), source, true);
        let b = run(fixture(), source, false);
        assert_eq!((a.0, a.1), (b.0, b.1), "{source}");
        assert_eq!(a.2, 1, "whole read-only root should be reused: {source}");
    }
    for source in [
        "const x=v.model;delete v.model;v.model=x;return v;",
        "const x=v.unused.text;v.unused.text='changed';return v;",
        "const x=v.rows;Object.defineProperty(x,'0',{get(){return {id:777}},enumerable:true});return v;",
        "const x=v.model;Object.defineProperty(v,'model',{get(){return 'getter'},enumerable:true});return v;",
        "const x=v.rows[0];x.id=999;return v;",
        "const x=v.unused.text;Object.prototype.toJSON=function(k){return k==='unused'?'changed':this};return v;",
        "const x=v.model;v[Symbol('extra')]=7;return v;",
        "const x=v.model;Object.setPrototypeOf(v,null);return v;",
    ] {
        let a = run(fixture(), source, true);
        let b = run(fixture(), source, false);
        assert_eq!((a.0, a.1), (b.0, b.1), "{source}");
    }
}

#[test]
fn reverse_reads_of_many_array_slots_recover_and_provenance_leases_expire() {
    let input = json!((0..512).collect::<Vec<_>>());
    let source = "for(let i=32;i>=0;i--)v[i];v[0]=1;v[0]=0;return v;";
    let a = run(input.clone(), source, true);
    let b = run(input, source, false);
    assert_eq!((a.0, a.1), (b.0, b.1));
    assert_eq!(a.2, 1);
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    let store = Store::new(16 * 1024 * 1024);
    cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        let input = Arc::new(fixture());
        let (value, registry) = to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
        ctx.globals().set("v", value.clone()).unwrap();
        ctx.eval::<(), _>("v.model").unwrap();
        let used = store.used();
        drop(registry);
        assert_eq!(store.used(), used - 1024);
        ctx.globals().remove("v").unwrap();
        drop(value);
        ctx.run_gc();
        assert_eq!(store.used(), 0);
    });
}

#[test]
fn observation_caps_fall_back_without_rejecting_valid_wide_inputs() {
    let wide = Json::Object((0..300).map(|i| (format!("k{i:04}"), json!(i))).collect());
    let source = "for(const k of Object.keys(v))v[k];return v";
    let a = run(wide.clone(), source, true);
    let b = run(wide, source, false);
    assert_eq!((a.0, a.1), (b.0, b.1));
    assert_eq!(a.2, 0, "wide objects bypass ordinal scanning");
    let many = json!((0..512).collect::<Vec<_>>());
    let a = run(many.clone(), source, true);
    let b = run(many, source, false);
    assert_eq!((a.0, a.1), (b.0, b.1));
    assert_eq!(a.2, 0, "fully observed arrays beyond cap fall back");
}

#[test]
fn pending_containers_stay_unexpanded_when_export_is_provably_safe() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        let store = Store::new(16 * 1024 * 1024);
        for (input, source, expected) in [
            (fixture(), "v=>v", 1),
            (fixture(), "v=>({rows:v.rows})", 1),
            (fixture()["rows"].clone(), "v=>v", 0),
        ] {
            let input = Arc::new(input);
            let (value, registry) =
                to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
            let registry = registry.unwrap();
            assert_eq!(
                registry.materialized.get(),
                expected,
                "only the bounded narrow root metadata may be eager"
            );
            let f: Function = ctx.eval(source).unwrap();
            let output: Value = f.call((value,)).unwrap();
            let _: Json = bridge::from_js_reusing(output, 1024 * 1024, Some(&registry))
                .unwrap()
                .0;
            assert_eq!(
                registry.materialized.get(),
                expected,
                "{source}: export must not expand untouched rows"
            );
        }
        // Boundary is structural, not selected by plugin/case name or read pattern.
        for count in [DEFER_CONTAINER_FROM - 1, DEFER_CONTAINER_FROM] {
            let input = Arc::new(Json::Array(vec![json!(0); count]));
            let (value, registry) =
                to_js(&ctx, &input, &mut Budget::new(1024 * 1024), &store).unwrap();
            let registry = registry.unwrap();
            assert_eq!(
                registry.materialized.get(),
                usize::from(count < DEFER_CONTAINER_FROM)
            );
            ctx.globals().set("widthBoundary", value).unwrap();
            assert_eq!(
                ctx.eval::<usize, _>("Object.keys(widthBoundary).length")
                    .unwrap(),
                count
            );
            assert_eq!(
                registry.materialized.get(),
                1,
                "a pending level expands once on reflection"
            );
            ctx.globals().remove("widthBoundary").unwrap();
        }
    });
}

#[test]
fn owned_root_handoff_moves_or_copies_and_matches_exact_normalization() {
    for source in [
        "v=>v",
        "v=>{v.model;return v}",
        "v=>{v.unused.text;return v}",
    ] {
        for keep in [false, true] {
            let rt = Runtime::new().unwrap();
            let cx = Context::full(&rt).unwrap();
            let store = Store::new(16 * 1024 * 1024);
            let original = fixture();
            let pointer = original["unused"]["text"].as_str().unwrap().as_ptr() as usize;
            let original = Input::new(original);
            let (output, expected) = cx.with(|ctx| {
                super::super::lazy::install(&ctx).unwrap();
                let Input::Shared(owned) = &original else {
                    panic!("large input")
                };
                let (v, registry) =
                    to_js(&ctx, owned.get(), &mut Budget::new(1024 * 1024), &store).unwrap();
                if keep {
                    ctx.globals().set("held", v.clone()).unwrap();
                }
                let f: Function = ctx.eval(source).unwrap();
                let v: Value = f.call((v,)).unwrap();
                let (expected, bytes) =
                    bridge::from_js_reusing::<Json>(v.clone(), 1024 * 1024, registry.as_deref())
                        .unwrap();
                let (o, b) =
                    bridge::from_js_call::<Output>(v, 1024 * 1024, registry.as_deref()).unwrap();
                assert!(matches!(o, Output::Original));
                assert_eq!(b, bytes);
                (o, expected)
            });
            let mut actual = output.resolve(original);
            assert_eq!(actual, expected);
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                serde_json::to_string(&expected).unwrap()
            );
            let current = actual["unused"]["text"].as_str().unwrap().as_ptr() as usize;
            if keep {
                assert_ne!(current, pointer);
            } else {
                assert_eq!(current, pointer, "reuse String allocation");
            }
            actual["unused"]["text"] = json!("caller-mutated");
            if keep {
                cx.with(|ctx| {
                    assert!(
                        ctx.eval::<bool, _>(
                            "held.unused.text==='z'.repeat(16384)&&Object.is(held.floats[0],-0)"
                        )
                        .unwrap()
                    );
                    ctx.globals().remove("held").unwrap();
                    ctx.run_gc();
                });
            }
            assert_eq!(store.used(), 0);
        }
    }
}
#[test]
fn owned_root_cached_size_and_normalize_once_match_previous_decoder() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx|{
        super::super::lazy::install(&ctx).unwrap();let store=Store::new(16*1024*1024);
        for n in [-0.0,0.0,1.0,-1.0,1.25,1e-308,1e-20,9007199254740991.0,-9007199254740991.0] {
            let input=Arc::new(json!({"padding":"x".repeat(16384),"n":n,"text":"nul\0\n\r\t\u{0008}\u{001f}\\\"中文","9":9,"2":2,"01":1}));
            let (v,registry)=to_js(&ctx,&input,&mut Budget::new(1024*1024),&store).unwrap();
            let (_,bytes)=bridge::from_js_reusing::<Json>(v.clone(),1024*1024,registry.as_deref()).unwrap();
            let (o,b)=bridge::from_js_call::<Output>(v.clone(),bytes,registry.as_deref()).unwrap();
            assert!(matches!(o,Output::Original));assert_eq!(b,bytes,"{n:?}");
            assert!(bridge::from_js_call::<Output>(v,bytes-1,registry.as_deref()).is_err());
        }
        let input=Arc::new(json!({"padding":"x".repeat(16384),"n":-0.0}));
        let (v,registry)=to_js(&ctx,&input,&mut Budget::new(1024*1024),&store).unwrap();
        ctx.globals().set("zero",v.clone()).unwrap();
        ctx.eval::<(),_>("zero.n;zero.n=0").unwrap();
        assert!(registry.as_ref().unwrap().root_output_bytes(&v).unwrap().is_none());
        let (expected,bytes)=bridge::from_js_measured::<Json>(v.clone(),1024*1024).unwrap();
        let (o,b)=bridge::from_js_call::<Output>(v,1024*1024,registry.as_deref()).unwrap();
        assert!(matches!(o,Output::Decoded(Some(_))));assert_eq!(b,bytes);
        assert_eq!(o.resolve(Input::new((*input).clone())),expected);
        ctx.globals().remove("zero").unwrap();
        ctx.eval::<(),_>("globalThis.reads=0").unwrap();
        let v:Value=ctx.eval("({get toJSON(){reads++;return ()=>({ok:7})}})").unwrap();
        let (o,_)=bridge::from_js_call::<Output>(v,1024,None).unwrap();
        assert_eq!(ctx.eval::<usize,_>("reads").unwrap(),1);
        assert_eq!(o.resolve(Input::new(json!({}))),json!({"ok":7}));
        for source in ["null","undefined"] {
            let v:Value=ctx.eval(source).unwrap();let(o,b)=bridge::from_js_call::<Output>(v,4,None).unwrap();
            assert_eq!(b,4);assert!(matches!(o,Output::Decoded(None)));
            let raw=json!({"float":1.0,"text":"x".repeat(16384)});
            let actual=o.resolve(Input::new(raw.clone()));assert_eq!(actual,raw);
            assert!(actual["float"].as_number().unwrap().is_f64());
        }
    });
}

#[test]
fn owned_wide_array_handoff_reuses_vec_allocation_without_expanding_elements() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    let raw = json!((0..512).map(|i| i as f64).collect::<Vec<_>>());
    let pointer = raw.as_array().unwrap().as_ptr() as usize;
    let input = Input::new(raw);
    let output = cx.with(|ctx| {
        super::super::lazy::install(&ctx).unwrap();
        let store = Store::new(16 * 1024 * 1024);
        let Input::Shared(owned) = &input else {
            panic!("wide array")
        };
        let (v, registry) =
            to_js(&ctx, owned.get(), &mut Budget::new(1024 * 1024), &store).unwrap();
        let (o, _) = bridge::from_js_call::<Output>(v, 1024 * 1024, registry.as_deref()).unwrap();
        assert!(matches!(o, Output::Original));
        assert_eq!(registry.as_ref().unwrap().materialized.get(), 0);
        o
    });
    let output = output.resolve(input);
    assert_eq!(output.as_array().unwrap().as_ptr() as usize, pointer);
    assert!(
        output
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n.as_number().unwrap().is_i64())
    );
}
