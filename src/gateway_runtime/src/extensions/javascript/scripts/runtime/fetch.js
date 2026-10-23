globalThis.fetch = async (url, init = {}) => {
    const wire = await __fetch(String(url), init);
    let used = false;
    const consume = () => { if (used) throw new TypeError('body already consumed'); used = true; return wire.body; };
    const headers = Object.freeze({ get(name) { return wire.headers[String(name).toLowerCase()] ?? null; } });
    return Object.freeze({ status: wire.status, ok: wire.status >= 200 && wire.status < 300,
        url: wire.url, headers, get bodyUsed() { return used; },
        async text() { return consume(); }, async json() { return __hostModules.json.parse(consume()); }
    });
};
