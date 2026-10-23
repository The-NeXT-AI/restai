// Host values are native Object/Array data slots, not JavaScript Proxy targets.
// Export must still observe inherited toJSON getters, including undefined ones.
(() => {
    const {getPrototypeOf,getOwnPropertyDescriptor}=Reflect;
    const objectPrototype=Object.prototype,arrayPrototype=Array.prototype;
    Object.defineProperty(globalThis,'__restai_lazy_export_safe',{value() {
        return getPrototypeOf(objectPrototype)===null
            && getPrototypeOf(arrayPrototype)===objectPrototype
            && getOwnPropertyDescriptor(objectPrototype,'toJSON')===undefined
            && getOwnPropertyDescriptor(arrayPrototype,'toJSON')===undefined;
    }});
})();
