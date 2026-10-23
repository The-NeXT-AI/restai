//! Exercise the engine extension through its SAFE Rust API, including callbacks
//! that reenter/mutate the object (no cached property pointer survives JS_Call).
use rquickjs::{Array, CatchResultExt, Context, Function, Object, Runtime, Value, prelude::Func};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
#[test]
fn native_lazy_data_slots_are_real_objects_arrays_and_reflect_as_data_descriptors() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        let hits=Arc::new(AtomicUsize::new(0));let h=hits.clone();
        let load=Function::new(ctx.clone(),move |key:String| {h.fetch_add(1,Ordering::Relaxed);format!("value:{key}")}).unwrap();
        let object=Object::new(ctx.clone()).unwrap();object.prop_host_lazy("x",&load).unwrap();
        assert!(object.is_host_lazy_pristine(1));ctx.globals().set("v",object.clone()).unwrap();
        assert!(ctx.eval::<bool,_>("Object.getPrototypeOf(v)===Object.prototype && Object.keys(v)[0]==='x' && 'x' in v").unwrap());
        assert_eq!(hits.load(Ordering::Relaxed),0,"keys/has must not create values");
        assert!(ctx.eval::<bool,_>("(()=>{const d=Object.getOwnPropertyDescriptor(v,'x');return d.value==='value:x'&&!('get' in d)&&d.writable&&d.configurable&&d.enumerable})()").unwrap());
        assert!(!object.is_host_lazy_pristine(1));assert_eq!(object.get::<_,String>("x").unwrap(),"value:x");assert_eq!(hits.load(Ordering::Relaxed),1);
        let array=Array::new(ctx.clone()).unwrap();array.as_object().set("length",2).unwrap();
        array.as_object().prop_host_lazy(0u32,&load).unwrap();array.as_object().prop_host_lazy(1u32,&load).unwrap();
        assert!(array.as_object().is_host_lazy_pristine(2));ctx.globals().set("a",array).unwrap();
        assert_eq!(ctx.eval::<String,_>("JSON.stringify({isArray:Array.isArray(a),proto:Object.getPrototypeOf(a)===Array.prototype,values:[...a]})").unwrap(),r#"{"isArray":true,"proto":true,"values":["value:0","value:1"]}"#);
        assert_eq!(hits.load(Ordering::Relaxed),3);
    });
}
#[test]
fn native_lazy_export_proof_rejects_structural_mutations_without_loading_values() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        for source in [
            "delete v.x",
            "delete v.x;v.x=7",
            "v.extra=1",
            "v[Symbol('s')]=1",
            "Object.setPrototypeOf(v,null)",
            "Object.defineProperty(v,'x',{enumerable:false})",
            "Object.freeze(v)",
        ] {
            let v = Object::new(ctx.clone()).unwrap();
            let f = Function::new(ctx.clone(), || 7).unwrap();
            v.prop_host_lazy("x", &f).unwrap();
            ctx.globals().set("v", v.clone()).unwrap();
            ctx.eval::<(), _>(source).unwrap();
            assert!(!v.is_host_lazy_pristine(1), "{source}");
        }
        for source in [
            "a.length=3",
            "a.length=1",
            "delete a[0]",
            "a[0]=7",
            "Object.defineProperty(a,'length',{writable:false})",
        ] {
            let a = Array::new(ctx.clone()).unwrap();
            a.as_object().set("length", 2).unwrap();
            let f = Function::new(ctx.clone(), || 7).unwrap();
            for i in 0..2u32 {
                a.as_object().prop_host_lazy(i, &f).unwrap();
            }
            ctx.globals().set("a", a.clone()).unwrap();
            ctx.eval::<(), _>(source).unwrap();
            assert!(!a.as_object().is_host_lazy_pristine(2), "{source}");
        }
    });
}
#[test]
fn native_lazy_callbacks_can_mutate_reenter_gc_and_throw_without_stale_slots() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.globals().set("gc",Func::from(|ctx:rquickjs::Ctx|ctx.run_gc())).unwrap();
        for (body,expected) in [
            ("gc();return 7", "7"),
            ("v.x=99;return 7", "99"),
            ("v.x=undefined;gc();return 7", "undefined"),
            ("delete v.x;v.x=undefined;gc();return 7", "undefined"),
            ("Object.defineProperty(v,'x',{value:undefined});gc();return 7", "undefined"),
            ("const d=Object.getOwnPropertyDescriptor(v,'x');gc();return d.value===undefined?7:99", "7"),
            ("delete v.x;v.x=88;return 7", "88"),
            ("delete v.x;return 7", "undefined"),
            ("for(let i=0;i<100;i++)v['k'+i]=i;gc();return 7", "7"),
            ("const x=v.x;return x===undefined?7:99", "7"),
            ("Object.freeze(v);return 7", "undefined"),
        ] {
            let v=Object::new(ctx.clone()).unwrap();ctx.globals().set("v",v.clone()).unwrap();let f:Function=ctx.eval(format!("()=>{{{body}}}")).unwrap();v.prop_host_lazy("x",&f).unwrap();let s:String=ctx.eval("String(v.x)").catch(&ctx).unwrap();assert_eq!(s,expected,"{body}");
        }
        let v=Object::new(ctx.clone()).unwrap();ctx.globals().set("v",v.clone()).unwrap();ctx.eval::<(),_>("globalThis.calls=0;globalThis.error={tag:1}").unwrap();let f:Function=ctx.eval("()=>{calls++;gc();throw error}").unwrap();v.prop_host_lazy("x",&f).unwrap();assert!(ctx.eval::<bool,_>("(()=>{let a,b;try{v.x}catch(e){a=e}gc();try{v.x}catch(e){b=e}return a===error&&b===error&&calls===1})()").unwrap());
        let a=Array::new(ctx.clone()).unwrap();a.set(0,3).unwrap();let f=Function::new(ctx.clone(),||7).unwrap();assert!(a.as_object().prop_host_lazy(0u32,&f).is_err(),"existing dense element must error, never abort");ctx.catch();
    });
}
#[test]
fn native_lazy_loader_cycles_are_traced_and_reclaimed() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    struct Dropped(Arc<AtomicUsize>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        let dropped=Dropped(h);let keep=Function::new(ctx.clone(),move ||{let _=&dropped;}).unwrap();ctx.globals().set("keep",keep).unwrap();
        ctx.eval::<(),_>("globalThis.v={};globalThis.loader=(()=>{const owner=v;const native=keep;return ()=>{native();return owner}})()").unwrap();let v:Object=ctx.globals().get("v").unwrap();let f:Function=ctx.globals().get("loader").unwrap();v.prop_host_lazy("x",&f).unwrap();drop(v);drop(f);ctx.eval::<(),_>("delete globalThis.v;delete globalThis.loader;delete globalThis.keep").unwrap();ctx.run_gc();assert_eq!(hits.load(Ordering::Relaxed),1,"native lazy payloads must trace JS loader cycles");
        let _:Value=ctx.eval("0").unwrap();
    });
}

