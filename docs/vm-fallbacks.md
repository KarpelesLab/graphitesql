# VM fallbacks (retired)

Until December 2026 graphitesql had two engines: the SQLite-port VM
(`src/vm`) and a legacy tree-walking executor (`src/exec`) that ran every
statement the VM's code generator declined. This file held the census of
those fallbacks (`GRAPHITESQL_VM_TRACE`), the work list for retiring the
legacy executor; its history is in git.

The census reached zero and the legacy executor has been deleted. Every
statement now compiles to SQLite's VDBE program and runs on the VM:

- A code-generator branch that is not ported yet returns
  `Error::Unsupported("vm: …")` at that branch (never an approximation), and
  that is the statement's error (`not yet implemented: vm: …`). The remaining
  ones are shapes the test suite does not exercise.
- `Connection::set_use_vm` / `use_vm` / `set_use_vdbe` / `query_vdbe` are
  deprecated no-ops (or aliases of `query`); `GRAPHITESQL_VM` and
  `GRAPHITESQL_VM_TRACE` are no longer read.
- What used to be "connection work" of the legacy executor stays in
  `src/connection` (transactions and savepoints, the statement journal,
  hooks, the authorizer, sessions, backup, blob I/O, shared cache, VACUUM's
  image copy, ATTACH/DETACH); the built-in function bodies live in
  `src/func`, called directly by `OP_Function` / `OP_PureFunc` /
  `OP_AggStep`.
