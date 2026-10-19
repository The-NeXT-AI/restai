(() => {
const {limit,native,nativeEncode,aead,fsHost,hashText,utf8Length,empty,check,op,encoding,encode,raw,data,wrap,Buffer,TextEncoder,TextDecoder}=globalThis.__stdCore;
    const zlib={constants:Object.freeze({Z_NO_COMPRESSION:0,Z_BEST_SPEED:1,Z_DEFAULT_COMPRESSION:-1,Z_BEST_COMPRESSION:9})};
    for(const [name,mode] of [['deflateSync','deflate'],['deflateRawSync','deflateRaw'],['inflateSync','inflate'],['inflateRawSync','inflateRaw'],['gzipSync','gzip'],['gunzipSync','gunzip']])zlib[name]=(input,options={})=>{
        if(Object.keys(options).some(k=>!['level','maxOutputLength'].includes(k)))throw new Error('unsupported zlib option');
        const budget=options.maxOutputLength===undefined?limit:check(options.maxOutputLength);return wrap(op(mode,data(input),empty,String(budget),options.level??-1));
    };Object.freeze(zlib);
__stdModules.zlib=zlib;
})();
