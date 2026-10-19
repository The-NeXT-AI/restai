(() => {
const {limit,native,nativeEncode,aead,fsHost,hashText,utf8Length,empty,check,op,encoding,encode,raw,data,wrap,Buffer,TextEncoder,TextDecoder}=globalThis.__stdCore;
    const xmlUnsupported=()=>{throw new Error('NotSupportedError: XML C14N, serialization and mutation are not implemented; do not use ordinary XML output for signatures');};
    function xmlNode(wire,parent){
        const tags=[],attrs=Object.create(null);for(const a of wire.attrs)if(a.ns===null)attrs[a.name]=a.value;
        let proxy;const methods={getAttributeNS(ns,name){return wire.attrs.find(a=>(a.ns??'')===(ns??'')&&a.name===name)?.value;},getChildNS(ns,name){return tags.find(t=>(t.$ns??'')===(ns??'')&&t.$name===name);}};
        const text=()=>{let s='';for(const c of wire.children){s+=typeof c==='string'?c:textOf(c);check(s.length);}return s;};
        const textOf=w=>{let s='';for(const c of w.children){s+=typeof c==='string'?c:textOf(c);check(s.length);}return s;};
        proxy=new Proxy(Object.create(null),{
            get(_,key){if(key==='$name')return wire.name;if(key==='$ns')return wire.ns??undefined;if(key==='$parent')return parent;if(key==='$text')return text();if(key==='$tags')return Object.freeze(tags.slice());if(key==='$attrs')return Object.freeze({...attrs});
                if(typeof key!=='string')return undefined;if(Object.hasOwn(methods,key))return methods[key];if(key.startsWith('$attr$'))return attrs[key.slice(6)];if(key.startsWith('$tags$'))return Object.freeze(tags.filter(t=>t.$name===key.slice(6)));const name=key.startsWith('$tag$')?key.slice(5):key;return tags.find(t=>t.$name===name);},
            set:xmlUnsupported,deleteProperty:xmlUnsupported,defineProperty:xmlUnsupported,setPrototypeOf:xmlUnsupported
        });for(const c of wire.children)if(typeof c!=='string')tags.push(xmlNode(c,proxy));return proxy;
    }
    const xmlModule=Object.freeze({parse(input){const root=xmlNode(op('xml',data(input)),undefined);const doc=Object.create(null);Object.defineProperty(doc,'$root',{value:root,enumerable:true});if(root.$name!=='$root')Object.defineProperty(doc,root.$name,{value:root,enumerable:true});return Object.freeze(doc);},c14n:xmlUnsupported,exclusiveC14n:xmlUnsupported,serialize:xmlUnsupported,serializeToString:xmlUnsupported});
__stdModules.xml=xmlModule;
})();
