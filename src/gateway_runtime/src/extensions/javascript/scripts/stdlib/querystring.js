(() => {
const {limit,native,nativeEncode,aead,fsHost,hashText,utf8Length,empty,check,op,encoding,encode,raw,data,wrap,Buffer,TextEncoder,TextDecoder}=globalThis.__stdCore;
    const unescape=s=>op('unescape',empty,empty,String(s));
    const escape=s=>{s=String(s);check(s.length);const out=encodeURIComponent(s);check(out.length);return out;};
    const primitive=v=>typeof v==='string'?v:typeof v==='boolean'?String(v):typeof v==='number'&&Number.isFinite(v)?String(v):'';
    const querystring={escape,unescape,
        parse(s,sep='&',eq='=',options={}){
            const out=Object.create(null);if(typeof s!=='string'||!s)return out;check(s.length);sep=String(sep||'&');eq=String(eq||'=');
            const dec=options.decodeURIComponent??unescape;let max=options.maxKeys??1000;if(max<=0)max=Infinity;let cursor=0,count=0;
            while(cursor<=s.length&&count<max){let end=s.indexOf(sep,cursor);if(end<0)end=s.length;const pair=s.slice(cursor,end);cursor=end+sep.length;if(!pair){if(end===s.length)break;continue;}count++;
                const i=pair.indexOf(eq);const key=dec((i<0?pair:pair.slice(0,i)).replace(/\+/g,' '));const value=dec((i<0?'':pair.slice(i+eq.length)).replace(/\+/g,' '));
                if(Object.hasOwn(out,key)){if(Array.isArray(out[key]))out[key].push(value);else out[key]=[out[key],value];}else out[key]=value;if(end===s.length)break;
            }return out;
        },
        stringify(obj,sep='&',eq='=',options={}){
            if(obj===null||typeof obj!=='object')return '';const enc=options.encodeURIComponent??escape;const parts=[];let length=0;
            for(const key of Object.keys(obj)){const values=Array.isArray(obj[key])?obj[key]:[obj[key]];for(const value of values){const pair=enc(key)+eq+enc(primitive(value));length=check(length+pair.length+(parts.length?sep.length:0));parts.push(pair);}}return parts.join(sep);
        }
    };querystring.decode=querystring.parse;querystring.encode=querystring.stringify;Object.freeze(querystring);
__stdModules.querystring=querystring;
})();
