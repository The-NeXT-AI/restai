# Local QuickJS host-lazy extension

Source: crates.io `rquickjs-core` / `rquickjs-sys` **0.12.2**, rquickjs commit
`635f9322ccc875e3f9851e7f75ec538cf3274fd5`. Original crate checksums and the
changed-file inventory are in `rquickjs-provenance.json`. QuickJS-NG reports
**0.15.1** in quickjs.h; this is NOT a new JS interpreter or an upstream release.

Runtime uses `rquickjs-core` directly under the `rquickjs` dependency alias
(the registry facade only reexports this API); core uses the adjacent sys path.
This does not rely on a workspace-root [patch], which downstream path consumers
would ignore. Publishing standalone crates would require distributing/versioning
these patched dependencies, not silently substituting unpatched registry builds.

Both rquickjs crates are MIT; LICENSE is preserved from rquickjs 0.12.2 from the
same source revision. QuickJS has its own preserved `quickjs/LICENSE`.
No moejs code is copied. Its pinned hostlazy.go / realm.go informed the design.

## Patch contract and maintenance

* `JS_NewHostLazyContainer` / `Object::new_host_lazy_container`: O(1)
  metadata allocation for a pending genuine Object/Array. A previously unused
  GC-header bit marks it (object size/field offsets stay unchanged); the idle
  dense-elements pointer of a slow empty array/ordinary object owns its traced,
  engine-accounted loader/realm/error payload. First own-property access expands
  one level into existing lazy DATA slots. Ordinary get/set hits retain their
  original fast path; only exotic misses inspect the pending marker. Array
  length/prototype identity reads need no expansion. Mutations, descriptors,
  enumeration, private fields, prototype changes, preventExtensions and binary
  serialization are covered. The transition moves only a fresh, uniquely owned,
  same-realm/kind/count body; aliases/invalid results/reentry become sticky
  errors. Owner roots survive prototype detach and callback/GC. This is not an
  O(1) end-to-end request: host validation and public input cloning remain.
  The shared JSON bridge uses it from 32 direct properties/elements onward;
  narrower levels directly create the existing lazy DATA metadata (at most
  31 slots), avoiding an extra loader/payload transition. The global large-input
  probe, retained DOM accounting, validation and output budgets are unchanged.
* `JS_DefineHostLazyProperty`: new own CWE **data** slots on genuine ordinary
  Object/Array; pre-size arrays before defining indices. Native AUTOINIT holds
  and traces the loader, context and sticky exception. Get/descriptors compute
  once; own assignment/delete can discard the old value without computing it.
* `JS_DefineHostLazyArray`: bulk initialization in one engine-accounted slab.
  Slots retain separate traced loader/error edges and release the slab when
  its final lazy slot dies/materializes. Partial failure is cleaned by dropping
  the target; existing elements are never overwritten.
* `JS_IsHostLazyPristine`: conservative engine-only proof of untouched own
  slots, prototype, keys and array length; no getter/Proxy execution. It is NOT
  a general proof that arbitrary loaded values/descendants are unchanged.
* Host AUTOINIT uses private PROP entry marker 255, without changing all
  JSProperty sizes, class IDs, or realm/id pointer packing. Builtin paths stay
  intact. Pending payloads keep an active callback reference across JS_Call; reentrant
  reads expose undefined, while any slot identity change (including an explicit
  undefined write) wins over caching. Object/atom/realm ownership and property
  relookup protect mutation/GC/reentry, including prototype detach.
* Slow array shrinking iterates backwards so property compaction cannot skip
  indices. This matters once lazy arrays use dictionary slots.
* `JS_IsHostLazyUnchanged`: extend the pristine proof with call-scoped observed
  data values and original slot ordinals. Reject accessors, replacements,
  key-order changes and structural edits without executing JS. The Rust caller
  separately proves tracked child containers, checks inherited toJSON safety,
  and conservatively falls back for untracked eager children. The same proof
  may skip toJSON lookup only for unchanged JSON host data after canonical
  Object/Array prototype chains are checked descriptor-wise; inherited getters,
  changed values and outer Proxies still run through observable normalization.
  Observation
  metadata has separate host leases and cannot outlive call provenance. Rust
  recording is capped at 64 observations per container; map ordinal lookahead
  is disabled above 256 keys, avoiding quadratic work for wide objects.
* `JS_WRITE_OBJ_ATOM_INDEX` / `Module::write_atom_indexed`: optional local
  function tag with precomputed atom operand positions in trusted serialized
  bytecode. Load/teardown visit those positions rather than decoding every
  opcode. The position array is inline in each VM's function allocation and
  counted in heap usage; partial failures free only successfully relocated
  atom references. Source, debug metadata, realms and closures are not shared
  or stripped. Ordinary Module::write and old bytecode tags remain supported.
  The runtime cache uses this format only for its own in-process compiler
  output; it is not a stable disk format or a validator for hostile bytecode.
* Bytecode checksum uses four-word algebraic batching, retaining the exact
  original 32-bit polynomial and tail behavior. Native tests compare every
  generated checksum against the old scalar formula, including short inputs.
* `JS_NewHostObjectFrom`: batch borrowed-property construction, immutable shape
  lookup and a per-context direct-mapped cache (32 shapes, at most 64 keys each).
  Duplicates fall back to ordinary own-data definitions; inputs remain owned by
  the caller on every OOM path. Cached shapes/prototypes are GC-traced, heap
  accounted, and freed with the context. No mutable input values are cached.
* Safe `Object::from_data`, `Array::from_values` and `define_data_property`
  avoid per-field generic getter/setter placeholders. `CString::as_bytes` allows
  native synchronous callers to validate UTF-8 and borrow immutable engine text
  without allocating a second Rust string, preserving embedded NUL bytes.
* rquickjs-core exposes safe property methods; unsafe FFI is confined here.
  Runtime keeps `#![forbid(unsafe_code)]`; this patch is NOT entirely unsafe-free.
* Atom string conversion uses QuickJS's explicit byte length and validates
  UTF-8, preserving NUL keys. Runtime output decoding reuses enumeration atoms.
* sys build.rs tracks actual sources, not only OUT_DIR copies. The extension is
  declared for both checked-in bindings and bindgen builds.

Review/rebase these exact changed files on every rquickjs update. Do not enable
foreign/disk bytecode or share mutable intrinsics between isolated VMs. Native
loader memory belongs to the QuickJS heap; retained Rust input remains charged
to the existing separate host snapshot budget (not a process RSS limit).

Regression tests: runtime `tests/native.rs`, `tests/lazy.rs`, `tests/shared.rs`,
and `vendor/rquickjs-sys/tests/host-lazy.c` (ASan/UBSan smoke/stress harness).
