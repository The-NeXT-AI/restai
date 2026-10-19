(() => {
const {limit,native,nativeEncode,aead,fsHost,hashText,utf8Length,empty,check,op,encoding,encode,raw,data,wrap,Buffer,TextEncoder,TextDecoder}=globalThis.__stdCore;
    const fileOptions=options=>{if(options===undefined||options===null)return null;if(typeof options==='string')return encoding(options);if(typeof options!=='object'||Object.keys(options).some(k=>k!=='encoding'))throw new TypeError('unsupported fs options');return options.encoding==null?null:encoding(options.encoding);};
    const promises=Object.freeze({
        async readFile(path,options){const enc=fileOptions(options);const out=wrap(await fsHost('read',String(path),empty));return enc===null?out:out.toString(enc);},
        async writeFile(path,value,options){await fsHost('write',String(path),data(value,fileOptions(options)??'utf8'));},
        async appendFile(path,value,options){await fsHost('append',String(path),data(value,fileOptions(options)??'utf8'));},
        async stat(path){const s=await fsHost('stat',String(path),empty);return Object.freeze({...s,isFile:()=>true,isDirectory:()=>false,isSymbolicLink:()=>false});}
    });
    const fs={promises};for(const method of ['readFile','writeFile','appendFile','stat']){
        fs[method]=(...args)=>{const callback=args.pop();if(typeof callback!=='function')throw new TypeError('callback required; use fs.promises');promises[method](...args).then(v=>callback(null,v),e=>callback(e));};
        fs[method+'Sync']=()=>{throw new Error('synchronous filesystem I/O is disabled; use fs.promises');};
    }Object.freeze(fs);
__stdModules.fs=fs;
})();
