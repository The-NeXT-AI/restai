use super::*;
fn definition(source: &str, config: ScriptConfig) -> Definition {
    Definition {
        executor: super::super::executor::Executor::shared().unwrap(),
        capabilities: super::super::standard::Capabilities::open(&config, Path::new(".")).unwrap(),
        config: Arc::new(config),
        program: super::super::cache::Program::prepare("restai-user", Arc::from(source)),
        prepared: Arc::default(),
        hooks: [true, false, false, false, false, false, false, false],
        batch_events: false,
        batch_deltas: false,
        http: reqwest::Client::new(),
        instances: Arc::new(Semaphore::new(8)),
    }
}
async fn run(source: &str) -> Value {
    let def = definition(source, ScriptConfig::default());
    let mut session = def.session().await.unwrap();
    session
        .call("hooks", "on_request", &json!({}), &json!({}))
        .await
        .unwrap()
}
#[tokio::test]
async fn buffer_imports_views_numeric_io_encodings_and_simd_search() {
    let value=run(r#"
            import {Buffer as B} from 'buffer'; import {Buffer as N} from 'node:buffer';
            export const hooks={on_request(){
                const b=B.from('你好😀');const view=b.slice(0,3);view[0]=0x61;
                const num=B.alloc(12);num.writeUInt32LE(0x12345678);num.writeDoubleBE(1.5,4);
                const overlap=B.from('abcd');overlap.copy(overlap,1,0,3);
                const array=new Uint8Array([1,2,3,4]);const shared=B.from(array.buffer,1,2);shared[0]=9;
                const write=B.alloc(4);const count=write.write('😀x');
                return {same:B===N&&N===Buffer,base64:B.from('aGVsbG8=','base64').toString(),url:B.from([255,254]).toString('base64url'),
                    hex:B.from('ffffg0','hex').toString('hex'),utf16:B.from('你好','utf16le').toString('utf16le'),
                    integer:num.readUInt32LE(),double:num.readDoubleBE(4),overlap:overlap.toString(),shared:array[1],copy:B.from(array)[0],
                    index:B.from('hello world').indexOf('world'),empty:B.from('abc').indexOf('',8),includes:B.from('abc').includes(98),
                    fill:B.alloc(5,'ab').toString(),concat:B.concat([B.from('ab'),B.from('cd')],3).toString(),
                    zero:[...B.allocUnsafe(4)],count,write:write.toString(),encoding:B.isEncoding('utf-8')&&!B.isEncoding(undefined),bytes:B.byteLength('你好😀'),units:B.byteLength('你好😀','utf16le')};
            }};
        "#).await;
    assert_eq!(
        value,
        json!({"same":true,"base64":"hello","url":"__4","hex":"ffff","utf16":"你好","integer":305419896,"double":1.5,"overlap":"aabc","shared":9,"copy":1,"index":6,"empty":3,"includes":true,"fill":"ababa","concat":"abc","zero":[0,0,0,0],"count":4,"write":"😀","encoding":true,"bytes":10,"units":8})
    );
}
#[tokio::test]
async fn text_encoding_streaming_bom_fatal_and_partial_encode_into() {
    let value=run(r#"
            import {TextEncoder as E,TextDecoder as D} from 'util';
            export const hooks={on_request(){
                const dec=new D();const a=dec.decode(new Uint8Array([0xf0,0x9f]),{stream:true});
                const b=dec.decode(new Uint8Array([0x98,0x80]));const again=dec.decode(new Uint8Array([65]));
                const out=new Uint8Array(5),res=new E().encodeInto('A😀B',out);
                let fatal=false;try{new D('utf-8',{fatal:true}).decode(new Uint8Array([0xff]));}catch{fatal=true;}
                const bom=new Uint8Array([239,187,191,65]);
                return {a,b,again,res,text:new D().decode(out),fatal,bom:new D().decode(bom),ignore:new D('utf8',{ignoreBOM:true}).decode(bom),
                    cp1252:new D('windows-1252').decode(new Uint8Array([0x80])),utf16:new D('utf-16le').decode(new Uint8Array([0x2d,0x4e])),encoding:new D().encoding};
            }};
        "#).await;
    assert_eq!(
        value,
        json!({"a":"","b":"😀","again":"A","res":{"read":3,"written":5},"text":"A😀","fatal":true,"bom":"A","ignore":"\u{feff}A","cp1252":"€","utf16":"中","encoding":"utf-8"})
    );
}
#[tokio::test]
async fn crypto_streaming_hash_hmac_known_vectors_and_randomness() {
    let value=run(r#"
            import c from 'crypto';
            export const hooks={on_request(){
                const h=c.createHash('sha256').update('a').update(Buffer.from('bc'));const digest=h.digest('hex');
                let finalized=false;try{h.update('x');}catch{finalized=true;}
                const hmac=c.createHmac('sha256',Buffer.alloc(20,0x0b)).update('Hi There').digest('hex');
                const random=c.randomBytes(32);const target=Buffer.alloc(6);c.randomFillSync(target,1,4);
                let unequal=false;try{c.timingSafeEqual(Buffer.alloc(1),Buffer.alloc(2));}catch{unequal=true;}
                return {digest,hmac,finalized,random:random.length,notEqual:!c.timingSafeEqual(Buffer.alloc(2),Buffer.from([1,2])),equal:c.timingSafeEqual(Buffer.from('abc'),Buffer.from('abc')),unequal,edges:target[0]===0&&target[5]===0,uuid:crypto.randomUUID()};
            }};
        "#).await;
    assert_eq!(
        value["digest"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        value["hmac"],
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    for k in ["finalized", "notEqual", "equal", "unequal", "edges"] {
        assert_eq!(value[k], true, "{k}");
    }
    assert_eq!(value["random"], 32);
    let uuid = value["uuid"].as_str().unwrap();
    assert_eq!(uuid.len(), 36);
    assert_eq!(&uuid[14..15], "4");
    assert!("89ab".contains(&uuid[19..20]));
}
#[tokio::test]
async fn webcrypto_digest_hmac_aes_gcm_vectors_and_key_permissions() {
    let value=run(r#"
            import c from 'crypto';
            export const hooks={async on_request(){
                const s=crypto.subtle;const key=await s.importKey('raw',Buffer.alloc(16),{name:'AES-GCM'},false,['encrypt','decrypt']);
                const algorithm={name:'AES-GCM',iv:Buffer.alloc(12)};const ciphertext=await s.encrypt(algorithm,key,Buffer.alloc(16));
                const plaintext=await s.decrypt(algorithm,key,ciphertext);
                const hkey=await s.importKey('raw',Buffer.alloc(20,0x0b),{name:'HMAC',hash:'SHA-256'},true,['sign','verify']);
                const signature=await s.sign('HMAC',hkey,Buffer.from('Hi There'));
                let exportDenied=false;try{await s.exportKey('raw',key);}catch{exportDenied=true;}
                let wrongUsage=false;const signKey=await s.importKey('raw',Buffer.from('secret'),{name:'HMAC',hash:'SHA-256'},false,['sign']);try{await s.verify('HMAC',signKey,signature,Buffer.from('Hi There'));}catch{wrongUsage=true;}
                const tampered=new Uint8Array(ciphertext.slice(0));tampered[0]^=1;let tamper=false;try{await s.decrypt(algorithm,key,tampered);}catch{tamper=true;}
                const generated=await s.generateKey({name:'AES-GCM',length:256},true,['encrypt']);const random=new Uint32Array(2);const returned=crypto.getRandomValues(random)===random;
                let floatDenied=false;try{crypto.getRandomValues(new Float32Array(2));}catch{floatDenied=true;}
                return {same:c.webcrypto===crypto,cipher:Buffer.from(ciphertext).toString('hex'),plain:Buffer.from(plaintext).toString('hex'),
                    digest:Buffer.from(await s.digest('SHA-256',Buffer.from('abc'))).toString('hex'),signature:Buffer.from(signature).toString('hex'),
                    verify:await s.verify('HMAC',hkey,signature,Buffer.from('Hi There')),wrong:await s.verify('HMAC',hkey,signature,Buffer.from('bad')),exportDenied,wrongUsage,tamper,
                    generated:(await s.exportKey('raw',generated)).byteLength,returned,floatDenied};
            }};
        "#).await;
    assert_eq!(
        value["cipher"],
        "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf"
    );
    assert_eq!(value["plain"], "00000000000000000000000000000000");
    assert_eq!(
        value["digest"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        value["signature"],
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    for k in [
        "same",
        "verify",
        "exportDenied",
        "wrongUsage",
        "tamper",
        "returned",
        "floatDenied",
    ] {
        assert_eq!(value[k], true, "{k}");
    }
    assert_eq!(value["wrong"], false);
    assert_eq!(value["generated"], 32);
}
#[tokio::test]
async fn querystring_duplicates_prototype_keys_malformed_utf8_and_options() {
    let value=run(r#"
            import qs from 'querystring';
            export const hooks={on_request(){
                const parsed=qs.parse('a=1&a=2&__proto__=safe&space=hello+world&bad=%FF&broken=%QZ');
                return {parsed,proto:Object.getPrototypeOf(parsed)===null,encoded:qs.stringify({foo:'bar',a:['1','2'],nil:null,space:'你好 '}),limited:qs.parse('a=1&b=2&c=3','&','=',{maxKeys:2}),custom:qs.parse('a:1;b:2',';',':'),escaped:qs.escape('a b'),unescape:qs.unescape('%E4%BD%A0%FF'),aliases:qs.decode===qs.parse&&qs.encode===qs.stringify};
            }};
        "#).await;
    assert_eq!(
        value,
        json!({"parsed":{"a":["1","2"],"__proto__":"safe","space":"hello world","bad":"�","broken":"%QZ"},"proto":true,"encoded":"foo=bar&a=1&a=2&nil=&space=%E4%BD%A0%E5%A5%BD%20","limited":{"a":"1","b":"2"},"custom":{"a":"1","b":"2"},"escaped":"a%20b","unescape":"你�","aliases":true})
    );
}
#[tokio::test]
async fn zlib_roundtrip_and_truncation_crc_options_and_bomb_limits() {
    let value=run(r#"
            import z from 'zlib';
            export const hooks={on_request(){
                const text='hello 你好 '.repeat(200);const compressed=z.deflateSync(text);const raw=z.deflateRawSync(text);const gzip=z.gzipSync(text);
                const truncated=[];for(const mode of [[compressed,z.inflateSync],[raw,z.inflateRawSync],[gzip,z.gunzipSync]]){let rejects=true;for(let i=0;i<mode[0].length;i++){try{mode[1](mode[0].subarray(0,i));rejects=false;break;}catch{}}truncated.push(rejects);}
                let small=false;try{z.inflateSync(compressed,{maxOutputLength:2});}catch{small=true;}
                let options=false;try{z.deflateSync('x',{dictionary:Buffer.alloc(1)});}catch{options=true;}
                const corrupted=Buffer.from(compressed);corrupted[corrupted.length-1]^=1;let crc=false;try{z.inflateSync(corrupted);}catch{crc=true;}
                let trailing=false;try{z.inflateSync(Buffer.concat([compressed,Buffer.from('x')]));}catch{trailing=true;}
                let boundaries=true;
                for(const n of [0,1,63,64,65,127,128,129,4095,4096,8191,8192,8193,65536]){const input=Buffer.alloc(n,97);const compressed=z.deflateSync(input,{level:1});if(z.inflateSync(compressed,{maxOutputLength:n}).length!==n)boundaries=false;if(n>0){let rejected=false;try{z.inflateSync(compressed,{maxOutputLength:n-1});}catch{rejected=true;}if(!rejected)boundaries=false;}}
                return {boundaries,zlib:z.inflateSync(compressed).toString()===text,raw:z.inflateRawSync(raw).toString()===text,gzip:z.gunzipSync(gzip).toString()===text,truncated,small,options,crc,trailing};
            }};
        "#).await;
    assert_eq!(
        value,
        json!({"zlib":true,"raw":true,"gzip":true,"truncated":[true,true,true],"small":true,"options":true,"crc":true,"trailing":true,"boundaries":true})
    );
    use std::io::Read;
    let mut bomb = Vec::new();
    flate2::read::ZlibEncoder::new(
        &vec![b'a'; 1024 * 1024 + 1][..],
        flate2::Compression::best(),
    )
    .read_to_end(&mut bomb)
    .unwrap();
    let source = format!(
        "import z from 'zlib';export const hooks={{on_request(){{return z.inflateSync(Buffer.from('{}','base64'));}}}};",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bomb)
    );
    let mut session = definition(&source, ScriptConfig::default())
        .session()
        .await
        .unwrap();
    assert!(
        session
            .call::<_, Value>("hooks", "on_request", &json!({}), &json!({}))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn xml_readonly_njs_wrappers_namespaces_and_xxe_denial() {
    let value=run(r#"
            import xml from 'xml';
            export const hooks={on_request(){
                const d=xml.parse('<note><to b="bar" a="foo">Tove &amp; 中</to><from>Jani</from><n:to xmlns:n="urn:test" n:id="7">Other</n:to></note>');
                let xxe=false;try{xml.parse('<!DOCTYPE a [<!ENTITY x SYSTEM "file:///etc/passwd">]><a>&x;</a>');}catch{xxe=true;}
                let mutation=false;try{d.note.$text='changed';}catch{mutation=true;}
                let c14n=false;try{xml.exclusiveC14n(d);}catch{c14n=true;}
                let invalid=false;try{xml.parse('<a><b></a>');}catch{invalid=true;}
                return {name:d.$root.$name,to:d.note.to.$text,attr:d.note.to.$attr$b,attr2:d.note.to.$attrs.a,tags:d.note.$tags.length,from:d.note.$tags[1].$text,parent:d.note.to.$parent===d.note,ns:d.note.getChildNS('urn:test','to').getAttributeNS('urn:test','id'),text:d.note.$text,xxe,mutation,c14n,invalid};
            }};
        "#).await;
    assert_eq!(
        value,
        json!({"name":"note","to":"Tove & 中","attr":"bar","attr2":"foo","tags":3,"from":"Jani","parent":true,"ns":"7","text":"Tove & 中JaniOther","xxe":true,"mutation":true,"c14n":true,"invalid":true})
    );
}
#[tokio::test]
async fn process_does_not_expose_environment_shell_exit_or_arbitrary_imports() {
    let value=run(r#"
            import p from 'process';import fs from 'fs';
            export const hooks={async on_request(){
                let file=false;try{await fs.promises.readFile('/etc/passwd');}catch{file=true;}
                let dynamic=false;try{await import('os');}catch{dynamic=true;}
                let sync=false;try{fs.readFileSync('/etc/passwd');}catch{sync=true;}
                return {same:p===process,env:Object.keys(p.env),frozen:Object.isFrozen(p.env),exit:typeof p.exit,exec:typeof p.exec,pid:p.pid>0,platform:p.platform,arch:p.arch,file,dynamic,sync};
            }};
        "#).await;
    assert_eq!(value["same"], true);
    assert_eq!(value["env"], json!([]));
    assert_eq!(value["frozen"], true);
    assert_eq!(value["exit"], "undefined");
    assert_eq!(value["exec"], "undefined");
    assert_eq!(value["pid"], true);
    for k in ["file", "dynamic", "sync"] {
        assert_eq!(value[k], true);
    }
    for name in [
        "os",
        "std",
        "/tmp/not-allowed.js",
        "../not-allowed.js",
        "https://example.com/x.js",
    ] {
        let source =
            format!("import x from '{name}';export const hooks={{on_request(v){{return v;}}}};");
        assert!(
            definition(&source, ScriptConfig::default())
                .session()
                .await
                .is_err(),
            "{name}"
        );
    }
}
static FILE_ID: AtomicUsize = AtomicUsize::new(0);
struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "restai-stdlib-{}-{}",
            std::process::id(),
            FILE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn fs_exact_preopened_grants_async_read_write_stat_and_operation_quota() {
    let f = Fixture::new();
    let read = f.file("read");
    let write = f.file("write");
    let denied = f.file("denied");
    std::fs::write(&read, "hello").unwrap();
    std::fs::write(&write, "").unwrap();
    std::fs::write(&denied, "secret").unwrap();
    let mut config = ScriptConfig::default();
    config.filesystem.read_files = vec![read.clone(), write.clone()];
    config.filesystem.write_files = vec![write.clone()];
    config.filesystem.max_operations = 12;
    let source = format!(
        r#"import fs from 'fs';export const hooks={{async on_request(){{
            const read={read:?},write={write:?};const a=await fs.promises.readFile(read,'utf8');await fs.promises.writeFile(write,Buffer.from('hi'));await fs.promises.appendFile(write,'!');const b=await fs.promises.readFile(write);const stat=await fs.promises.stat(write);
            let denied=false;try{{await fs.promises.readFile({denied:?});}}catch{{denied=true;}}
            let readOnly=false;try{{await fs.promises.writeFile(read,'oops');}}catch{{readOnly=true;}}
            const callback=await new Promise((resolve,reject)=>fs.readFile(read,'utf8',(error,text)=>error?reject(error):resolve(text)));
            let quota=false;for(let i=0;i<13;i++){{try{{await fs.promises.stat(write);}}catch{{quota=true;break;}}}}
            return {{a,b:b.toString(),size:stat.size,file:stat.isFile(),dir:stat.isDirectory(),denied,readOnly,callback,quota}};
        }}}};"#
    );
    let def = definition(&source, config);
    let mut session = def.session().await.unwrap();
    let result: Value = session
        .call("hooks", "on_request", &json!({}), &json!({}))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"a":"hello","b":"hi!","size":3,"file":true,"dir":false,"denied":true,"readOnly":true,"callback":"hello","quota":true})
    );
    assert_eq!(std::fs::read_to_string(&read).unwrap(), "hello");
}
#[tokio::test]
async fn fs_denies_initialization_path_aliases_and_oversized_files() {
    let f = Fixture::new();
    let path = f.file("allowed");
    std::fs::write(&path, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let mut config = ScriptConfig::default();
    config.filesystem.read_files = vec![path.clone()];
    let init = format!(
        "import fs from 'fs';await fs.promises.readFile({path:?});export const hooks={{on_request(v){{return v;}}}};"
    );
    assert!(definition(&init, config.clone()).session().await.is_err());
    let source = format!(
        r#"import fs from 'fs';export const hooks={{async on_request(){{let large=false;try{{await fs.promises.readFile({path:?});}}catch{{large=true;}}let alias=false;try{{await fs.promises.readFile({alias:?});}}catch{{alias=true;}}return {{large,alias}};}}}};"#,
        alias = f.file("./allowed")
    );
    let mut session = definition(&source, config).session().await.unwrap();
    let value: Value = session
        .call("hooks", "on_request", &json!({}), &json!({}))
        .await
        .unwrap();
    assert_eq!(value, json!({"large":true,"alias":true}));
}
#[cfg(unix)]
#[tokio::test]
async fn fs_preopened_inode_cannot_be_redirected_by_later_symlink_swap() {
    let f = Fixture::new();
    let read = f.file("allowed");
    let secret = f.file("secret");
    std::fs::write(&read, "public").unwrap();
    std::fs::write(&secret, "secret").unwrap();
    let mut config = ScriptConfig::default();
    config.filesystem.read_files = vec![read.clone()];
    let def = definition(
        &format!(
            "import fs from 'fs';export const hooks={{async on_request(){{return await fs.promises.readFile({read:?},'utf8');}}}};"
        ),
        config,
    );
    std::fs::rename(&read, f.file("old")).unwrap();
    std::os::unix::fs::symlink(&secret, &read).unwrap();
    let mut session = def.session().await.unwrap();
    let value: Value = session
        .call("hooks", "on_request", &json!({}), &json!({}))
        .await
        .unwrap();
    assert_eq!(value, "public");
}
#[tokio::test]
async fn standard_library_rejects_excessive_sizes_and_contexts() {
    let value=run(r#"import c from 'crypto';import xml from 'xml';export const hooks={on_request(){
            let allocate=false;try{Buffer.alloc(1024*1024+1);}catch{allocate=true;}
            let encode=false;try{Buffer.from('a'.repeat(1024*1024+1));}catch{encode=true;}
            let random=false;try{crypto.getRandomValues(new Uint8Array(65537));}catch{random=true;}
            let hashes=false;const all=[];try{for(let i=0;i<65;i++)all.push(c.createHash('sha256'));}catch{hashes=true;}
            all[0].digest();const recovered=c.createHash('sha256').update('abc').digest('hex').length===64;
            let depth=false;try{xml.parse('<a>'.repeat(18)+'x'+'</a>'.repeat(18));}catch{depth=true;}
            return {allocate,encode,random,hashes,recovered,depth};
        }};"#).await;
    assert_eq!(
        value,
        json!({"allocate":true,"encode":true,"random":true,"hashes":true,"recovered":true,"depth":true})
    );
}

#[tokio::test]
async fn native_buffers_remain_accounted_in_vm_heap_budget() {
    let source = r#"import c from 'crypto';export const hooks={on_request(){const retained=[];for(let i=0;i<1000;i++)retained.push(c.randomBytes(65536));return retained.length;}};"#;
    let def = definition(source, ScriptConfig::default());
    let mut session = def.session().await.unwrap();
    assert!(
        session
            .call::<_, Value>("hooks", "on_request", &json!({}), &json!({}))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn encoding_preserves_surrogates_and_streamed_decoder_errors_recover() {
    let value=run(r#"export const hooks={on_request(){
        const d=new TextDecoder('utf-8',{fatal:true});let failed=false;try{d.decode(new Uint8Array([0xe4]),{stream:true});d.decode();}catch{failed=true;}
        const splitBom=new TextDecoder();const prefix=splitBom.decode(new Uint8Array([0xef]),{stream:true});const suffix=splitBom.decode(new Uint8Array([0xbb,0xbf,65]));
        return {utf16:Buffer.from('\ud800','utf16le').toString('hex'),latin:Buffer.from('\ud800','latin1').toString('hex'),utf8:Buffer.from('\ud800').toString('hex'),failed,recovered:d.decode(new Uint8Array([65])),prefix,suffix,clamp:Buffer.from('abc').toString('utf8',-1),partial:new TextEncoder().encodeInto('😀',new Uint8Array(3))};
    }};"#).await;
    assert_eq!(
        value,
        json!({"utf16":"00d8","latin":"00","utf8":"efbfbd","failed":true,"recovered":"A","prefix":"","suffix":"A","clamp":"abc","partial":{"read":0,"written":0}})
    );
}
#[tokio::test]
async fn process_environment_uses_explicit_install_time_snapshot() {
    let name = if cfg!(windows) { "PATH" } else { "HOME" };
    let config = ScriptConfig {
        allow_env: vec![name.into()],
        ..Default::default()
    };
    let def = definition(
        "export const hooks={on_request(){return {env:process.env,prototype:Object.getPrototypeOf(process.env)===null};}};",
        config,
    );
    let mut session = def.session().await.unwrap();
    let value: Value = session
        .call("hooks", "on_request", &json!({}), &json!({}))
        .await
        .unwrap();
    let expected = std::env::var(name)
        .ok()
        .map(|v| json!({name:v}))
        .unwrap_or(json!({}));
    assert_eq!(value["env"], expected);
    assert_eq!(value["prototype"], true);
}
#[test]
fn filesystem_environment_config_validation_and_grant_types() {
    let f = Fixture::new();
    let mut config = ScriptConfig {
        name: "std".into(),
        path: "script.js".into(),
        filter: true,
        ..Default::default()
    };
    config.validate().unwrap();
    config.filesystem.max_operations = 0;
    assert!(config.validate().is_err());
    config.filesystem.max_operations = 64;
    config.allow_env = vec!["a=b".into()];
    assert!(config.validate().is_err());
    config.allow_env.clear();
    config.filesystem.read_files = vec![f.0.to_string_lossy().into_owned()];
    assert!(super::super::standard::Capabilities::open(&config, Path::new(".")).is_err());
    config.filesystem.read_files = vec![f.file("absent")];
    assert!(super::super::standard::Capabilities::open(&config, Path::new(".")).is_err());
}

#[tokio::test]
async fn host_json_pointer_selection_raw_replacement_and_limits() {
    let value=run(r#"
        import j from 'restai:json';
        export const hooks={on_request(){
            const wire=' { "a/b": { "~x": [1,{"text":"你好"}] }, "unused":9007199254740993, "opaque" : [ 1, 2 ] } ';
            const pointer='/a~1b/~0x/1/text';
            const changed=j.replace(wire,pointer,'new');
            let unsafe=false;try{j.get(wire,'/unused');}catch{unsafe=true;}
            let duplicate=false;try{j.get('{"a":1,"\\u0061":2}','/a');}catch{duplicate=true;}
            let invalid=false;try{j.get('{"a":1,"b":[}', '/a');}catch{invalid=true;}
            let missing=false;try{j.replace(wire,'/absent',1);}catch{missing=true;}
            return {get:j.get(wire,pointer),raw:j.raw(wire,'/opaque'),integer:j.raw(wire,'/unused'),pick:j.pick(wire,[pointer,'/opaque']),
                unknown:j.get(wire,'/absent')===undefined,roundtrip:j.parse(j.stringify({x:'你好',items:[1,true,null]})),
                preserve:changed.includes('"opaque" : [ 1, 2 ]')&&changed.includes('9007199254740993'),replaced:j.get(changed,pointer),unsafe,duplicate,invalid,missing};
        }};
    "#).await;
    assert_eq!(value["get"], "你好");
    assert_eq!(value["raw"], "[ 1, 2 ]");
    assert_eq!(value["integer"], "9007199254740993");
    assert_eq!(value["pick"]["/opaque"], json!([1, 2]));
    for k in [
        "unknown",
        "preserve",
        "unsafe",
        "duplicate",
        "invalid",
        "missing",
    ] {
        assert_eq!(value[k], true, "{k}");
    }
    assert_eq!(value["replaced"], "new");
    assert_eq!(
        value["roundtrip"],
        json!({"x":"你好","items":[1,true,null]})
    );
}
#[tokio::test]
#[cfg(all(feature = "protocol-openai", feature = "protocol-anthropic"))]
async fn host_protocol_json_request_response_and_native_stateful_stream() {
    let value=run(r#"
        import p from 'restai:protocol';
        export const hooks={on_request(){
            const request=p.convertRequest('openai','anthropic',{model:'m',messages:[{role:'user',content:'hi'}],max_tokens:32,n:2,vendor_hint:'omit'});
            const chat=p.convertRequest('openai-responses','openai',JSON.stringify({model:'m',input:'hi',reasoning:{summary:'detailed',effort:'high'}}));
            if ('vendor_hint' in request || 'n' in request || chat.reasoning_effort !== 'high') throw new Error('unexpected request conversion');
            const completion=p.decodeResponse('anthropic','{"id":"m1","model":"m","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":1}}');
            const response=p.encodeResponse('openai',completion);
            const codec=p.createTranscoder('anthropic','openai',{model:'client',include_usage:true});
            const events=[];for(const wire of [
                {type:'message_start',message:{id:'m1',model:'m',usage:{input_tokens:2}}},
                {type:'content_block_start',index:0,content_block:{type:'text',text:''}},
                {type:'content_block_delta',index:0,delta:{type:'text_delta',text:'hello'}},
                {type:'content_block_stop',index:0},
                {type:'message_delta',delta:{stop_reason:'end_turn'},usage:{output_tokens:1}},
                {type:'message_stop'}
            ]) events.push(...codec.push({event:wire.type,data:JSON.stringify(wire)}));
            const complete=codec.complete;events.push(...codec.finish());
            let closed=false;try{codec.push({data:'{}'});}catch{closed=true;}
            const encoder=p.createEncoder('openai',{model:'m'});const encoded=encoder.encode([{type:'start',value:{id:'x',model:'m',usage:{input:0,output:0}}},{type:'text',value:'batch'},{type:'finish',value:'stop'},{type:'end'}]);encoder.close();
            let unsupported=false;try{p.decodeRequest('custom',{});}catch{unsupported=true;}
            return {model:request.model,max:request.max_tokens,text:response.choices[0].message.content,complete,closed,done:events.some(e=>e.data==='[DONE]'),stream:events.some(e=>e.data.includes('hello')),batch:encoded.some(e=>e.data.includes('batch')),unsupported};
        }};
    "#).await;
    assert_eq!(value["model"], "m");
    assert_eq!(value["max"], 32);
    assert_eq!(value["text"], "hello");
    for k in [
        "complete",
        "closed",
        "done",
        "stream",
        "batch",
        "unsupported",
    ] {
        assert_eq!(value[k], true, "{k}");
    }
}
#[tokio::test]
async fn state_mutation_budget_nested_arrays_aliases_and_failed_writes_are_atomic() {
    let value=run(r#"export const hooks={on_request(_,state){
        const original={nested:{n:1},list:[1,2,3]};state.value=original;original.nested.n=99;
        state.value.nested.n=2;state.value.list.push('hi');state.value.list.pop();state.value.list.length=1;
        state.extra='hello';delete state.extra;Object.defineProperty(state,'defined',{value:3});
        let big=false;try{state.tooBig='x'.repeat(1024*1024);}catch{big=true;}
        let cycle=false;const x={};x.x=x;try{state.cycle=x;}catch{cycle=true;}
        let unsafe=false;try{state.number=9007199254740992;}catch{unsafe=true;}
        let access=false;try{Object.defineProperty(state,'getter',{get(){return 1;}});}catch{access=true;}
        let sparse=false;try{state.value.list[100000]=1;}catch{sparse=true;}
        const detached=state.value.nested;delete state.value.nested;detached.n=50;
        return {n:state.value.list[0],length:state.value.list.length,defined:state.defined,deleted:state.extra===undefined,nested:state.value.nested===undefined,big,cycle,unsafe,access,sparse};
    }};"#).await;
    assert_eq!(value["n"], 1);
    assert_eq!(value["length"], 1);
    assert_eq!(value["defined"], 3);
    for k in [
        "deleted", "nested", "big", "cycle", "unsafe", "access", "sparse",
    ] {
        assert_eq!(value[k], true, "{k}");
    }
}
#[tokio::test]
async fn state_budget_accounts_nested_changes_overwrites_and_reentrant_getters() {
    let source = r#"export const hooks={on_request(_,s){
        s.child={};s.child.value='x'.repeat(700);let nested=false;try{s.other='x'.repeat(400);}catch{nested=true;}
        delete s.child.value;s.other='x'.repeat(400);s.other='x';
        const v={get x(){s.reentrant='a'.repeat(200);return 'b'.repeat(200);}};s.reentrant=v;
        let charged=false;try{s.after='z'.repeat(900);}catch{charged=true;}
        return {nested,charged,ok:s.reentrant.x.length===200};
    }};"#;
    let mut config = ScriptConfig {
        max_value_bytes: 1024,
        ..Default::default()
    };
    config.network.max_request_bytes = 1024;
    config.network.max_response_bytes = 1024;
    let mut session = definition(source, config).session().await.unwrap();
    let value: Value = session
        .call("hooks", "on_request", &json!({}), &json!({}))
        .await
        .unwrap();
    assert_eq!(value, json!({"nested":true,"charged":true,"ok":true}));
}
#[tokio::test]
async fn trusted_bytecode_cache_preserves_module_and_closure_isolation() {
    let def = definition(
        "let count=0;export const hooks={on_request(_,state){state.count=(state.count??0)+1;return {count:++count,state:state.count};}};",
        ScriptConfig::default(),
    );
    for _ in 0..3 {
        let mut s = def.session().await.unwrap();
        let a: Value = s
            .call("hooks", "on_request", &json!({}), &json!({}))
            .await
            .unwrap();
        let b: Value = s
            .call("hooks", "on_request", &json!({}), &json!({}))
            .await
            .unwrap();
        assert_eq!(a, json!({"count":1,"state":1}));
        assert_eq!(b, json!({"count":2,"state":2}));
    }
}
#[tokio::test]
async fn isolated_js_cpu_does_not_starve_network_runtime_timer() {
    let def = definition(
        "export const hooks={on_request(){const end=Date.now()+100;while(Date.now()<end){};return {};}};",
        ScriptConfig {
            max_interrupts: 100000,
            ..Default::default()
        },
    );
    let mut session = def.session().await.unwrap();
    let start = std::time::Instant::now();
    let timer = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        start.elapsed()
    };
    let input = json!({});
    let context = json!({});
    let (result, delay) = tokio::join!(
        session.call::<_, Value>("hooks", "on_request", &input, &context),
        timer
    );
    result.unwrap();
    assert!(
        delay < Duration::from_millis(75),
        "reactor timer delayed: {delay:?}"
    );
}
#[tokio::test]
#[cfg(feature = "protocol-openai")]
async fn host_codec_reentrant_getter_is_rejected_without_deadlocking() {
    let value=run(r#"import p from 'restai:protocol';export const hooks={on_request(){const c=p.createDecoder('openai');let caught=false;try{c.push({get data(){c.close();return '{}';}});}catch{caught=true;}return {caught};}};"#).await;
    assert_eq!(value, json!({"caught":true}));
}
#[tokio::test]
async fn lazy_standard_library_initializes_only_requested_modules() {
    let value=run(r#"export const hooks={on_request(){const before=Object.keys(__stdModules);const b=Buffer.from('hi');const core=Object.keys(__stdModules);crypto.randomUUID();return {before,core,after:Object.keys(__stdModules),text:b.toString()};}};"#).await;
    assert_eq!(value["before"], json!([]));
    assert_eq!(value["core"], json!(["buffer", "util"]));
    assert_eq!(value["after"], json!(["buffer", "util", "crypto"]));
}

#[tokio::test]
async fn state_append_counts_only_chunks_and_enforces_exact_total_budget() {
    let value=run(r#"import {append} from 'restai:state';export const hooks={on_request(_,state){for(let i=0;i<500;i++)append(state,'text','hello 世界');state.nested={};append(state.nested,'x','a');append(state.nested,'x','b');const length=state.text.length;delete state.text;let limit=false;try{append(state,'large','x'.repeat(1024*1024));}catch{limit=true;}return {length,text:state.nested.x,limit};}};"#).await;
    assert_eq!(value["length"], 4000);
    assert_eq!(value["text"], "ab");
    assert_eq!(value["limit"], true);
}

#[tokio::test]
async fn direct_bridge_preserves_json_omissions_to_json_and_array_snapshot_length() {
    let value=run(r#"import json from 'restai:json';export const hooks={on_request(_,state){
        const value={a:undefined,b(){},c:Symbol('c'),buffer:Buffer.from('hi'),date:new Date('2026-01-01T00:00:00Z'),custom:{toJSON(key){return key;}},array:[undefined,()=>{},Symbol()]};
        const encoded=json.stringify(value);const replaced=json.replace('{"v":1}','/v',value);
        const growing=[1];Object.defineProperty(growing,'0',{get(){growing.push(2);return 1;},enumerable:true});
        state.array=[1];let rejected=false;try{delete state.array.length;}catch{rejected=true;}
        return {value,encoded:json.parse(encoded),replaced:json.get(replaced,'/v'),growing,rejected};
    }};"#).await;
    let expected = json!({"buffer":{"type":"Buffer","data":[104,105]},"date":"2026-01-01T00:00:00.000Z","custom":"custom","array":[null,null,null]});
    assert_eq!(value["value"], expected);
    assert_eq!(value["encoded"], expected);
    assert_eq!(value["replaced"], expected);
    assert_eq!(value["growing"], json!([1]));
    assert_eq!(value["rejected"], true);
}

#[tokio::test]
#[cfg(feature = "protocol-openai")]
async fn raw_protocol_metadata_sdk_and_buffer_entry_points_agree() {
    let adapter = JsAdapter {
        name: "private".into(),
        def: Arc::new(definition(
            "import p from 'restai:protocol'; export const protocol={decode_request(raw){if(typeof raw!=='string')throw Error('expected raw JSON');return p.decodeRequest('openai',raw);}};",
            ScriptConfig {
                raw_protocol: true,
                ..Default::default()
            },
        )),
    };
    let input = json!({"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true});
    let meta = adapter.request_metadata_async(&input, "/").await.unwrap();
    let request = adapter.decode_request_async(input.clone()).await.unwrap();
    let (buffer_meta, buffer_request) = adapter
        .decode_request_buffer_async(&mut crate::json::to_vec(&input).unwrap(), "/")
        .await
        .unwrap();
    assert_eq!(meta.model, request.model);
    assert_eq!(meta.model, buffer_meta.model);
    assert_eq!(request.model, buffer_request.model);
    assert!(meta.stream && buffer_meta.stream);
}

#[tokio::test]
async fn direct_host_stringify_enforces_depth_size_and_reentrant_result_state_budget() {
    let value=run(r#"import json from 'restai:json';export const hooks={on_request(){
        let size=false;try{json.stringify({large:'x'.repeat(1024*1024)});}catch{size=true;}
        let depth=false;const cycle={};cycle.self=cycle;try{json.stringify(cycle);}catch{depth=true;}
        let precision=false;try{json.stringify(9007199254740992);}catch{precision=true;}
        return {size,depth,precision};
    }};"#).await;
    assert_eq!(value, json!({"size":true,"depth":true,"precision":true}));
    let mut session=definition("export const hooks={on_request(_,state){return {toJSON(){state.large='x'.repeat(700000);return {large:'x'.repeat(700000)};}};}};",ScriptConfig::default()).session().await.unwrap();
    assert!(
        session
            .call::<_, Value>("hooks", "on_request", &json!({}), &json!({}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn host_protocol_modules_follow_compile_time_availability() {
    let value = run(r#"
        import p from 'restai:protocol';
        export const hooks={on_request(){
            const result={};
            for (const name of ['openai','anthropic','gemini']) {
                try {
                    const decoder=p.createDecoder(name);decoder.close();
                    const encoder=p.createEncoder(name,{model:'test'});encoder.close();
                    result[name]=true;
                } catch (e) { result[name]=false; }
            }
            return result;
        }};
    "#)
    .await;
    for protocol in [
        crate::protocol::WireProtocol::Openai,
        crate::protocol::WireProtocol::Anthropic,
        crate::protocol::WireProtocol::Gemini,
    ] {
        assert_eq!(value[protocol.name()], protocol.is_enabled());
    }
}

#[tokio::test]
async fn synchronous_native_text_preserves_nul_surrogates_coercion_and_buffer_overrides() {
    let value = run(r#"
        import {Buffer as B} from 'node:buffer';
        import {createHash,createHmac} from 'node:crypto';
        export const hooks={on_request(){
            const s='A\0世界😀\ud800';
            const buf=B.from(s);
            const hash=createHash('sha256').update(s).digest('hex');
            const hashBytes=createHash('sha256').update(B.from(s)).digest('hex');
            const key='x\0密钥';
            const hmac=createHmac('sha256',key).update(s).digest('hex');
            const hmacBytes=createHmac('sha256',B.from(key)).update(B.from(s)).digest('hex');
            let coerced=0;
            const algorithm={toString(){coerced++;return 'sha256'}};
            const h=createHash(algorithm).update('abc');
            const previous=B.prototype.toString;
            B.prototype.toString=function(enc){return 'override:'+enc};
            const override=h.digest('hex');
            B.prototype.toString=previous;
            let bad=false;try{B.from('x','bad-encoding')}catch{bad=true}
            return {text:buf.toString(),nul:buf[1],hashSame:hash===hashBytes,hmacSame:hmac===hmacBytes,coerced,override,bad,
                base64:B.from('YWJj','base64').toString(),empty:B.alloc(0).toString('hex')};
        }};
    "#).await;
    assert_eq!(
        value,
        json!({"text":"A\0世界😀�","nul":0,"hashSame":true,"hmacSame":true,"coerced":1,"override":"override:hex","bad":true,"base64":"abc","empty":""})
    );
}
