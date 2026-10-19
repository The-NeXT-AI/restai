// Built-in modules: no Node.js installation or unrestricted OS loader.
import { Buffer } from 'buffer';
import crypto from 'crypto';
import qs from 'querystring';

export const hooks = {
    async on_request(request, state, context) {
        // Only hash the field actually needed; don't stringify the whole request.
        const model = new TextEncoder().encode(String(request.model ?? ''));
        state.model_sha256 = Buffer.from(await crypto.webcrypto.subtle.digest('SHA-256', model)).toString('hex');
        state.correlation = qs.stringify({ request_id: context.request_id });
        return request;
    },
    on_billing(packet, state) {
        // No JSON parsing is necessary for an audit fingerprint. No settlement I/O.
        const wire_sha256 = crypto.createHash('sha256').update(packet.data).digest('hex');
        return { metadata: { wire_sha256, model_sha256: state.model_sha256, correlation: state.correlation } };
    }
};
