// User-maintained wire protocol. Rust only maintains the canonical SDK model.
// Each codec/filter receives its own state; every method may return a Promise.
function text(content) {
    return content.map(part => {
        if (part.type !== 'text') throw new Error('demo custom protocol supports text only');
        return part.value;
    }).join('');
}
export const protocol = {
    decode_request(wire) {
        return {model: wire.model, stream: wire.stream ?? false,
            messages: [{role: 'user', content: [{type: 'text', value: wire.prompt}]}],
            max_tokens: wire.limit ?? 64, include_usage: true};
    },
    encode_request(request) {
        if (request.tools.length) throw new Error('demo custom protocol does not support tools');
        return {model: request.model, stream: request.stream, limit: request.max_tokens,
            prompt: request.messages.map(message => text(message.content)).join('\n')};
    },
    decode_response(wire) {
        return {id: wire.request_id, model: wire.model,
            content: [{type: 'text', value: wire.answer}], reason: 'stop',
            usage: {input: wire.meter?.in ?? 0, output: wire.meter?.out ?? 0}};
    },
    encode_response(response) {
        return {request_id: response.id, model: response.model, answer: text(response.content),
            meter: {in: response.usage.input, out: response.usage.output}};
    },
    decode_event(event, state) {
        const wire = JSON.parse(event.data);
        switch (wire.kind) {
        case 'start':
            if (state.started) throw new Error('duplicate stream start');
            state.started = true;
            return [{type: 'start', value: {id: wire.id, model: wire.model, usage: {input: 0, output: 0}}}];
        case 'text': return [{type: 'text', value: wire.text}];
        case 'usage': return [{type: 'usage', value: {input: wire.meter.in, output: wire.meter.out}}];
        case 'finish': state.finished = true; return [{type: 'finish', value: 'stop'}];
        case 'end':
            if (!state.finished) throw new Error('stream ended before finish');
            state.ended = true;
            return [{type: 'end'}];
        default: throw new Error('unknown custom event');
        }
    },
    encode_delta(delta, state, context) {
        let wire;
        switch (delta.type) {
        case 'start': wire = {kind: 'start', id: delta.value.id, model: context.model}; break;
        case 'text': wire = {kind: 'text', text: delta.value}; break;
        case 'usage': wire = {kind: 'usage', meter: {in: delta.value.input, out: delta.value.output}}; break;
        case 'finish': wire = {kind: 'finish', reason: delta.value}; break;
        case 'end': wire = {kind: 'end'}; break;
        case 'heartbeat': return [];
        default: throw new Error('unsupported canonical delta');
        }
        return [{event: wire.kind, data: JSON.stringify(wire)}];
    },
    finish(_, state) {
        if (!state.ended) throw new Error('truncated custom stream');
        return [];
    }
};

export const hooks = {
    // This receives UPSTREAM JSON/SSE before conversion. Return a partial,
    // cumulative snapshot, NOT an incremental debit or a fabricated zero.
    on_billing(packet) {
        if (packet.protocol !== 'custom') return;
        const wire = JSON.parse(packet.data);
        const meter = wire.meter;
        if (!meter) return;
        return {input_tokens: meter.in, output_tokens: meter.out,
            amount: meter.cost, currency: meter.currency};
    }
};
