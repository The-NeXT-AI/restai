// Shared engine regression fixture: used by safe Rust tests and C sanitizers.
(() => {
    const proto = RegExp.prototype;
    const flags = Object.getOwnPropertyDescriptor(proto, 'flags').get;
    const names = ['hasIndices', 'global', 'ignoreCase', 'multiline', 'dotAll', 'unicode', 'unicodeSets', 'sticky'];
    const letters = 'dgimsuvy';
    const saved = names.map(n => Object.getOwnPropertyDescriptor(proto, n));
    const eq = (a, b, label) => { if (a !== b) throw Error(`${label}: ${a} != ${b}`); };
    const throws = (fn, marker, label) => {
        let caught = false;
        try { fn(); } catch (e) { caught = marker ? e === marker : e instanceof TypeError; }
        eq(caught, true, label);
    };
    const native = r => saved.map((d, i) => d.get.call(r) ? letters[i] : '').join('');
    for (let bits = 0; bits < 256; bits++) {
        if ((bits & 32) && (bits & 64)) continue; // u and v are mutually exclusive.
        const text = [...letters].filter((_, i) => bits & (1 << i)).join('');
        for (const pattern of ['a', '(?<named>a)']) {
            const r = new RegExp(pattern, text);
            for (let n = 0; n < 8; n++) eq(flags.call(r), text, 'all combinations/warm');
            r.extra = true;
            eq(flags.call(r), text, 'extra own field');
            Object.freeze(r);
            eq(flags.call(r), text, 'frozen instance');
        }
    }
    for (let i = 0; i < names.length; i++) {
        const name = names[i], r = /a/dgimsuy, initial = native(r);
        Object.defineProperty(r, name, {value: false, configurable: true});
        eq(flags.call(r), initial.replace(letters[i], ''), 'own false');
        let seen = 0;
        Object.defineProperty(r, name, {get() { seen++; gc(); return true; }, configurable: true});
        eq(flags.call(r), [...letters].filter((c, j) => j === i || initial.includes(c)).join(''), 'own getter');
        eq(seen, 1, 'own getter count');
        const marker = {};
        Object.defineProperty(r, name, {get() { throw marker; }, configurable: true});
        throws(() => flags.call(r), marker, 'own throw');
        delete r[name];
        eq(flags.call(r), initial, 'delete own restores fast path');
        try {
            Object.defineProperty(proto, name, {get() { gc(); return false; }, configurable: true});
            eq(flags.call(r), initial.replace(letters[i], ''), 'proto getter');
            // Same C entry point, DIFFERENT magic. A function-pointer-only guard is unsound.
            const j = (i + 1) % names.length;
            Object.defineProperty(proto, name, {get: saved[j].get, configurable: true});
            const alternate = new RegExp('a', letters[j]);
            eq(flags.call(alternate), [...letters].filter((_, k) => k === i || k === j).join(''), 'native magic swapped');
            delete proto[name];
            Object.defineProperty(Object.prototype, name, {get() { gc(); return true; }, configurable: true});
            eq(flags.call(/a/), letters[i], 'inherited after deletion');
        } finally {
            delete Object.prototype[name];
            Object.defineProperty(proto, name, saved[i]);
        }
    }
    eq(flags.call(proto), '', 'intrinsic prototype');
    for (const value of [undefined, null, 1, true, 'x', Symbol('x')])
        throws(() => flags.call(value), null, 'primitive receiver');
    const order = [];
    const generic = Object.fromEntries(names.map(n => [n, false]));
    for (let i = 0; i < names.length; i++) Object.defineProperty(generic, names[i], {
        get() { order.push(names[i]); gc(); return i % 2 === 0 ? {} : 0; }, configurable: true
    });
    eq(flags.call(generic), 'disv', 'generic ToBoolean');
    eq(order.join(','), names.join(','), 'getter order');
    for (let stop = 0; stop < names.length; stop++) {
        const log = [], marker = {};
        const receiver = new Proxy({}, {get(t, k) { log.push(k); gc(); if (k === names[stop]) throw marker; return true; }});
        throws(() => flags.call(receiver), marker, 'proxy throw');
        eq(log.join(','), names.slice(0, stop + 1).join(','), 'throw ordering');
    }
    let log = [];
    const proxy = new Proxy(/a/g, {get(t, k, r) { log.push(k); return Reflect.get(t, k, r); }});
    throws(() => flags.call(proxy), null, 'native getter rejects proxy');
    eq(log.join(','), 'hasIndices', 'proxy must observe read');
    const rev = Proxy.revocable(/a/g, {}); rev.revoke();
    throws(() => flags.call(rev.proxy), null, 'revoked proxy');
    const proxiedProto = new Proxy(proto, {get(t, k, r) { log.push(k); gc(); return Reflect.get(t, k, r); }});
    const rp = /a/g; Object.setPrototypeOf(rp, proxiedProto); log = [];
    eq(flags.call(rp), 'g', 'proxy prototype'); eq(log.join(','), names.join(','), 'proxy proto reads');
    class Child extends RegExp {}
    eq(flags.call(new Child('a', 'gi')), 'gi', 'subclass');
    const custom = /a/g; Object.setPrototypeOf(custom, {global: false, sticky: true});
    eq(flags.call(custom), 'y', 'custom prototype');
    const mutating = /a/;
    Object.defineProperty(mutating, 'hasIndices', {get() {
        Object.setPrototypeOf(mutating, {global: true}); gc(); return true;
    }});
    eq(flags.call(mutating), 'dg', 'earlier getter changes receiver prototype');
    const reentrant = /a/g; let depth = 0;
    Object.defineProperty(reentrant, 'hasIndices', {get() {
        if (depth++ === 0) eq(flags.call(reentrant), 'g', 'reentry');
        depth--; gc(); return false;
    }});
    eq(flags.call(reentrant), 'g', 'outer reentry');
    const later = /a/;
    Object.defineProperty(later, 'hasIndices', {get() {
        Object.defineProperty(later, 'sticky', {value: true, configurable: true}); gc(); return false;
    }});
    eq(flags.call(later), 'y', 'earlier getter changes later property');
    const compiled = /a/g;
    for (let i = 0; i < 50; i++) eq(flags.call(compiled), 'g', 'compile before');
    compiled.compile('b', 'dmsy');
    eq(flags.call(compiled), 'dmsy', 'compile changes warmed flags');
    Object.defineProperty(compiled, 'hasIndices', {get() { compiled.compile('c', 'gimy'); gc(); return false; }});
    eq(flags.call(compiled), 'gimy', 'compile in getter');
    // Intrinsic descriptors may become nonconfigurable, without changing getter identity.
    for (let i = 0; i < names.length; i++) eq(Object.getOwnPropertyDescriptor(proto, names[i]).get, saved[i].get, 'restored getter');
    return true;
})()
