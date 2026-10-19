// User-owned envelope. Common JSON work + standard protocol semantics stay Rust.
import json from 'restai:json';
import native from 'restai:protocol';
let decoder, encoder;
function encode(deltas, context) {
    encoder ??= native.createEncoder('openai', context);
    return encoder.encode(deltas).map(event => ({...event,
        data: event.data === '[DONE]' ? json.stringify({done:true}) : json.wrap(event.data,'payload')
    }));
}
export const protocol = {
    decode_request(raw) { return native.decodeRequest('openai',json.raw(raw,'/payload')); },
    encode_request(request) { return {payload:native.encodeRequest('openai',request)}; },
    decode_response(raw) { return native.decodeResponse('openai',json.raw(raw,'/payload')); },
    encode_response(response) { return {payload:native.encodeResponse('openai',response)}; },
    decode_event(event) {
        decoder ??= native.createDecoder('openai');
        const fields=json.pickRaw(event.data,['/done','/payload']);
        return decoder.decode({...event,data:fields['/done']==='true'?'[DONE]':fields['/payload']});
    },
    encode_delta(delta, state, context) { return encode([delta],context); },
    encode_deltas(deltas, state, context) { return encode(deltas,context); },
    finish() { if(!decoder)throw Error('truncated envelope stream');return decoder.finish(); }
};
