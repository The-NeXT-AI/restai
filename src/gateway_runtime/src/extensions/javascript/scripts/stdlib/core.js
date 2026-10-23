// Embedded njs-compatible subset. No eval/require/path/native module loader.
(() => {
    'use strict';
    const limit = __stdLimit, native = __stdNative, nativeEncode = __stdEncode, aead = __stdAead, fsHost = __stdFs, hashText = __stdHashText, utf8Length = __stdUtf8Length;
    const empty = new Uint8Array(0);
    const nativeDecode = __stdDecode, hashNew = __stdHashNew, hashFinish = __stdHashFinish;
    const encodingNames = {utf8:'utf8',utf16le:'utf16le',ucs2:'utf16le',binary:'latin1',latin1:'latin1',ascii:'ascii',hex:'hex',base64:'base64',base64url:'base64url'};
    const check = n => { if (!Number.isSafeInteger(n) || n < 0 || n > limit) throw new RangeError('byte budget exceeded'); return n; };
    const op = (name, a = empty, b = empty, arg = '', id = 0, flag = false) => native(name, a, b, arg, id, flag);
    const encoding = e => {
        e = String(e ?? 'utf8').toLowerCase().replace(/[-_]/g, '');
        const name = encodingNames[e];
        if (!name) throw new TypeError('unsupported encoding'); return name;
    };
    // Preserve UTF-16 code units (including lone surrogates) for Node encodings.
    const encode = (s, enc) => {
        if (enc !== 'utf16le' && enc !== 'latin1' && enc !== 'ascii') return nativeEncode(enc === 'utf8' ? s.toWellFormed() : s, enc);
        const width = enc === 'utf16le' ? 2 : 1;
        const out = new Uint8Array(check(s.length * width));
        for (let i=0; i<s.length; i++) { const c=s.charCodeAt(i); out[i*width]=c&255; if(width===2)out[i*width+1]=c>>8; }
        return out;
    };
    const raw = v => {
        if (v instanceof ArrayBuffer) { check(v.byteLength); return new Uint8Array(v); }
        if (ArrayBuffer.isView(v)) { check(v.byteLength); return new Uint8Array(v.buffer, v.byteOffset, v.byteLength); }
        throw new TypeError('expected BufferSource');
    };
    const data = (v, e) => typeof v === 'string' ? encode(v, encoding(e)) : raw(v);
    const wrap = b => { Object.setPrototypeOf(b, Buffer.prototype); return b; };
    class Buffer extends Uint8Array {
        constructor(value, offset, length) {
            if (typeof value === 'number') super(check(value));
            else if (value instanceof ArrayBuffer) {
                check(length ?? value.byteLength - (offset ?? 0)); super(value, offset, length);
            } else { check(value?.length ?? 0); super(value); }
        }
        static get [Symbol.species]() { return Uint8Array; }
        static from(value, encOrOffset, length) {
            if (typeof value === 'string') return wrap(encode(value, encoding(encOrOffset)));
            if (value instanceof ArrayBuffer) return new Buffer(value, encOrOffset, length);
            if (value?.type === 'Buffer' && Array.isArray(value.data)) value = value.data;
            if (typeof value === 'number' || value == null) throw new TypeError('invalid Buffer input');
            if (!Array.isArray(value) && !ArrayBuffer.isView(value)) throw new TypeError('invalid Buffer input');
            return new Buffer(value);
        }
        static alloc(size, fill = 0, enc) { return new Buffer(size).fill(fill, 0, size, enc); }
        // Security: intentionally zero-initialized, never exposes allocator contents.
        static allocUnsafe(size) { return new Buffer(size); }
        static allocUnsafeSlow(size) { return new Buffer(size); }
        static isBuffer(b) { return b instanceof Buffer; }
        static isEncoding(e) { if(typeof e!=='string'||!e)return false; try { encoding(e); return true; } catch { return false; } }
        static byteLength(v, e) { if(typeof v!=='string')return raw(v).length;e=encoding(e);if(e==='utf8')return utf8Length(v.toWellFormed());if(e==='utf16le')return check(v.length*2);if(e==='latin1'||e==='ascii')return check(v.length);return encode(v,e).length; }
        static concat(list, totalLength) {
            if (!Array.isArray(list)) throw new TypeError('expected Buffer array');
            let total = 0;
            for (const b of list) { if (!(b instanceof Uint8Array)) throw new TypeError('expected Uint8Array'); total = check(total + b.length); }
            const out = new Buffer(check(totalLength ?? total)); let offset = 0;
            for (const b of list) { const n = Math.min(b.length, out.length - offset); out.set(b.subarray(0,n), offset); offset += n; if (offset === out.length) break; }
            return out;
        }
        static compare(a,b) {return op('compare',raw(a),raw(b));}
        toString(enc = 'utf8', start = 0, end = this.length) { start=Math.min(this.length,Math.max(0,Math.trunc(Number(start)||0)));end=Math.min(this.length,Math.max(0,Math.trunc(Number(end)||0)));const input=this.subarray(start,Math.max(start,end));enc=encoding(enc);
            if(enc==='utf16le'){const parts=[];for(let i=0;i+1<input.length;i+=2048){const codes=[];for(let j=i;j+1<Math.min(i+2048,input.length);j+=2)codes.push(input[j]|input[j+1]<<8);parts.push(String.fromCharCode(...codes));}return parts.join('');}
            return nativeDecode(input,enc); }
        toJSON() { return {type:'Buffer', data:Array.from(this)}; }
        subarray(start, end) { return wrap(super.subarray(start,end)); }
        slice(start, end) { return this.subarray(start,end); }
        equals(other) { return Buffer.compare(this,other) === 0; }
        compare(other) { return Buffer.compare(this,other); }
        copy(target, targetStart = 0, sourceStart = 0, sourceEnd = this.length) {
            if (!(target instanceof Uint8Array)) throw new TypeError('expected Uint8Array');
            check(targetStart);check(sourceStart);check(sourceEnd);
            if (targetStart > target.length || sourceStart > this.length) throw new RangeError('offset outside buffer');
            const n=Math.min(Math.max(0,Math.min(sourceEnd,this.length)-sourceStart),target.length-targetStart);
            target.set(this.subarray(sourceStart,sourceStart+n),targetStart);return n;
        }
        fill(value, start = 0, end = this.length, enc) {
            if (typeof start === 'string') {enc=start;start=0;end=this.length;}
            check(start);check(end);if(start>this.length || end>this.length)throw new RangeError('offset outside buffer');
            if (typeof value === 'number') { super.fill(value,start,end);return this; }
            const pattern=data(value,enc);if(!pattern.length && end>start)throw new TypeError('empty fill pattern');
            if(end<=start)return this;
            const seed=new Uint8Array(pattern.subarray(0,Math.min(pattern.length,end-start)));
            this.set(seed,start);let written=seed.length;while(written<end-start){const n=Math.min(written,end-start-written);this.set(this.subarray(start,start+n),start+written);written+=n;}return this;
        }
        write(text, offset = 0, length = this.length - offset, enc = 'utf8') {
            if(typeof offset==='string'){enc=offset;offset=0;length=this.length;}
            if(typeof length==='string'){enc=length;length=this.length-offset;}
            check(offset);check(length);if(offset>this.length)throw new RangeError('offset outside buffer');
            length=Math.min(length,this.length-offset);
            if(encoding(enc)==='utf8')return new TextEncoder().encodeInto(String(text),this.subarray(offset,offset+length)).written;
            const b=data(String(text),enc);const n=encoding(enc)==='utf16le'?Math.min(length,b.length)&~1:Math.min(length,b.length);this.set(b.subarray(0,n),offset);return n;
        }
        indexOf(value, offset = 0, enc) {
            if(typeof offset==='string'){enc=offset;offset=0;}
            offset=Math.trunc(Number(offset)||0);offset=offset<0?Math.max(0,this.length+offset):Math.min(offset,this.length);
            const needle=typeof value==='number'?new Uint8Array([value]):data(value,enc);
            return op('search',this,needle,'',offset);
        }
        includes(value, offset, enc) { return this.indexOf(value,offset,enc)!==-1; }
    }
    for(const [name,bits,signed] of [['UInt8',8,false],['Int8',8,true],['UInt16',16,false],['Int16',16,true],['UInt32',32,false],['Int32',32,true],['Float',32,null],['Double',64,null]]) {
        for(const endian of bits===8?['']:['LE','BE']) {
            const method=signed===null?(name==='Float'?'Float32':'Float64'):(signed?'Int':'Uint')+bits;
            Object.defineProperty(Buffer.prototype,'read'+name+endian,{value:function(offset=0){check(offset);return new DataView(this.buffer,this.byteOffset,this.length)['get'+method](offset,endian==='LE');}});
            Object.defineProperty(Buffer.prototype,'write'+name+endian,{value:function(value,offset=0){check(offset);if(signed!==null && (!Number.isInteger(value)||value<(signed?-(2**(bits-1)):0)||value>(signed?2**(bits-1)-1:2**bits-1)))throw new RangeError('integer out of range');new DataView(this.buffer,this.byteOffset,this.length)['set'+method](offset,value,endian==='LE');return offset+bits/8;}});
        }
    }
    class TextEncoder {
        get encoding(){return 'utf-8';}
        encode(input=''){return encode(String(input),'utf8');}
        encodeInto(input,destination){
            if(!(destination instanceof Uint8Array))throw new TypeError('expected Uint8Array');
            check(destination.length); input=String(input);let read=0,written=0;
            while(read<input.length){let c=input.codePointAt(read),units=c>0xffff?2:1;if(c>=0xd800&&c<=0xdfff)c=0xfffd;
                const n=c<0x80?1:c<0x800?2:c<0x10000?3:4;if(written+n>destination.length)break;
                if(n===1)destination[written++]=c;
                else{if(n===2)destination[written++]=0xc0|(c>>6);else if(n===3){destination[written++]=0xe0|(c>>12);destination[written++]=0x80|((c>>6)&63);}else{destination[written++]=0xf0|(c>>18);destination[written++]=0x80|((c>>12)&63);destination[written++]=0x80|((c>>6)&63);}destination[written++]=0x80|(c&63);}read+=units;
            }return {read,written};
        }
    }
    class TextDecoder {
        #id=0;#encoding;#fatal;#ignoreBOM;
        constructor(label='utf-8',options={}){this.#encoding=op('decoder_label',empty,empty,String(label));this.#fatal=!!options.fatal;this.#ignoreBOM=!!options.ignoreBOM;}
        get encoding(){return this.#encoding;} get fatal(){return this.#fatal;} get ignoreBOM(){return this.#ignoreBOM;}
        decode(input=empty,options={}){
            const inputBytes=raw(input);
            if(!this.#id)this.#id=op('decoder_new',empty,empty,this.#encoding,this.#fatal?1:0,this.#ignoreBOM);
            const id=this.#id;const stream=!!options.stream;if(!stream)this.#id=0;
            try{return op('decoder_decode',inputBytes,empty,'',id,stream);}catch(e){this.#id=0;throw e;}
        }
    }
    globalThis.Buffer=Buffer;globalThis.TextEncoder=TextEncoder;globalThis.TextDecoder=TextDecoder;
    globalThis.__stdCore=Object.freeze({nativeDecode,hashNew,hashFinish,limit,native,nativeEncode,aead,fsHost,hashText,utf8Length,empty,check,op,encoding,encode,raw,data,wrap,Buffer,TextEncoder,TextDecoder});
    __stdModules.buffer=Object.freeze({Buffer});__stdModules.util=Object.freeze({TextEncoder,TextDecoder});
    delete globalThis.__stdDecode;delete globalThis.__stdHashNew;delete globalThis.__stdHashFinish;
    delete globalThis.__stdLimit;delete globalThis.__stdNative;delete globalThis.__stdEncode;delete globalThis.__stdAead;delete globalThis.__stdFs;delete globalThis.__stdHashText;delete globalThis.__stdUtf8Length;
})();