#[test]
fn native_lazy_inherited_owner_stays_rooted_when_callback_detaches_it() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.globals()
            .set("gc", Func::from(|ctx: rquickjs::Ctx| ctx.run_gc()))
            .unwrap();
        for operation in [
            "child.x",
            "Reflect.set(child,'x',42)",
            "Reflect.has(child,'missing')",
        ] {
            for _ in 0..100 {
                let owner = Object::new(ctx.clone()).unwrap();
                ctx.globals().set("parent", owner.clone()).unwrap();
                ctx.eval::<(), _>(
                    "globalThis.child=Object.create(parent);delete globalThis.parent",
                )
                .unwrap();
                let f: Function = ctx
                    .eval("()=>{Object.setPrototypeOf(child,null);gc();return 7}")
                    .unwrap();
                owner.prop_host_lazy("x", &f).unwrap();
                drop(owner);
                drop(f);
                let _: Value = ctx.eval(operation).catch(&ctx).unwrap();
                ctx.run_gc();
            }
        }
    });
}
#[test]
fn native_lazy_overwriting_and_deleting_do_not_load_discarded_values() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let f = Function::new(ctx.clone(), move || {
            h.fetch_add(1, Ordering::Relaxed);
            7
        })
        .unwrap();
        let v = Object::new(ctx.clone()).unwrap();
        v.prop_host_lazy("x", &f).unwrap();
        v.prop_host_lazy("y", &f).unwrap();
        ctx.globals().set("v", v.clone()).unwrap();
        assert!(
            ctx.eval::<bool, _>("v.x=undefined;delete v.y;v.x===undefined&&!('y'in v)")
                .unwrap()
        );
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        assert!(!v.is_host_lazy_pristine(2));
    });
}

