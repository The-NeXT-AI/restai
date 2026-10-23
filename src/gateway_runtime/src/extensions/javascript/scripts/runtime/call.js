// Evaluated with the shared immutable bootstrap bytecode, instantiated per VM.
// The function is retained privately by the installer until user evaluation ends.
export function setupCall(limit) {
    const state=__makeState(limit);
    Object.defineProperty(globalThis,"__state_bytes",{value:state.size});
    Object.defineProperty(globalThis,"__state_append",{value:state.append});
    globalThis.__call=(group,name,input,context)=>(group==='protocol'?__protocol:__hooks)[name](input,state.value,context);
    delete globalThis.__makeState;
}
