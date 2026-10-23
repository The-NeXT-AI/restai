/* Local extension stress test; run via scripts/check_quickjs_native.sh. */
#include "quickjs.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#if defined(__APPLE__)
#include <malloc/malloc.h>
#elif defined(__linux__)
#include <malloc.h>
#endif

static JSValue gc(JSContext *ctx, JSValueConst self, int argc, JSValueConst *argv) {
    JS_RunGC(JS_GetRuntime(ctx));
    return JS_UNDEFINED;
}
static JSValue lazy(JSContext *ctx, JSValueConst self, int argc, JSValueConst *argv) {
    if (argc != 3) return JS_ThrowTypeError(ctx, "three args");
    JSAtom key = JS_ValueToAtom(ctx, argv[1]);
    if (!key) return JS_EXCEPTION;
    int result = JS_DefineHostLazyProperty(ctx, argv[0], key, argv[2]);
    JS_FreeAtom(ctx, key);
    return result < 0 ? JS_EXCEPTION : JS_UNDEFINED;
}
static JSValue lazy_array(JSContext *ctx, JSValueConst self, int argc, JSValueConst *argv) {
    if (argc != 2) return JS_ThrowTypeError(ctx, "two args");
    return JS_DefineHostLazyArray(ctx, argv[0], argv[1]) < 0 ? JS_EXCEPTION : JS_UNDEFINED;
}
static JSValue container(JSContext *ctx, JSValueConst self, int argc, JSValueConst *argv) {
    uint32_t count;
    if (argc != 3 || JS_ToUint32(ctx, &count, argv[1])) return JS_EXCEPTION;
    return JS_NewHostLazyContainer(ctx, JS_ToBool(ctx, argv[0]), count, argv[2]);
}
static void check(JSContext *ctx, const char *src) {
    JSValue result = JS_Eval(ctx, src, strlen(src), "host-lazy-test", JS_EVAL_TYPE_GLOBAL);
    if (JS_IsException(result)) {
        JSValue e = JS_GetException(ctx);
        const char *text = JS_ToCString(ctx, e);
        fprintf(stderr, "FAIL: %s\n", text ? text : "unknown exception");
        JS_FreeCString(ctx, text); JS_FreeValue(ctx, e);
        assert(0);
    }
    JS_FreeValue(ctx, result);
}
static void allocation_accounting(JSContext *ctx) {
    JSRuntime *rt = JS_GetRuntime(ctx);
    JSMemoryUsage before, after;
    void *items[600];size_t sum = 0;
    JS_ComputeMemoryUsage(rt, &before);
    for (int i = 0; i < 600; i++) {
        size_t requested = 1 + (i * 37) % 4096;
        items[i] = js_malloc(ctx, requested);assert(items[i]);
        size_t actual = js_malloc_usable_size(ctx, items[i]);
#if defined(__APPLE__)
        assert(actual == malloc_size(items[i]));
#elif defined(__linux__)
        assert(actual == malloc_usable_size(items[i]));
#endif
        assert(actual >= requested);
        sum += actual;
#if !defined(__APPLE__)
        sum += 8; /* engine MALLOC_OVERHEAD */
#endif
    }
    JS_ComputeMemoryUsage(rt, &after);
    assert(after.malloc_count == before.malloc_count + 600);
    assert(after.malloc_size == before.malloc_size + sum);
    /* Realloc growth, shrink, failure and eviction all keep exact accounting. */
    for (int i = 0; i < 600; i++) {
        size_t old = js_malloc_usable_size(ctx, items[i]);
        void *p = js_realloc(ctx, items[i], 1 + (i * 61) % 8192);assert(p);
        items[i] = p;
        size_t actual = js_malloc_usable_size(ctx, p);
#if defined(__APPLE__)
        assert(actual == malloc_size(p));
#elif defined(__linux__)
        assert(actual == malloc_usable_size(p));
#endif
        sum = sum - old + actual;
    }
    JS_ComputeMemoryUsage(rt, &after);
    assert(after.malloc_size == before.malloc_size + sum);
    JS_SetMemoryLimit(rt, after.malloc_size);
    assert(js_realloc_rt(rt, items[0], 1024 * 1024) == NULL);
    JS_SetMemoryLimit(rt, (size_t)-1);
    for (int i = 599; i >= 0; i--) js_free(ctx, items[i]);
    JS_ComputeMemoryUsage(rt, &after);
    assert(after.malloc_size == before.malloc_size);
    assert(after.malloc_count == before.malloc_count);
}
static uint32_t checksum_reference(const uint8_t *p, size_t n) {
    uint32_t h=0,a=0,b=0,c=0;size_t i;
    for(i=0;i+4<n;i+=4) {
        uint32_t v;memcpy(&v,p+i,sizeof(v));
        h=(h+v)*0x9e370001u;
    }
    switch(n-i) {
    case 3:c=(uint32_t)p[i+2]; /* fall through */
    case 2:b=(uint32_t)p[i+1]; /* fall through */
    case 1:a=(uint32_t)p[i]; /* fall through */
    default:break;
    }
    return (h+(a|b<<8|c<<16))*0x9e370001u;
}
static void checksum_compatibility(JSContext *ctx) {
    char text[513];
    for(size_t len=0;len<sizeof(text);len++) {
        for(size_t i=0;i<len;i++)text[i]=(char)((i*73+len*11)&255);
        JSValue str=JS_NewStringLen(ctx,text,len);size_t n;
        uint8_t *blob=JS_WriteObject(ctx,&n,str,0);assert(blob&&n>=5);
        uint32_t hash;memcpy(&hash,blob+1,sizeof(hash));
        assert(hash==checksum_reference(blob+5,n-5));
        JSValue read=JS_ReadObject(ctx,blob,n,0);assert(!JS_IsException(read));
        JS_FreeValue(ctx,read);JS_FreeValue(ctx,str);js_free(ctx,blob);
    }
}
static void indexed_bytecode(JSContext *ctx) {
    JSRuntime *rt = JS_GetRuntime(ctx);
    const char *src = "(()=>{let total=0;const a={x:2,y:3};"
                      "for(let i=0;i<10;i++)total+=a.x+a.y;"
                      "class Box{value(){return total}};"
                      "const f=(x)=>({[x]:new Box().value()});"
                      "return f('answer').answer;})()";
    JSValue compiled = JS_Eval(ctx, src, strlen(src), "indexed-test.js",
                              JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY);
    assert(!JS_IsException(compiled));
    size_t length;
    uint8_t *bytes = JS_WriteObject(ctx, &length, compiled,
                                   JS_WRITE_OBJ_BYTECODE | JS_WRITE_OBJ_ATOM_INDEX);
    assert(bytes && length > 5);
    JS_FreeValue(ctx, compiled);
    for (int round = 0; round < 50; round++) {
        JSValue loaded = JS_ReadObject(ctx, bytes, length, JS_READ_OBJ_BYTECODE);
        assert(!JS_IsException(loaded));
        JSValue result = JS_EvalFunction(ctx, loaded);
        assert(!JS_IsException(result));
        int n;assert(JS_ToInt32(ctx, &n, result) == 0 && n == 50);
        JS_FreeValue(ctx, result);JS_RunGC(rt);
    }
    /* Every prefix is checksum-bypassed only inside this native test. New
       partial relocation cleanup must free exactly the duplicated operands. */
    memset(bytes + 1, 0xff, 4);
    for (size_t end = 0; end < length; end++) {
        JSValue loaded = JS_ReadObject(ctx, bytes, end, JS_READ_OBJ_BYTECODE);
        if (JS_IsException(loaded)) JS_FreeValue(ctx, JS_GetException(ctx));
        else JS_FreeValue(ctx, loaded);
    }
    for (size_t extra = 0; extra < 32768; extra += 128) {
        JSMemoryUsage usage;JS_ComputeMemoryUsage(rt, &usage);
        JS_SetMemoryLimit(rt, usage.malloc_size + extra);
        JSValue loaded = JS_ReadObject(ctx, bytes, length, JS_READ_OBJ_BYTECODE);
        if (JS_IsException(loaded)) JS_FreeValue(ctx, JS_GetException(ctx));
        else JS_FreeValue(ctx, loaded);
        JS_SetMemoryLimit(rt, (size_t)-1);JS_RunGC(rt);
    }
    js_free(ctx, bytes);
}
static void read_export(JSContext *ctx) {
    JSValue obj = JS_NewObject(ctx);
    JSValue load = JS_NewCFunction(ctx, gc, "load", 0);
    JSAtom x = JS_NewAtom(ctx, "x"), y = JS_NewAtom(ctx, "y");
    assert(JS_DefineHostLazyProperty(ctx, obj, x, load) == 1);
    assert(JS_DefineHostLazyProperty(ctx, obj, y, load) == 1);
    JSValue value = JS_GetProperty(ctx, obj, x); /* undefined, callback runs GC */
    JSHostObservation observed = {x, 0, value};
    assert(JS_IsHostLazyUnchanged(ctx, obj, 2, 1, &observed));
    assert(!JS_IsHostLazyUnchanged(ctx, obj, 2, 0, NULL));
    assert(JS_DeleteProperty(ctx, obj, x, JS_PROP_THROW) == 1);
    assert(JS_DefinePropertyValue(ctx, obj, x, JS_DupValue(ctx, value), JS_PROP_C_W_E) == 1);
    assert(!JS_IsHostLazyUnchanged(ctx, obj, 2, 1, &observed)); /* reordered */
    JS_FreeValue(ctx, value);JS_FreeValue(ctx, obj);JS_FreeValue(ctx, load);
    JS_FreeAtom(ctx, x);JS_FreeAtom(ctx, y);
}
static void bulk_objects(JSContext *ctx) {
    JSRuntime *rt = JS_GetRuntime(ctx);
    JSHostProperty props[80];
    char name[32];
    for (int i = 0; i < 80; i++) {
        snprintf(name, sizeof(name), "host_%d", i);
        props[i].atom = JS_NewAtom(ctx, name);
        props[i].value = JS_NewString(ctx, name);
        assert(props[i].atom && !JS_IsException(props[i].value));
    }
    /* Multiple live objects share shapes; writes must detach the shape. */
    for (int n = 1; n <= 80; n++) {
        JSValue a = JS_NewHostObjectFrom(ctx, n, props);
        JSValue b = JS_NewHostObjectFrom(ctx, n, props);
        assert(!JS_IsException(a) && !JS_IsException(b));
        assert(JS_DeleteProperty(ctx, a, props[0].atom, JS_PROP_THROW) == 1);
        assert(JS_HasProperty(ctx, b, props[0].atom) == 1);
        JS_FreeValue(ctx, a); JS_FreeValue(ctx, b); JS_RunGC(rt);
    }
    /* Duplicate-key slow path and OOM must never consume borrowed inputs. */
    JSAtom saved = props[2].atom;
    props[2].atom = props[0].atom;
    JSValue duplicate = JS_NewHostObjectFrom(ctx, 8, props);
    assert(!JS_IsException(duplicate));
    JSValue v = JS_GetProperty(ctx, duplicate, props[0].atom);
    const char *str = JS_ToCString(ctx, v);
    assert(str && strcmp(str, "host_2") == 0);
    JS_FreeCString(ctx, str); JS_FreeValue(ctx, v); JS_FreeValue(ctx, duplicate);
    props[2].atom = saved;
    for (size_t extra = 0; extra < 8192; extra += 16) {
        JSMemoryUsage usage; JS_ComputeMemoryUsage(rt, &usage);
        JS_SetMemoryLimit(rt, usage.malloc_size + extra);
        JSValue obj = JS_NewHostObjectFrom(ctx, 80, props);
        if (JS_IsException(obj)) JS_FreeValue(ctx, JS_GetException(ctx));
        else JS_FreeValue(ctx, obj);
        JS_SetMemoryLimit(rt, (size_t)-1); JS_RunGC(rt);
    }
    for (int i = 0; i < 80; i++) {
        const char *str = JS_ToCString(ctx, props[i].value);
        assert(str); JS_FreeCString(ctx, str);
        JS_FreeValue(ctx, props[i].value); JS_FreeAtom(ctx, props[i].atom);
    }
}
static void regexp_flags(JSContext *ctx) {
    FILE *f = fopen("vendor/rquickjs-sys/tests/regexp-flags.js", "rb");
    assert(f && fseek(f, 0, SEEK_END) == 0);
    long length = ftell(f);assert(length > 0 && fseek(f, 0, SEEK_SET) == 0);
    char *source = malloc((size_t)length + 1);assert(source);
    assert(fread(source, 1, (size_t)length, f) == (size_t)length);
    fclose(f);source[length] = 0;check(ctx, source);free(source);

    JSRuntime *rt = JS_GetRuntime(ctx);
    JSContext *peer = JS_NewContext(rt);assert(peer);
    JSValue global = JS_GetGlobalObject(ctx);
    JSValue peer_global = JS_GetGlobalObject(peer);
    JS_SetPropertyStr(ctx, global, "peer", JS_DupValue(ctx, peer_global));
    JS_SetPropertyStr(peer, peer_global, "originalRealm", JS_DupValue(peer, global));
    check(ctx,
        "(()=>{const p=RegExp.prototype,q=peer.RegExp.prototype;"
        "const f=Object.getOwnPropertyDescriptor(p,'flags').get;"
        "const g=Object.getOwnPropertyDescriptor(q,'flags').get;"
        "const r=/a/g,s=new peer.RegExp('a','iy');"
        "for(let i=0;i<100;i++){ok(f.call(s)==='iy');ok(g.call(r)==='g')}"
        "const d=Object.getOwnPropertyDescriptor(p,'global');"
        "try {Object.defineProperty(p,'global',{value:false,configurable:true});"
        "ok(f.call(r)==='');ok(g.call(r)==='');ok(f.call(s)==='iy');ok(g.call(s)==='iy');"
        "Object.setPrototypeOf(r,q);ok(f.call(r)==='g');ok(g.call(r)==='g');"
        "}finally{Object.defineProperty(p,'global',d)}"
        "const h=Object.getOwnPropertyDescriptor(q,'hasIndices').get;"
        "Object.defineProperty(p,'hasIndices',{get:h,configurable:true});"
        "try{ok(f.call(/a/d)==='d')}finally{"
        "Object.defineProperty(p,'hasIndices',Object.getOwnPropertyDescriptor(q,'hasIndices'))}"
        "const foreign=new peer.Proxy({}, {get(){throw new peer.TypeError('foreign')}});"
        "let caught=false;try{f.call(foreign)}catch(e){caught=e instanceof peer.TypeError}ok(caught);"
        "})();delete peer.originalRealm;delete globalThis.peer;"
    );
    JS_FreeValue(peer, peer_global);JS_FreeValue(ctx, global);
    JS_FreeContext(peer);JS_RunGC(rt);
}
static void regexp_context_oom(void) {
    for (size_t limit = 24000; limit < 240000; limit += 512) {
        JSRuntime *rt = JS_NewRuntime();assert(rt);
        JS_SetDumpFlags(rt, JS_DUMP_LEAKS | JS_DUMP_ATOM_LEAKS | JS_ABORT_ON_LEAKS);
        JS_SetMemoryLimit(rt, limit);
        JSContext *ctx = JS_NewContext(rt);
        JS_SetMemoryLimit(rt, (size_t)-1);
        if (ctx) {
            check(ctx, "if(/a/dgimsuy.flags!=='dgimsuy')throw Error('flags')");
            JS_FreeContext(ctx);
        }
        JS_RunGC(rt);
        /* A failed realm must not poison later realms on the same runtime. */
        ctx = JS_NewContext(rt);assert(ctx);
        check(ctx, "if(/a/g.flags!=='g')throw Error('recovered flags')");
        JS_FreeContext(ctx);JS_RunGC(rt);JS_FreeRuntime(rt);
    }
}
int main(void) {
    JSRuntime *rt = JS_NewRuntime(); assert(rt);
    JS_SetDumpFlags(rt, JS_DUMP_LEAKS | JS_DUMP_ATOM_LEAKS | JS_ABORT_ON_LEAKS);
    JSContext *ctx = JS_NewContext(rt); assert(ctx);
    JSValue global = JS_GetGlobalObject(ctx);
    JS_SetPropertyStr(ctx, global, "gc", JS_NewCFunction(ctx, gc, "gc", 0));
    JS_SetPropertyStr(ctx, global, "lazy", JS_NewCFunction(ctx, lazy, "lazy", 3));
    JS_SetPropertyStr(ctx, global, "lazyArray", JS_NewCFunction(ctx, lazy_array, "lazyArray", 2));
    JS_SetPropertyStr(ctx, global, "container", JS_NewCFunction(ctx, container, "container", 3));
    JS_FreeValue(ctx, global);
    check(ctx,
        "function ok(v){if(!v)throw Error('assertion')}"
        "for(let n=0;n<250;n++){"
        " let hits=0;let v=container(false,2,()=>{hits++;gc();return {x:7,y:8}});"
        " ok(hits===0&&Object.getPrototypeOf(v)===Object.prototype);"
        " ok(Object.keys(v).join(',')==='x,y'&&v.x===7&&hits===1);"
        " v=container(false,2,()=>({x:7,y:8}));delete v.x;ok(Object.keys(v).join(',')==='y');"
        " v=container(false,2,()=>({x:7,y:8}));v.x=9;ok(v.x===9&&v.y===8);"
        " v=container(false,2,()=>({x:7,y:8}));Object.preventExtensions(v);ok('x' in v&&!Reflect.set(v,'z',1));"
        " v=container(false,2,()=>({x:7,y:8}));Object.freeze(v);ok(Object.isFrozen(v)&&v.x===7);"
        " let a=container(true,3,()=>[3,4,5]);ok(Array.isArray(a)&&a.length===3);"
        " a.length=1;ok(JSON.stringify(a)==='[3]');"
        " a=container(true,3,()=>[3,4,5]);ok([...a].join(',')==='3,4,5');"
        " a=container(true,3,()=>[3,4,5]);a.splice(1,1,9);ok(a.join(',')==='3,9,5');"
        " a=container(true,3,()=>[3,4,5]);Object.freeze(a);ok(Object.isFrozen(a)&&a[2]===5);"
        " let calls=0,e={};v=container(false,1,()=>{calls++;gc();throw e});"
        " for(let i=0;i<2;i++){try{v.x;throw Error('missing')}catch(x){ok(x===e)}}ok(calls===1);"
        " v=container(false,1,()=>{v.x=99;return {x:7}});"
        " let e1,e2;try{v.x}catch(x){e1=x}gc();try{v.x}catch(x){e2=x}ok(e1&&e1===e2);"
        " let alias={x:7};v=container(false,1,()=>alias);try{v.x;throw 1}catch(x){ok(x!==1)}ok(alias.x===7);"
        " let parent=container(false,1,()=>{Object.setPrototypeOf(child,null);gc();return {x:7}});"
        " let child=Object.create(parent);parent=null;ok(child.x===7);"
        " parent=container(false,1,()=>{Object.setPrototypeOf(child,null);gc();return {x:7}});"
        " child=Object.create(parent);parent=null;ok(Reflect.set(child,'x',42)&&child.x===42);"
        " parent=container(false,1,()=>{Object.setPrototypeOf(child,null);gc();return {x:7}});"
        " child=Object.create(parent);parent=null;ok(!Reflect.has(child,'missing'));"
        " let holder={};holder.v=container(false,1,(()=>{const keep=holder;return ()=>({x:keep.v})})());"
        " holder=null;gc();"
        "}"
    );
    /* Pending storage must remain constant for a million-index array. */
    JSValue load = JS_Eval(ctx, "()=>[]", 6, "body", JS_EVAL_TYPE_GLOBAL);
    assert(!JS_IsException(load));
    JSMemoryUsage before, after; JS_ComputeMemoryUsage(rt, &before);
    JSValue pending = JS_NewHostLazyContainer(ctx, true, 1000000, load);
    assert(!JS_IsException(pending)); JS_ComputeMemoryUsage(rt, &after);
    assert(after.malloc_size - before.malloc_size < 4096);
    assert(JS_IsHostLazyPristine(ctx, pending, 1000000));
    JS_FreeValue(ctx, pending); JS_FreeValue(ctx, load);
    /* Failure during creation OR deferred body build must remain reclaimable. */
    for (size_t extra=0;extra<16384;extra+=16) {
        load = JS_Eval(ctx, "()=>Array.from({length:96},(_,i)=>i)", 34, "body", JS_EVAL_TYPE_GLOBAL);
        assert(!JS_IsException(load));
        JS_ComputeMemoryUsage(rt, &before);
        JS_SetMemoryLimit(rt, before.malloc_size+extra);
        pending = JS_NewHostLazyContainer(ctx, true, 96, load);
        if (JS_IsException(pending)) JS_FreeValue(ctx, JS_GetException(ctx));
        else {
            JSValue item=JS_GetPropertyUint32(ctx,pending,0);
            if (JS_IsException(item)) JS_FreeValue(ctx,JS_GetException(ctx));
            else JS_FreeValue(ctx,item);
            JS_FreeValue(ctx,pending);
        }
        JS_SetMemoryLimit(rt,(size_t)-1);
        JS_FreeValue(ctx,load);JS_RunGC(rt);
    }
    check(ctx,
        "function ok(v){if(!v)throw Error('assertion')}"
        "for(let n=0;n<500;n++){"
        " let v={};lazy(v,'x',()=>{for(let i=0;i<100;i++)v['k'+i]=i;gc();return 7});ok(v.x===7);"
        " v={};lazy(v,'x',()=>{delete v.x;v.x=88;gc();return 7});ok(v.x===88);"
        " v={};lazy(v,'x',()=>{Object.freeze(v);gc();return 7});ok(v.x===undefined);"
        " v={};lazy(v,'x',()=>{v.x=undefined;gc();return 7});ok(v.x===undefined);"
        " v={};lazy(v,'x',()=>{delete v.x;v.x=undefined;gc();return 7});ok(v.x===undefined);"
        " v={};lazy(v,'x',()=>{Object.defineProperty(v,'x',{value:undefined});gc();return 7});ok(v.x===undefined);"
        " v={};let count=0,e={};lazy(v,'x',()=>{count++;gc();throw e});"
        " for(let i=0;i<2;i++){try{v.x;throw Error('missing exception')}catch(x){ok(x===e)}}ok(count===1);"
        " v={};lazy(v,'x',()=>{throw Error('must not load')});v.x=3;ok(v.x===3);"
        " let a=new Array(96);lazyArray(a,()=>7);"
        " for(let i=0;i<40;i++)delete a[i];a.length=0;a.length=96;ok(Object.keys(a).length===0);"
        " let parent={};let child=Object.create(parent);"
        " lazy(parent,'x',()=>{Object.setPrototypeOf(child,null);gc();return 7});parent=null;ok(child.x===7);"
        " parent={};child=Object.create(parent);"
        " lazy(parent,'x',()=>{Object.setPrototypeOf(child,null);gc();return 7});parent=null;"
        " ok(Reflect.set(child,'x',42));ok(child.x===42);"
        " let cycle={};lazy(cycle,'x',(()=>{const held=cycle;return ()=>held})());cycle=null;gc();"
        "}"
    );
    /* Force allocation failures at many points of payload/shape initialization. */
    for (size_t extra = 0; extra < 32768; extra += 16) {
        JSMemoryUsage usage; JS_ComputeMemoryUsage(rt, &usage);
        JSValue obj = JS_NewObject(ctx);
        JSValue fn = JS_NewCFunction(ctx, gc, "load", 0);
        JSAtom key = JS_NewAtom(ctx, "oom");
        JS_SetMemoryLimit(rt, usage.malloc_size + extra);
        int ret = JS_DefineHostLazyProperty(ctx, obj, key, fn);
        if (ret < 0) JS_FreeValue(ctx, JS_GetException(ctx));
        JS_SetMemoryLimit(rt, (size_t)-1);
        JS_FreeAtom(ctx, key);JS_FreeValue(ctx, fn);JS_FreeValue(ctx, obj);
        JS_RunGC(rt);
        obj = JS_NewArray(ctx);
        JS_SetPropertyStr(ctx, obj, "length", JS_NewInt32(ctx, 96));
        fn = JS_NewCFunction(ctx, gc, "load", 0);
        JS_ComputeMemoryUsage(rt, &usage);
        JS_SetMemoryLimit(rt, usage.malloc_size + extra);
        ret = JS_DefineHostLazyArray(ctx, obj, fn);
        if (ret < 0) JS_FreeValue(ctx, JS_GetException(ctx));
        JS_SetMemoryLimit(rt, (size_t)-1);
        JS_FreeValue(ctx, fn);JS_FreeValue(ctx, obj);JS_RunGC(rt);
    }
    check(ctx,
        "function readData(o){return o.x}function callData(o){return o.fn()}"
        "for(let n=0;n<500;n++){"
        "const a={x:1,y:2},b={x:3,y:4};"
        "for(let i=0;i<100;i++)ok(readData(a)===1&&readData(b)===3);"
        "a.x=7;ok(readData(a)===7);"
        "Object.defineProperty(a,'x',{get(){gc();return 9},configurable:true});ok(readData(a)===9);"
        "delete a.x;a.x=11;ok(readData(a)===11);Object.freeze(a);ok(readData(a)===11);"
        "const p={x:13},c=Object.create(p);for(let i=0;i<100;i++)ok(readData(c)===13);"
        "Object.setPrototypeOf(c,{x:17});ok(readData(c)===17);"
        "let calls=0;const proxy=new Proxy(b,{get(t,k,r){calls++;return Reflect.get(t,k,r)}});"
        "ok(readData(proxy)===3&&readData(proxy)===3&&calls===2);"
        "const v={n:19,fn(){return this.n}};for(let i=0;i<100;i++)ok(callData(v)===19);"
        "v.fn=function(){return this.n+1};ok(callData(v)===20);gc();}"
    );
    regexp_flags(ctx);
    bulk_objects(ctx);
    read_export(ctx);
    indexed_bytecode(ctx);
    allocation_accounting(ctx);
    checksum_compatibility(ctx);
    JS_FreeContext(ctx);JS_RunGC(rt);JS_FreeRuntime(rt);
    regexp_context_oom();
    puts("PASS: constant-size native containers, lazy slots, reentry, prototype detach, GC cycles, array shrink, bulk shapes, indexed bytecode, RegExp flags and OOM");
    return 0;
}