#[test]
fn native_lazy_array_shrink_never_skips_slots_during_shape_compaction() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        let a=Array::new(ctx.clone()).unwrap();a.as_object().set("length",96).unwrap();
        let f=Function::new(ctx.clone(),||7).unwrap();a.as_object().init_host_lazy_array(&f).unwrap();
        ctx.globals().set("a",a).unwrap();
        assert!(ctx.eval::<bool,_>("for(let i=0;i<40;i++)delete a[i];a.length=0;a.length=96;Object.keys(a).length===0&&a[95]===undefined").unwrap());
    });
}

#[test]
fn native_lazy_bulk_array_gc_errors_and_partial_initialization_are_safe() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.globals().set("gc",Func::from(|ctx:rquickjs::Ctx|ctx.run_gc())).unwrap();
        let a=Array::new(ctx.clone()).unwrap();a.as_object().set("length",200).unwrap();
        let f:Function=ctx.eval("k=>{gc();if(k==='2')throw k;return 'value:'+k}").unwrap();
        a.as_object().init_host_lazy_array(&f).unwrap();assert!(a.as_object().is_host_lazy_pristine(200));
        ctx.globals().set("a",a).unwrap();
        assert!(ctx.eval::<bool,_>("(()=>{try{a[2]}catch(e){if(e!=='2')return false}delete a[3];a[4]=9;gc();return a[0]==='value:0'&&a[199]==='value:199'&&a[4]===9})()").unwrap());
        let b=Array::new(ctx.clone()).unwrap();b.set(3,9).unwrap();
        assert!(b.as_object().init_host_lazy_array(&f).is_err());ctx.catch();drop(b);ctx.run_gc();
        assert!(Object::new(ctx).unwrap().init_host_lazy_array(&f).is_err());
    });
}

#[test]
fn batch_host_objects_share_only_immutable_shapes_and_arrays_are_dense() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        for count in [0, 1, 2, 8, 16, 17, 64, 80] {
            let properties = (0..count).map(|i| (
                rquickjs::Atom::from_str(ctx.clone(), &format!("k{i}")).unwrap(),
                Value::new_int(ctx.clone(), i),
            )).collect::<Vec<_>>();
            let a = Object::from_data(ctx.clone(), &properties).unwrap();
            let b = Object::from_data(ctx.clone(), &properties).unwrap();
            assert_eq!(a.len(), count as usize);
            if count > 0 {
                a.remove("k0").unwrap();
                a.define_data_property("new", 3).unwrap();
                assert_eq!(b.get::<_, i32>("k0").unwrap(), 0);
                assert!(!b.contains_key("new").unwrap());
            }
            let values = properties.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>();
            let array = Array::from_values(ctx.clone(), &values).unwrap();
            assert_eq!(array.len(), count as usize);
            ctx.globals().set("batch", array).unwrap();
            assert!(ctx.eval::<bool,_>("Array.isArray(batch)&&Object.getPrototypeOf(batch)===Array.prototype&&Object.keys(batch).length===batch.length").unwrap());
            ctx.run_gc();
        }
    });
}

