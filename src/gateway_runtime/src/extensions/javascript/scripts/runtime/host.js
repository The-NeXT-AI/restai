(() => {
    const parse=__hostParse,select=__hostSelect,stringify=__hostStringify,replace=__hostReplace;
    const json=Object.freeze({parse,stringify,replace,wrap:__hostWrap,
        get(input,path=''){return select(input,[String(path)],false)[0];},
        raw(input,path=''){return select(input,[String(path)],true)[0];},
        pickRaw(input,paths){if(!Array.isArray(paths)||paths.length>64)throw new RangeError('at most 64 JSON paths');const values=select(input,paths,true),out=Object.create(null);for(let i=0;i<paths.length;i++)Object.defineProperty(out,paths[i],{value:values[i],enumerable:true});return out;},
        pick(input,paths){if(!Array.isArray(paths)||paths.length>64)throw new RangeError('at most 64 JSON paths');const values=select(input,paths,false),out=Object.create(null);for(let i=0;i<paths.length;i++)Object.defineProperty(out,paths[i],{value:values[i],enumerable:true});return out;}
    });
    function codec(from,to,options={}){
        const id=__hostCodecNew(from,to,String(options.model??''),!!options.include_usage);let closed=false;
        const call=(op,input=null)=>{if(closed)throw new Error('closed host codec');try{return __hostCodecCall(id,op,input);}catch(e){closed=true;throw e;}};
        return Object.freeze({push:event=>call('push',event),decode:event=>call('push',event),encode:deltas=>call('encode',deltas),
            finish(){try{return call('finish');}finally{closed=true;}},get complete(){return closed||__hostCodecComplete(id);},close(){__hostCodecClose(id);closed=true;}});
    }
    const protocols=Object.freeze({
        convertRequest:(from,to,input,path='')=>__hostConvertRequest(from,to,input,path),convertResponse:__hostConvertResponse,
        decodeRequest:(from,input,path='')=>__hostDecodeRequest(from,input,path),encodeRequest:__hostEncodeRequest,
        decodeResponse:__hostDecodeResponse,encodeResponse:__hostEncodeResponse,
        createDecoder:(from,options)=>codec(from,'',options),createEncoder:(to,options)=>codec('',to,options),
        createTranscoder:(from,to,options)=>codec(from,to,options)
    });
    globalThis.__hostModules=Object.freeze({json,protocols,state:Object.freeze({append:(object,key,text)=>__state_append(object,key,text)})});
})();
