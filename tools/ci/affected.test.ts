import { expect, test } from "bun:test";
import { affected, workspaceGraph } from "./affected";

const graph = workspaceGraph(import.meta.dir + "/../..");

test("a crate change selects the crate and everything that depends on it", () => {
  const r = affected(["crates/javelin-merge/src/lib.rs"], graph);
  expect(r.all).toBe(false);
  expect(r.packages).toContain("javelin-merge");
  // javelin-merge is used by the CLI, so the CLI and its lanes run too.
  expect(r.packages).toContain("javelin-cli");
  expect(r.lanes).toEqual(expect.arrayContaining(["gate2", "packaging", "forge"]));
});

test("the root package owns src and tests, not the crates under it", () => {
  const r = affected(["src/publish.rs"], graph);
  expect(r.packages).toContain("javelin");
  // Nothing depends on the CLI, so a CLI change does not reach the library.
  expect(affected(["crates/javelin-cli/src/main.rs"], graph).packages).toEqual(["javelin-cli"]);
});

test("build configuration and unknown paths select everything", () => {
  for (const f of ["Cargo.lock", ".config/nextest.toml", ".github/workflows/ci.yml", "tools/ci/shards.ts", "weird/new.file"]) {
    const r = affected([f], graph);
    expect(r.all).toBe(true);
    expect(r.packages.length).toBe(graph.packages.length);
  }
});

test("a file a test reads at run time selects that test's crate (the hide-a-change proof)", () => {
  const r = affected(["tools/acceptance/daily-workflow.sh"], graph);
  expect(r.packages).toContain("javelin-cli");
  expect(r.lanes).toContain("node-cloudflare");
});

test("docs select nothing; TypeScript apps select only their lane", () => {
  expect(affected(["docs/ci.md", "TASKS.md"], graph)).toEqual({ all: false, reasons: [], packages: [], lanes: [] });
  expect(affected(["apps/forge/src/app.ts"], graph)).toEqual({ all: false, reasons: [], packages: [], lanes: ["forge"] });
});
