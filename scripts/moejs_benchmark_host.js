// Benchmark-only new-api host shim. No network, real credentials or source rewrites.
import {createHmac as __benchHmac} from 'node:crypto';
import {Buffer as __benchBuffer} from 'node:buffer';
const __benchSort = v => Array.isArray(v) ? v.map(__benchSort) : v && typeof v === 'object' ? Object.fromEntries(Object.keys(v).sort().map(k => [k, __benchSort(v[k])])) : v;
const __benchB64 = s => __benchBuffer.from(String(s)).toString('base64');
const __benchB64URL = s => __benchB64(s).replace(/=/g,'').replace(/\+/g,'-').replace(/\//g,'_');
globalThis.utils = {
    hasCapability: n => n === 'json-clone@1' || n === 'submit-sse-delta@1',
    json: {clone(v) {if (v === undefined) throw Error('json.clone requires a JSON value'); return JSON.parse(JSON.stringify(v));}},
    unixNow: () => 1700000000,
    uuid: () => '00000000-0000-4000-8000-000000000000',
    base64: __benchB64,
    base64URL: __benchB64URL,
    base64URLDecode: s => __benchBuffer.from(String(s).replace(/-/g,'+').replace(/_/g,'/'), 'base64').toString(),
    hmacSHA256: (message, secret) => __benchHmac('sha256', String(secret)).update(String(message)).digest('hex'),
    jwtSignHS256(claims, secret) {
        const input = __benchB64URL('{"alg":"HS256","typ":"JWT"}') + '.' + __benchB64URL(JSON.stringify(__benchSort(claims)));
        return input + '.' + __benchHmac('sha256', String(secret)).update(input).digest('base64').replace(/=/g,'').replace(/\+/g,'-').replace(/\//g,'_');
    },
    volcSignV4: () => ({
        Authorization: 'HMAC-SHA256 Credential=AKSTUB/20231114/cn-north-1/cv/request, SignedHeaders=content-type;host;x-content-sha256;x-date, Signature=stub',
        'X-Date': '20231114T221320Z',
        'X-Content-Sha256': 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'
    })
};
globalThis.console = {log(...args) {for (const v of args) String(v);}};
