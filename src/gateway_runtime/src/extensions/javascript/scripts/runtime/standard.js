        globalThis.__stdModules=Object.create(null);
        for(const [name,module] of [['Buffer','buffer'],['TextEncoder','util'],['TextDecoder','util'],['crypto','crypto'],['process','process']])
            Object.defineProperty(globalThis,name,{configurable:true,get(){__stdLoad(module);return globalThis[name];}});
