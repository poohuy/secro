# Secro repository rules

- Security is the project's primary goal.
- Make only changes that do not compromise security.
- Every change must preserve or strengthen the existing security guarantees: isolation of profiles and storage, cookie and cache partitioning, permission and local-network checks, sandbox and IPC boundaries, TLS validation, and C API ownership checks.
- If an optimization or another change requires weakening a security check, it must not be accepted as is; find a safe alternative or drop the change.

## Agent roles

Full role instructions live in the project skills under `.agents/skills/`:

- `senior-rust` — general senior Rust developer: verify and fix reported problems across the engine, using subagents.
- `security-red` — red team: find new vulnerabilities and attempt exploitation, write markdown reports; does not edit code.
- `security-blue` — blue team: parse red-team reports, update the threat model, and fix vulnerabilities.
- `performance` — find and fix performance issues.
- `logic-cleaning` — review code for correctness, logic, and cleanliness, and write reports; does not edit code.
- `qa` — test methodology and QA planning; does not edit code.

When the user names a role (for example, "security-red" or "ты security-blue"),
immediately call `load_skill` with that name and follow the skill instructions
until the end of the session.