#[test]
fn data_reads_observe_writes_descriptors_prototypes_and_proxy_traps() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.globals().set("gc",Func::from(|ctx:rquickjs::Ctx|ctx.run_gc())).unwrap();
        let passed:bool=ctx.eval(r#"(()=>{
            function ok(v){if(!v)throw Error('data read semantic mismatch')}
            function read(v){return v.x}
            function invoke(v){return v.fn()}
            function warm(v,expected){for(let i=0;i<200;i++)ok(read(v)===expected)}
            for(let round=0;round<100;round++) {
                const a={x:1,y:2},b={x:3,y:4};warm(a,1);warm(b,3);
                a.x=7;ok(read(a)===7&&read(b)===3);
                let calls=0;Object.defineProperty(a,'x',{get(){gc();calls++;return 9},configurable:true});
                ok(read(a)===9&&read(a)===9&&calls===2);
                delete a.x;ok(read(a)===undefined);
                a.x=11;warm(a,11);Object.freeze(a);warm(a,11);
                const parent={x:13},child=Object.create(parent);warm(child,13);
                parent.x=17;ok(read(child)===17);child.x=19;ok(read(child)===19&&read(parent)===17);
                delete child.x;Object.setPrototypeOf(child,{x:23});warm(child,23);
                let traps=0;const proxy=new Proxy({x:29},{get(t,k,r){traps++;return Reflect.get(t,k,r)}});
                ok(read(proxy)===29&&read(proxy)===29&&traps===2);
                const revoke=Proxy.revocable({x:31},{});warm(revoke.proxy,31);revoke.revoke();
                let threw=false;try{read(revoke.proxy)}catch{threw=true}ok(threw);
                const v={fn(){return this.n},n:37};for(let i=0;i<200;i++)ok(invoke(v)===37);
                v.fn=function(){return this.n+1};ok(invoke(v)===38);
                Object.defineProperty(v,'fn',{get(){gc();return function(){return this.n+2}},configurable:true});
                ok(invoke(v)===39);
                // Many layouts force eviction; ordinary dictionary shapes must
                // never be trusted after insertion/deletion/compaction.
                for(let i=0;i<300;i++){const o={x:i};for(let j=0;j<i%80;j++)o['k'+j]=j;warm(o,i);delete o.x;o.x=-i;ok(read(o)===-i)}
                gc();
            }
            return true;
        })()"#).catch(&ctx).unwrap();
        assert!(passed);
    });
}

#[test]
fn native_container_placeholder_is_constant_sized_and_expands_once() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.eval::<(), _>("globalThis.containerHits=0").unwrap();
        let load: Function = ctx.eval("()=>{containerHits++;return {x:7}}").unwrap();
        let v = Object::new_host_lazy_container(ctx.clone(), false, 1, &load).unwrap();
        assert!(v.is_host_lazy_pristine(1));
        ctx.globals().set("v", v).unwrap();
        assert!(ctx.eval::<bool,_>("Object.getPrototypeOf(v)===Object.prototype && !Array.isArray(v)").unwrap());
        assert_eq!(ctx.eval::<usize, _>("containerHits").unwrap(), 0);
        assert!(ctx.eval::<bool,_>("Object.keys(v).join(',')==='x' && Object.getOwnPropertyDescriptor(v,'x').value===7 && v.x===7").unwrap());
        assert_eq!(ctx.eval::<usize, _>("containerHits").unwrap(), 1);
        let load: Function = ctx.eval("()=>[3,4,5]").unwrap();
        let a = Object::new_host_lazy_container(ctx.clone(), true, 3, &load).unwrap();
        assert!(a.is_host_lazy_pristine(3));
        ctx.globals().set("a", a).unwrap();
        assert!(ctx.eval::<bool,_>("Array.isArray(a)&&a.length===3&&Object.getPrototypeOf(a)===Array.prototype&&[...a].join(',')==='3,4,5'").unwrap());
        // Metadata allocation must not scale with pending array length.
        let huge = Object::new_host_lazy_container(ctx.clone(), true, 1000000, &load).unwrap();
        assert!(huge.is_host_lazy_pristine(1000000));
    });
}

