Run a recipe / script / target from the project's task runners.

<instruction>
- `op` is a single string: task name plus any args, e.g. `{op: "test"}` or `{op: "build --release"}`.
- In monorepos, package and Cargo target tasks are namespaced with `/`, e.g. `{op: "pkg-a/test"}` or `{op: "crate/bin/server"}`.
- Runs in the session's cwd. Output and exit code are returned in the same shape as `bash`.
</instruction>