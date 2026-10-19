(() => {
const {limit,native,nativeEncode,aead,fsHost,hashText,utf8Length,empty,check,op,encoding,encode,raw,data,wrap,Buffer,TextEncoder,TextDecoder}=globalThis.__stdCore;
    const globalEncoding = encoding;
    class Hash {
        #id;
        constructor(algorithm,key){this.#id=op(key===undefined?'hash_new':'hmac_new',empty,key===undefined?empty:data(key),String(algorithm));}
        update(value,encoding){if(!this.#id)throw new Error('digest already called');if(typeof value==='string'&&globalEncoding(encoding)==='utf8')hashText(this.#id,value.toWellFormed());else op('hash_update',data(value,encoding),empty,'',this.#id);return this;}
        digest(enc){if(!this.#id)throw new Error('digest already called');const id=this.#id;this.#id=0;const result=wrap(op('hash_finish',empty,empty,'',id));return enc===undefined?result:result.toString(enc);}
    }
    const digestName=v=>{const s=String(typeof v==='string'?v:v?.name).toUpperCase().replace(/-/g,'');const name=({'SHA1':'SHA-1','SHA256':'SHA-256','SHA384':'SHA-384','SHA512':'SHA-512'})[s];if(!name)throw new TypeError('unsupported digest algorithm');return name;};
    const algorithmName=v=>String(typeof v==='string'?v:v?.name).toUpperCase();
    const keyData=new WeakMap();
    const unsupported=()=>{throw new Error('NotSupportedError: API is outside the supported njs subset');};
    function importKey(format,input,algorithm,extractable,usages){
        if(format!=='raw')throw new Error('NotSupportedError: only raw secret key import is supported');
        const name=algorithmName(algorithm);if(name!=='HMAC'&&name!=='AES-GCM')unsupported();
        if(!Array.isArray(usages)||!usages.length||usages.some(u=>!(name==='HMAC'?['sign','verify']:['encrypt','decrypt']).includes(u)))throw new TypeError('invalid key usages');
        const value=new Uint8Array(raw(input));if(!value.length)throw new TypeError('empty key');
        if(name==='AES-GCM'&&![16,32].includes(value.length))throw new TypeError('AES-GCM supports 128/256-bit keys');
        if(algorithm.length!==undefined&&algorithm.length!==value.length*8)throw new TypeError('key length mismatch');
        const hash=name==='HMAC'?Object.freeze({name:digestName(algorithm.hash)}):undefined;
        const metadata=Object.freeze(hash?{name,hash,length:value.length*8}:{name,length:value.length*8});
        const key=Object.freeze({type:'secret',extractable:!!extractable,algorithm:metadata,usages:Object.freeze([...new Set(usages)])});keyData.set(key,value);return key;
    }
    function keyBytes(key,algorithm,usage){const bytes=keyData.get(key);if(!bytes||key.algorithm.name!==algorithmName(algorithm)||!key.usages.includes(usage))throw new TypeError('invalid key/algorithm/usage');return bytes;}
    const subtle=Object.freeze({
        async digest(algorithm,input){return op('digest',raw(input),empty,digestName(algorithm)).buffer;},
        async importKey(...args){return importKey(...args);},
        async exportKey(format,key){const value=keyData.get(key);if(format!=='raw'||!value||!key.extractable)throw new TypeError('key is not extractable as raw');return new Uint8Array(value).buffer;},
        async generateKey(algorithm,extractable,usages){
            const name=algorithmName(algorithm);let bits=algorithm.length;
            if(name==='HMAC'){const hash=digestName(algorithm.hash);bits??=hash==='SHA-384'||hash==='SHA-512'?1024:512;}else if(name!=='AES-GCM')unsupported();
            if(!Number.isSafeInteger(bits)||bits<8||bits%8)throw new TypeError('key length must be byte-aligned');
            return importKey('raw',op('random',empty,empty,'',check(bits/8)),algorithm,extractable,usages);
        },
        async sign(algorithm,key,input){if(algorithmName(algorithm)!=='HMAC')unsupported();return op('hmac',raw(input),keyBytes(key,algorithm,'sign'),key.algorithm.hash.name).buffer;},
        async verify(algorithm,key,signature,input){
            if(algorithmName(algorithm)!=='HMAC')unsupported();const expected=op('hmac',raw(input),keyBytes(key,algorithm,'verify'),key.algorithm.hash.name);signature=raw(signature);return expected.length===signature.length&&op('equal',expected,signature);
        },
        async encrypt(algorithm,key,input){if(algorithmName(algorithm)!=='AES-GCM')unsupported();if(algorithm.tagLength!==undefined&&algorithm.tagLength!==128)unsupported();return aead(true,keyBytes(key,algorithm,'encrypt'),raw(algorithm.iv),raw(algorithm.additionalData??empty),raw(input)).buffer;},
        async decrypt(algorithm,key,input){if(algorithmName(algorithm)!=='AES-GCM')unsupported();if(algorithm.tagLength!==undefined&&algorithm.tagLength!==128)unsupported();return aead(false,keyBytes(key,algorithm,'decrypt'),raw(algorithm.iv),raw(algorithm.additionalData??empty),raw(input)).buffer;},
        deriveBits:async()=>unsupported(),deriveKey:async()=>unsupported(),wrapKey:async()=>unsupported(),unwrapKey:async()=>unsupported()
    });
    const webcrypto=Object.freeze({subtle,
        getRandomValues(array){if(!ArrayBuffer.isView(array)||array instanceof DataView||array instanceof Float32Array||array instanceof Float64Array)throw new TypeError('expected integer TypedArray');const view=raw(array);if(view.length>65536)throw new RangeError('QuotaExceededError');view.set(op('random',empty,empty,'',view.length));return array;},
        randomUUID(){const b=op('random',empty,empty,'',16);b[6]=(b[6]&15)|64;b[8]=(b[8]&63)|128;const hex=wrap(b).toString('hex');return `${hex.slice(0,8)}-${hex.slice(8,12)}-${hex.slice(12,16)}-${hex.slice(16,20)}-${hex.slice(20)}`;}
    });
    const cryptoModule=Object.freeze({createHash:algorithm=>new Hash(algorithm),createHmac:(algorithm,key)=>new Hash(algorithm,key),
        randomBytes:size=>wrap(op('random',empty,empty,'',check(size))),
        randomFillSync(buffer,offset=0,size){const view=raw(buffer);check(offset);size??=view.length-offset;check(size);if(offset+size>view.length)throw new RangeError('offset outside buffer');view.set(op('random',empty,empty,'',size),offset);return buffer;},
        timingSafeEqual:(a,b)=>op('equal',raw(a),raw(b)),webcrypto});
globalThis.crypto=webcrypto;__stdModules.crypto=cryptoModule;
})();