#[test]
fn native_container_differential_semantics_reentry_and_sticky_errors() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.globals().set("gc", Func::from(|ctx: rquickjs::Ctx|ctx.run_gc())).unwrap();
        for (body, array, count, operations) in [
            ("({x:7,y:8})",false,2,vec![
                "Object.keys(v)","Reflect.ownKeys(v)","'x' in v", "Object.hasOwn(v,'x')",
                "Object.getOwnPropertyDescriptors(v)","v.x=9;v", "delete v.x;v", "v.z=1;v",
                "Object.defineProperty(v,'x',{get(){return 11},enumerable:true});v",
                "Object.setPrototypeOf(v,{z:9});[v.z,v.x,Object.keys(v)]",
                "Object.preventExtensions(v);[Reflect.set(v,'z',9),Object.keys(v)]",
                "Object.freeze(v);[Object.isFrozen(v),v]", "let r=[];for(let k in v)r.push(k);r",
                "const child=Object.create(v);child.x=9;[child.x,v.x]",
                "class A extends class{constructor(){return v}}{#x=1;get(){return this.#x}};[A.prototype.get.call(new A()),v.x]",
            ]),
            ("[3,4,5]",true,3,vec![
                "v[1]", "Object.keys(v)","Object.getOwnPropertyDescriptors(v)",
                "v.length=1;v", "Object.defineProperty(v,'length',{value:1});v", "delete v[0];v",
                "v.push(9);v", "v.unshift(1);v", "v.splice(1,1,9);v", "v.reverse();v",
                "Object.freeze(v);[Object.isFrozen(v),v]", "Object.seal(v);v", "[...v]",
                "Array.prototype.map.call(v,x=>x*2)","let r=[];for(let k in v)r.push(k);r",
                "Object.setPrototypeOf(v,null);Object.keys(v)",
            ])
        ] {
            let load:Function=ctx.eval(format!("()=>{body}")).unwrap();
            for operation in operations {
                // Last-expression result via eval keeps each operation identical.
                let actual2:String=ctx.eval(format!("globalThis.v=({body});JSON.stringify(eval({:?}))",operation)).catch(&ctx).unwrap_or_else(|e|panic!("eager {operation}: {e:?}"));
                let v=Object::new_host_lazy_container(ctx.clone(),array,count,&load).unwrap();
                ctx.globals().set("v",v).unwrap();
                let lazy:String=ctx.eval(format!("JSON.stringify(eval({:?}))",operation)).catch(&ctx).unwrap();
                assert_eq!(lazy,actual2,"{body}: {operation}");
            }
        }
        for body in ["()=>{gc();throw error}","()=>{gc();return v}","()=>{gc();v.x=1;return {x:7}}", "()=>42", "()=>new Date()", "()=>{const o={x:7};globalThis.aliased=o;return o}"] {
            ctx.eval::<(),_>("globalThis.error={tag:1};globalThis.calls=0").unwrap();
            let load:Function=ctx.eval(format!("(()=>{{const f={body};return ()=>{{calls++;return f()}}}})()")).unwrap();
            let v=Object::new_host_lazy_container(ctx.clone(),false,1,&load).unwrap();
            ctx.globals().set("v",v).unwrap();
            assert!(ctx.eval::<bool,_>("(()=>{let a,b;try{v.x}catch(e){a=e}gc();try{v.x}catch(e){b=e}return a!==undefined&&a===b&&calls===1})()").unwrap(),"{body}");
        }
        for operation in ["child.x", "Reflect.set(child,'x',42)", "Reflect.has(child,'missing')"] {
            for _ in 0..50 {
                let load:Function=ctx.eval("()=>{Object.setPrototypeOf(child,null);gc();return {x:7}}").unwrap();
                let parent=Object::new_host_lazy_container(ctx.clone(),false,1,&load).unwrap();
                ctx.globals().set("parent",parent).unwrap();
                ctx.eval::<(),_>("globalThis.child=Object.create(parent);delete globalThis.parent").unwrap();
                let _:Value=ctx.eval(operation).catch(&ctx).unwrap();
                ctx.run_gc();
            }
        }
    });
}

#[test]
fn regexp_flags_preserve_native_generic_override_and_reentrant_semantics() {
    let rt = Runtime::new().unwrap();
    let cx = Context::full(&rt).unwrap();
    cx.with(|ctx| {
        ctx.globals()
            .set("gc", Func::from(|ctx: rquickjs::Ctx| ctx.run_gc()))
            .unwrap();
        let passed: bool = ctx
            .eval(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../vendor/rquickjs-sys/tests/regexp-flags.js"
            )))
            .catch(&ctx)
            .unwrap();
        assert!(passed);
    });
}
