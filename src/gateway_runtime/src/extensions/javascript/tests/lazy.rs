use super::*;
use rquickjs::{CatchResultExt, Context, Runtime};
use serde_json::{Value as Json, json};
fn fixture() -> Json {
    json!({"nested":{"rows":(0..32).map(|i|json!({"id":i,"text":"x".repeat(2048)})).collect::<Vec<_>>()},"unused":{"big":"z".repeat(32768)},"__proto__":{"own":true},"constructor":3,"0":"index"})
}
fn run(input: &impl Serialize, source: &str, lazy: bool) -> Json {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        install(&ctx).unwrap();
        let store = Store::new(16 * 1024 * 1024);
        let mut budget = Budget::new(1024 * 1024);
        let value = if lazy {
            to_js(&ctx, input, &mut budget, &store).unwrap()
        } else {
            bridge::to_js(&ctx, input, &mut budget).unwrap()
        };
        let f: Function = ctx.eval(format!("(v)=>{{{source}}}")).unwrap();
        let out: Value = f.call((value,)).catch(&ctx).unwrap();
        bridge::from_js(out, 1024 * 1024).unwrap()
    })
}
#[test]
fn properties_materialize_once_only_when_touched_and_arrays_keep_identity() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        install(&ctx).unwrap();
        let store = Store::new(1024 * 1024);
        let input = json!({"left":{"text":"x".repeat(4096)},"right":{"text":"z".repeat(4096)}});
        let v = to_js(&ctx, &input, &mut Budget::new(16384), &store).unwrap();
        ctx.globals().set("v", v).unwrap();
        assert_eq!(store.loads.load(Ordering::Relaxed), 0);
        ctx.eval::<(), _>("globalThis.saved=v.left; if(saved!==v.left)throw Error('identity');")
            .unwrap();
        assert_eq!(store.loads.load(Ordering::Relaxed), 1);
        ctx.eval::<(), _>(
            "if(saved.text.length!==4096)throw Error('text');Object.keys(saved);saved.text;",
        )
        .unwrap();
        assert_eq!(store.loads.load(Ordering::Relaxed), 2);
        let a = to_js(
            &ctx,
            &vec![vec![1; 64]; 32],
            &mut Budget::new(16384),
            &store,
        )
        .unwrap();
        ctx.globals().set("a", a).unwrap();
        let before = store.loads.load(Ordering::Relaxed);
        assert!(
            ctx.eval::<bool, _>("Array.isArray(a)&&a.length===32")
                .unwrap()
        );
        assert_eq!(store.loads.load(Ordering::Relaxed), before);
        assert!(
            ctx.eval::<bool, _>("a[0]===a[0]&&Array.isArray(a[0])&&a[0][1]===1")
                .unwrap()
        );
        assert_eq!(store.loads.load(Ordering::Relaxed), before + 2);
    });
}
#[test]
fn reflection_mutations_and_output_match_the_eager_bridge() {
    let input = fixture();
    for source in [
        "return v;",
        "return {keys:Object.keys(v),names:Reflect.ownKeys(v),proto:Object.getPrototypeOf(v)===Object.prototype,own:Object.hasOwn(v,'__proto__'),has:'nested' in v};",
        "const x=v.nested.rows;return {array:Array.isArray(x),proto:Object.getPrototypeOf(x)===Array.prototype,keys:Object.keys(x),spread:[...x].map(x=>x.id),des:Object.getOwnPropertyDescriptor(x,'0').enumerable};",
        "delete v.nested;v.extra={new:1};Object.defineProperty(v,'unused',{value:7,writable:false});return v;",
        "const a=v.nested.rows;a.splice(1,3,{id:99});a.push({id:42});a.length=5;delete a[0];a.custom=1;return a;",
        "Object.freeze(v);Object.seal(v.nested.rows);return {f:Object.isFrozen(v),s:Object.isSealed(v.nested.rows),v};",
        "Object.preventExtensions(v);Object.setPrototypeOf(v.unused,null);return {e:Object.isExtensible(v),v};",
        "v.nested.rows.toJSON=()=>['custom'];return v;",
        "const child=Object.create(v);child.nested=7;return {own:child.nested,parent:v.nested.rows[0].id};",
        "const s=Symbol('s');v[s]=3;v.unused.toJSON=function(key){return {key,s:this.text}};return v;",
        "const a=new Proxy(v.nested.rows,{get(t,k,r){return k==='0'?{id:123}:Reflect.get(t,k,r)}});return a;",
        "const a=v.nested.rows;const first=a[0];for(let i=1;i<8;i++)a[i];return {same:a[0]===first,first};",
    ] {
        assert_eq!(
            run(&input, source, true),
            run(&input, source, false),
            "{source}"
        );
    }
}
#[test]
fn typed_serde_variants_maps_numbers_and_key_order_match() {
    #[derive(Serialize)]
    enum E {
        Unit,
        New(Vec<String>),
        Tuple(String, u64),
        Struct { first: Vec<u8>, last: bool },
    }
    #[derive(Serialize)]
    struct Typed {
        z: Vec<E>,
        a: std::collections::BTreeMap<i32, String>,
        empty: (),
        bytes: Vec<u8>,
    }
    let input = Typed {
        z: vec![
            E::Unit,
            E::New(vec!["x".repeat(16384)]),
            E::Tuple("tuple".into(), 99),
            E::Struct {
                first: vec![1, 2],
                last: true,
            },
        ],
        a: [(3, "three".into()), (1, "one".into())].into(),
        empty: (),
        bytes: vec![2; 64],
    };
    for source in [
        "return v;",
        "return {keys:Object.keys(v),z:v.z.map(x=>x),a:Object.keys(v.a)};",
    ] {
        assert_eq!(run(&input, source, true), run(&input, source, false));
    }
    assert_eq!(run(&-0.0, "return Object.is(v,-0);", true), json!(true));
}
#[test]
fn validation_is_eager_even_for_untouched_branches_and_combined_budgets_match() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        install(&ctx).unwrap();
        let store = Store::new(1024 * 1024);
        for input in [fixture(), json!({"x":9007199254740992u64}), {
            let mut x = json!([]);
            for _ in 0..66 {
                x = json!([x]);
            }
            x
        }] {
            for limit in [0, 1, 1024, 100000] {
                let mut eager = Budget::new(limit);
                let mut lazy = Budget::new(limit);
                let e = bridge::to_js(&ctx, &input, &mut eager);
                let l = to_js(&ctx, &input, &mut lazy, &store);
                assert_eq!(e.is_ok(), l.is_ok(), "limit {limit}");
                if e.is_ok() {
                    assert_eq!(eager.remaining, lazy.remaining);
                }
            }
        }
        let mut b = Budget::new(1024);
        to_js(&ctx, &json!({"x":"x".repeat(600)}), &mut b, &store).unwrap();
        assert!(to_js(&ctx, &json!({"y":"x".repeat(600)}), &mut b, &store).is_err());
        assert!(to_js(&ctx, &f64::NAN, &mut Budget::new(64), &store).is_err());
        assert!(to_js(&ctx, &i128::MAX, &mut Budget::new(64), &store).is_err());
    });
    assert_eq!(store_usage_after_runtime_drop(), 0);
}
fn store_usage_after_runtime_drop() -> usize {
    let store = Store::new(1024 * 1024);
    {
        let rt = Runtime::new().unwrap();
        let cx = Context::full(&rt).unwrap();
        cx.with(|ctx| {
            install(&ctx).unwrap();
            let v = to_js(
                &ctx,
                &json!({"x":"x".repeat(8192)}),
                &mut Budget::new(16384),
                &store,
            )
            .unwrap();
            ctx.globals().set("kept", v).unwrap();
            assert!(store.used.load(Ordering::Relaxed) > 4096);
        });
    }
    store.used.load(Ordering::Relaxed)
}
#[test]
fn retained_snapshots_have_a_lifetime_budget_and_release_on_collection() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        install(&ctx).unwrap();
        let store = Store::new(20000);
        let input = json!({"large":"x".repeat(8192)});
        let mut eager = 0;
        for n in 0..8 {
            let mut b = Budget::new(16384);
            let before = store.used.load(Ordering::Relaxed);
            let v = to_js(&ctx, &input, &mut b, &store).unwrap();
            assert!(!v.is_proxy());
            if store.used.load(Ordering::Relaxed) == before {
                eager += 1;
            }
            assert_eq!(
                16384 - b.remaining,
                serde_json::to_string(&input).unwrap().len()
            );
            ctx.globals().set(format!("held{n}"), v).unwrap();
            assert!(store.used.load(Ordering::Relaxed) <= store.limit);
        }
        assert!(
            eager > 0,
            "capture budget must fall back, not grow unbounded"
        );
        for n in 0..8 {
            ctx.globals().remove(format!("held{n}")).unwrap();
        }
        ctx.run_gc();
        assert_eq!(store.used.load(Ordering::Relaxed), 0);
        let retained = to_js(&ctx, &input, &mut Budget::new(16384), &store).unwrap();
        assert!(!retained.is_proxy());
        assert!(store.used.load(Ordering::Relaxed) > 0);
        assert!(to_js(&ctx, &input, &mut Budget::new(128), &store).is_err());
    });
}
#[test]
fn host_json_sees_native_arrays_and_user_proxy_errors() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
            install(&ctx).unwrap();let store=Store::new(1024*1024);
            let input=vec![vec![2;32];4];let v=to_js(&ctx,&input,&mut Budget::new(8192),&store).unwrap();
            assert_eq!(serde_json::from_slice::<Json>(&bridge::stringify(v,8192).unwrap()).unwrap(),json!(input));
            let bad:Value=ctx.eval("new Proxy([], {get(t,k,r){if(k==='length')throw Error('length');return Reflect.get(t,k,r)}})").unwrap();
            assert!(bridge::from_js::<Json>(bad,8192).is_err());
        });
}

