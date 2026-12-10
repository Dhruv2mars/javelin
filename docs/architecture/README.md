# Architecture documents

| File | Status |
|---|---|
| `vcs.md` | Locked. The spec for the `javelin` CLI and the local core (`crates/javelin-model`, `-log`, `-machine`, `-capture`, `-sender`). |
| `intent-online-first.md` | The owner's intent (2026-12-10) the VCS spec was reviewed against. |
| `forge.md` | Locked. Context only for the VCS work. |
| `node-draft.md` | Draft, still in review. Sections 5 (batch layout) and 10 (the local log on disk) are the working format for the local log; the node wire protocol stays behind a trait until this locks. |
| `linux-bench-results.txt` | Raw numbers behind "Measured on Linux" in `vcs.md` section 15. |

Where these conflict with the older documents in `docs/` (`architecture.md`, `build-contract.md`, `workspace-approach.md`, `online-design.md`), these win; each conflict found is listed in `TASKS.md` under "VCS local core".
