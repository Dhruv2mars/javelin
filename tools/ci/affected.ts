#!/usr/bin/env bun
// What a change can affect: workspace crates it touches plus every crate that depends on them,
// and the non-Rust lanes (forge, Cloudflare node, packaging, Gate 2). Used only to narrow local,
// per-push feedback (the hk pre-push hook). Reported CI always runs everything (docs/ci.md).
//
//   bun tools/ci/affected.ts [--base REF] [--json]     changed files from git diff REF...HEAD
//   bun tools/ci/affected.ts --files a b c [--json]    given files
//
// An input this script does not recognize selects everything: an unknown path is never "no
// effect".
import { spawnSync } from "node:child_process";

export type Graph = { packages: { name: string; dir: string; deps: string[] }[] };
export type Affected = { all: boolean; reasons: string[]; packages: string[]; lanes: string[] };

/** Paths whose change can affect anything: build configuration, toolchain, CI itself. */
export const EVERYTHING = [
  /^Cargo\.(toml|lock)$/,
  /^\.cargo\//,
  /^\.config\//,
  /^rust-toolchain/,
  /^deny\.toml$/,
  /^\.github\//,
  /^tools\/ci\//,
  /^\.oxlintrc\.json$/,
  /^hk\.pkl$/,
];
/** Non-Rust lanes, by path. */
export const LANES: [RegExp, string][] = [
  [/^apps\/forge\//, "forge"],
  [/^tools\/node-cloudflare\//, "node-cloudflare"],
  [/^tools\/native-packaging\//, "packaging"],
  [/^tools\/workspace-probe\//, "gate2"],
  [/^tools\/(acceptance|ci-validate|ci-audit|layer-bench|storage-bench|release)\//, "tools"],
];
/**
 * Files a test reads at run time from outside its own crate, with what runs them. Found by
 * the hide-a-change proof (docs/ci.md): a broken `tools/acceptance/daily-workflow.sh` selected
 * nothing, yet `daily_workflow.rs` runs it, and the Cloudflare job runs `tools/acceptance`.
 */
export const READ_BY: [RegExp, string[], string[]][] = [
  [/^tools\/acceptance\//, ["javelin-cli"], ["node-cloudflare"]],
];
/** Paths no build, test or check reads. */
export const INERT = [/\.md$/, /^docs\//, /^LICENSE$/, /^\.(claude|codex|agents|entire|buildkite)\//, /^\.gitignore$/];

export function affected(files: string[], graph: Graph): Affected {
  const reasons: string[] = [];
  const touched = new Set<string>();
  const lanes = new Set<string>();
  // Longest directory first, so crates/x wins over the root package at "".
  const byDir = [...graph.packages].toSorted((a, b) => b.dir.length - a.dir.length);
  for (const f of files) {
    if (EVERYTHING.some((r) => r.test(f))) {
      reasons.push(`${f}: affects every build`);
      continue;
    }
    for (const [r, pkgs, lanesRead] of READ_BY)
      if (r.test(f)) {
        for (const p of pkgs) touched.add(p);
        for (const l of lanesRead) lanes.add(l);
      }
    const lane = LANES.find(([r]) => r.test(f));
    if (lane) {
      lanes.add(lane[1]);
      continue;
    }
    if (INERT.some((r) => r.test(f))) continue;
    const pkg = byDir.find((p) => (p.dir === "" ? /^(src|tests|examples|benches|build\.rs)/.test(f) : f.startsWith(p.dir + "/")));
    if (pkg) touched.add(pkg.name);
    else reasons.push(`${f}: not a known input, so everything`);
  }
  if (reasons.length) {
    return { all: true, reasons, packages: graph.packages.map((p) => p.name).toSorted(), lanes: LANES.map(([, l]) => l).toSorted() };
  }
  // Everything that depends on a touched crate, transitively.
  const packages = new Set(touched);
  for (let grew = true; grew; ) {
    grew = false;
    for (const p of graph.packages)
      if (!packages.has(p.name) && p.deps.some((d) => packages.has(d))) {
        packages.add(p.name);
        grew = true;
      }
  }
  // The forge drives the CLI and node binaries; Gate 2 and packaging build the CLI.
  if (packages.has("javelin-cli") || packages.has("javelin-node")) lanes.add("forge");
  if (packages.has("javelin-cli")) for (const l of ["gate2", "packaging"]) lanes.add(l);
  if (packages.has("javelin-node-cloudflare")) lanes.add("node-cloudflare");
  return { all: false, reasons, packages: [...packages].toSorted(), lanes: [...lanes].toSorted() };
}

export function workspaceGraph(root = "."): Graph {
  const out = spawnSync("cargo", ["metadata", "--format-version", "1", "--locked"], { cwd: root, encoding: "utf8", maxBuffer: 1 << 28 });
  if (out.status !== 0) throw new Error(out.stderr);
  const meta = JSON.parse(out.stdout);
  const members = new Set<string>(meta.workspace_members);
  const ws = meta.packages.filter((p: { id: string }) => members.has(p.id));
  const names = new Set<string>(ws.map((p: { name: string }) => p.name));
  const rootDir = meta.workspace_root + "/";
  return {
    packages: ws.map((p: { name: string; manifest_path: string; dependencies: { name: string }[] }) => ({
      name: p.name,
      dir: p.manifest_path.slice(rootDir.length).replace(/\/?Cargo\.toml$/, ""),
      deps: [...new Set(p.dependencies.map((d) => d.name).filter((n) => names.has(n) && n !== p.name))],
    })),
  };
}

if (import.meta.main) {
  const args = process.argv.slice(2);
  const json = args.includes("--json");
  let files: string[];
  const fi = args.indexOf("--files");
  if (fi >= 0) files = args.slice(fi + 1).filter((a) => !a.startsWith("--"));
  else {
    const bi = args.indexOf("--base");
    const base = bi >= 0 ? args[bi + 1] : "origin/main";
    // Development tooling only; Javelin itself never invokes Git (AGENTS.md).
    const diff = spawnSync("git", ["diff", "--name-only", "--no-renames", `${base}...HEAD`], { encoding: "utf8" });
    if (diff.status !== 0) throw new Error(diff.stderr);
    files = diff.stdout.split("\n").filter(Boolean);
  }
  const result = affected(files, workspaceGraph());
  if (json) console.log(JSON.stringify(result));
  else {
    for (const r of result.reasons) console.error(r);
    console.log(result.all ? "--workspace" : result.packages.map((p) => `-p ${p}`).join(" "));
  }
}