#[test]
fn sparse_array_keys_and_mixed_random_operations_match_eager() {
    let input = fixture();
    let source = r#"
        const a=v.nested.rows;
        a['01']={id:91};a['+0']={id:92};a['00']={id:93};
        const before=[a['01'],a['+0'],a['00'],a[0]];
        a.length=0;a.length=32;
        return {before,after:[a[0],a[31]],keys:Object.keys(a)};
    "#;
    assert_eq!(run(&input, source, true), run(&input, source, false));
    for seed in 0..20 {
        let source = format!(
            r#"
            let s={seed}+1;const a=v.nested.rows;
            for(let n=0;n<24;n++){{s=(s*1664525+1013904223)>>>0;const i=s%32;
                switch(s%6){{
                    case 0:a[i]={{id:n}};break;
                    case 1:delete a[i];break;
                    case 2:a.push({{id:n}});break;
                    case 3:a.length=s%33;break;
                    case 4:Object.defineProperty(a,String(i),{{value:{{id:n}},enumerable:true,writable:true,configurable:true}});break;
                    case 5:Object.keys(a);break;
                }}
            }}return {{a,keys:Object.keys(a)}};
        "#
        );
        assert_eq!(
            run(&input, &source, true),
            run(&input, &source, false),
            "seed {seed}"
        );
    }
}

