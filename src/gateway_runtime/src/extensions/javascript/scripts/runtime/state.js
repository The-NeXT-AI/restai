// Request-local JSON state tree with mutation-time accounting. No snapshots.
(() => {
const stringBytes=__stateStringBytes;
globalThis.__makeState = limit => {
    'use strict';
    const own = Object.hasOwn, proto = Object.getPrototypeOf, metas=new WeakMap();
    const sizeString = text => stringBytes(text);
    const itemSize = item => item?.node?.size ?? item?.size ?? 0;
    const fail = () => { throw new RangeError('JS state exceeds byte/depth/type budget'); };
    function adjust(node, delta) {
        for (let p=node;p;p=p.parent) if(p.size+delta>limit)fail();
        for (let p=node;p;p=p.parent)p.size+=delta;
    }
    function clone(value,parent,depth) {
        if(depth>64)fail();
        if(value===null)return {value:null,size:4};
        if(typeof value==='string')return {value,size:sizeString(value)};
        if(typeof value==='boolean')return {value,size:value?4:5};
        if(typeof value==='number'){
            if(!Number.isFinite(value)||(Number.isInteger(value)&&!Number.isSafeInteger(value)))fail();
            return {value,size:String(value).length};
        }
        if(typeof value!=='object'||(!Array.isArray(value)&&proto(value)!==Object.prototype&&proto(value)!==null))fail();
        const array=Array.isArray(value),target=array?[]:Object.create(null);
        const node={value:null,size:2,parent:null,depth,children:new Map(),target,array};
        const proxy=new Proxy(target,{
            set(_,key,v){
                if(typeof key!=='string')fail();
                if(array&&key==='length'){
                    if(!Number.isSafeInteger(v)||v<0||v>target.length)fail();
                    while(target.length>v){const k=String(target.length-1),old=node.children.get(k);adjust(node,-(itemSize(old)+(target.length>1?1:0)));if(old.node)old.node.parent=null;node.children.delete(k);target.length--;}
                    return true;
                }
                if(array&&(!/^(0|[1-9][0-9]*)$/.test(key)||Number(key)>target.length))fail();
                if(v===undefined){if(array)v=null;else {delete proxy[key];return true;}}
                if(node.children.get(key)?.value===v&&own(target,key))return true;
                const item=clone(v,node,node.depth+1);
                const exists=own(target,key),old=node.children.get(key);
                const extra=exists?0:array?(target.length?1:0):sizeString(key)+1+(node.children.size?1:0);
                adjust(node,item.size-itemSize(old)+extra);
                if(old?.node)old.node.parent=null;
                node.children.set(key,item);Object.defineProperty(target,key,{value:item.value,writable:true,enumerable:true,configurable:true});return true;
            },
            deleteProperty(_,key){
                if(!own(target,key))return true;
                if(array&&key==='length')fail();
                if(array){const old=node.children.get(key);adjust(node,4-itemSize(old));if(old.node)old.node.parent=null;node.children.set(key,{value:null,size:4});target[key]=null;return true;}
                const old=node.children.get(key);adjust(node,-itemSize(old)-sizeString(key)-1-(node.children.size>1?1:0));if(old.node)old.node.parent=null;node.children.delete(key);delete target[key];return true;
            },
            defineProperty(_,key,descriptor){
                if(!own(descriptor,'value')||descriptor.get||descriptor.set||descriptor.writable===false||descriptor.enumerable===false||descriptor.configurable===false)fail();
                proxy[key]=descriptor.value;return true;
            },
            setPrototypeOf:fail,preventExtensions:fail
        });
        node.value=proxy;metas.set(proxy,node);
        if(array&&value.length>limit)fail();
        const keys=array?Array.from({length:value.length},(_,i)=>String(i)):Object.keys(value);
        if(keys.length>limit)fail();
        for(const key of keys){const v=value[key];proxy[key]=v===undefined&&array?null:v;}
        if(node.size>limit)fail();
        node.parent=parent;return {value:proxy,size:node.size,node};
    }
    // Detached subtrees retain their own budget; external aliases are copied.
    const root=clone(Object.create(null),null,0);
    function append(object,key,text) {
        const node=metas.get(object);if(!node||node.array||typeof key!=='string'||typeof text!=='string')fail();
        const old=node.children.get(key);if(old&&typeof old.value!=='string')fail();
        const extra=old?0:sizeString(key)+1+(node.children.size?1:0);
        const size=(old?.size??2)+sizeString(text)-2;
        adjust(node,size-(old?.size??0)+extra);
        const value=(old?.value??'')+text;node.children.set(key,{value,size});
        Object.defineProperty(node.target,key,{value,writable:true,configurable:true,enumerable:true});return value.length;
    }
    return {value:root.value,size:()=>root.node.size,append};
};
})();