#[test]
fn snapshot_accounting_covers_arena_capacities_and_small_values_stay_direct() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        install(&ctx).unwrap();
        let store = Store::new(1024 * 1024);
        for input in [
            json!({}),
            json!({"a":1}),
            json!([1, 2, 3]),
            json!("x".repeat(16384)),
        ] {
            assert!(
                !to_js(&ctx, &input, &mut Budget::new(65536), &store)
                    .unwrap()
                    .is_proxy()
            );
            assert_eq!(store.used.load(Ordering::Relaxed), 0);
        }
        for input in [fixture(), json!([{"a":1}]), json!({"a":[1,2],"b":3})] {
            let mut builder = Builder {
                entries: Vec::new(),
                heap: std::mem::size_of::<Snapshot>() + 64,
                allowance: 1024 * 1024,
                exhausted: false,
            };
            input
                .serialize(Encoder {
                    builder: &mut builder,
                    budget: &mut Budget::new(1024 * 1024),
                    depth: 0,
                })
                .unwrap();
            let mut actual = builder.entries.capacity() * std::mem::size_of::<Entry>()
                + std::mem::size_of::<Snapshot>()
                + 16;
            for entry in &builder.entries {
                actual += match &entry.node {
                    Node::String(s) => s.capacity(),
                    Node::Array(v) => v.capacity() * std::mem::size_of::<usize>(),
                    Node::Object(v) => {
                        v.capacity() * std::mem::size_of::<(String, usize)>()
                            + v.iter().map(|(k, _)| k.capacity()).sum::<usize>()
                    }
                    _ => 0,
                };
            }
            assert!(builder.heap >= actual, "{} < {actual}", builder.heap);
        }
    });
}

#[test]
fn native_typed_duplicate_keys_keep_first_order_last_value_and_nul_keys() {
    struct Duplicate;
    impl Serialize for Duplicate {
        fn serialize<S: ser::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut m = s.serialize_map(Some(4))?;
            m.serialize_entry("a", &"x".repeat(8192))?;
            m.serialize_entry("b", &2)?;
            m.serialize_entry("a", &3)?;
            m.serialize_entry("nul\0key", &4)?;
            m.end()
        }
    }
    for source in [
        "return v",
        "return {keys:Object.keys(v),a:v.a,nul:v['nul\\0key']}",
    ] {
        assert_eq!(
            run(&Duplicate, source, true),
            run(&Duplicate, source, false)
        );
    }
    assert_eq!(run(&Duplicate, "return v", true)["nul\0key"], json!(4));
}
