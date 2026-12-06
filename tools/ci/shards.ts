#!/usr/bin/env bun
// Test sharding for CI (docs/ci.md). Plans shards from recorded per-test timings, proves the
// plan covers every test exactly once, checks that a shard ran exactly its tests, and folds
// a full run's JUnit timings into the recorded ones.
//
//   bun tools/ci/shards.ts plan   --list list.json --timings t.json --shards N --out plan.json
//   bun tools/ci/shards.ts check  --plan plan.json --shard K --junit junit.xml
//   bun tools/ci/shards.ts merge  --timings t.json --out t.json junit.xml...
//   bun tools/ci/shards.ts filter --plan plan.json --shard K   (prints the nextest filterset)
import { readFileSync, writeFileSync, existsSync } from "node:fs";

const args = process.argv.slice(2);
const cmd = args[0];
const opt = (k: string) => { const i = args.indexOf(k); return i >= 0 ? args[i + 1] : undefined; };
const need = (k: string) => opt(k) ?? die(`missing ${k}`);
function die(msg: string): never { console.error(`shards: ${msg}`); process.exit(1); }

type Plan = { shards: { tests: string[]; binaries: string[]; split: Record<string, string[]>; seconds: number }[]; total: number };
const key = (binary: string, test: string) => `${binary} ${test}`;

/** Every test nextest would run (not ignored), as "binary-id test-name". */
export function listed(list: any): string[] {
  const out: string[] = [];
  for (const [binary, suite] of Object.entries<any>(list["rust-suites"] ?? {})) {
    const cases = suite.testcases ?? {};
    const entries: [string, any][] = Array.isArray(cases) ? cases.map((c: any) => [c.name, c]) : Object.entries(cases);
    for (const [name, c] of entries) if (!c.ignored) out.push(key(binary, name));
  }
  return out.toSorted();
}

export function junitTests(xml: string): { id: string; seconds: number; ok: boolean }[] {
  const out: { id: string; seconds: number; ok: boolean }[] = [];
  const re = /<testcase\b([^>]*?)(\/>|>([\s\S]*?)<\/testcase>)/g;
  for (const m of xml.matchAll(re)) {
    const attr = (n: string) => m[1].match(new RegExp(`\\b${n}="([^"]*)"`))?.[1];
    const name = unxml(attr("name") ?? ""), cls = unxml(attr("classname") ?? "");
    const body = m[3] ?? "";
    out.push({ id: key(cls, name), seconds: Number(attr("time") ?? 0), ok: !/<(failure|error)\b/.test(body) && !/<skipped\b/.test(body) });
  }
  return out;
}
const unxml = (s: string) => s.replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"').replace(/&apos;/g, "'").replace(/&amp;/g, "&");

export function plan(tests: string[], timings: Record<string, number>, shards: number): Plan {
  const known = tests.map((t) => timings[t]).filter((x): x is number => typeof x === "number").toSorted((a, b) => a - b);
  const fallback = known.length ? known[Math.floor(known.length / 2)] : 1;
  const cost = (t: string) => Math.max(0.05, timings[t] ?? fallback);
  const total = tests.reduce((s, t) => s + cost(t), 0);
  // Whole binaries are the unit (short filtersets); a binary heavier than a fair share of one
  // shard is split into its tests.
  const byBinary = new Map<string, string[]>();
  for (const t of tests) { const b = t.slice(0, t.indexOf(" ")); byBinary.set(b, [...(byBinary.get(b) ?? []), t]); }
  const share = total / shards / 4;
  type Unit = { binary: string; tests: string[]; whole: boolean; seconds: number };
  const units: Unit[] = [];
  for (const [binary, ts] of byBinary) {
    const seconds = ts.reduce((s, t) => s + cost(t), 0);
    if (seconds > share && ts.length > 1) for (const t of ts) units.push({ binary, tests: [t], whole: false, seconds: cost(t) });
    else units.push({ binary, tests: ts, whole: true, seconds });
  }
  units.sort((a, b) => b.seconds - a.seconds || a.binary.localeCompare(b.binary) || a.tests[0].localeCompare(b.tests[0]));
  const out: Plan = { total, shards: Array.from({ length: shards }, () => ({ tests: [], binaries: [], split: {}, seconds: 0 })) };
  for (const u of units) {
    const s = out.shards.reduce((best, x) => (x.seconds < best.seconds ? x : best));
    s.seconds += u.seconds;
    s.tests.push(...u.tests);
    if (u.whole) s.binaries.push(u.binary);
    else (s.split[u.binary] ??= []).push(...u.tests.map((t) => t.slice(u.binary.length + 1)));
  }
  for (const s of out.shards) s.tests.sort();
  prove(tests, out);
  return out;
}

/** The plan assigns every listed test to exactly one shard, and nothing else. */
export function prove(tests: string[], p: Plan) {
  const seen = new Map<string, number>();
  for (const s of p.shards) for (const t of s.tests) seen.set(t, (seen.get(t) ?? 0) + 1);
  const twice = [...seen].filter(([, n]) => n > 1).map(([t]) => t);
  const missing = tests.filter((t) => !seen.has(t));
  const extra = [...seen.keys()].filter((t) => !tests.includes(t));
  if (twice.length || missing.length || extra.length)
    die(`plan is not a partition: ${missing.length} missing, ${twice.length} twice, ${extra.length} unknown: ${[...missing, ...twice, ...extra].slice(0, 5).join(", ")}`);
}

// nextest filterset matchers: = exact. Test names are Rust paths; binary ids have no spaces.
export function filterset(s: Plan["shards"][number]): string {
  const parts = s.binaries.map((b) => `binary_id(=${b})`);
  for (const [b, ts] of Object.entries(s.split)) parts.push(`(binary_id(=${b}) & (${ts.map((t) => `test(=${t})`).join(" | ")}))`);
  return parts.length ? parts.join(" | ") : "none()";
}

if (import.meta.main) {
  if (cmd === "plan") {
    const list = JSON.parse(readFileSync(need("--list"), "utf8"));
    const tf = opt("--timings");
    const timings = tf && existsSync(tf) ? JSON.parse(readFileSync(tf, "utf8")) : {};
    const n = Number(need("--shards"));
    const tests = listed(list);
    const p = plan(tests, timings, n);
    writeFileSync(need("--out"), JSON.stringify(p, null, 1));
    console.log(`${tests.length} tests, ${p.total.toFixed(0)} s recorded, ${n} shards: ${p.shards.map((s) => `${s.tests.length} tests/${s.seconds.toFixed(0)} s`).join(", ")}`);
    console.log("coverage proof: every listed test is in exactly one shard");
  } else if (cmd === "filter") {
    const p: Plan = JSON.parse(readFileSync(need("--plan"), "utf8"));
    console.log(filterset(p.shards[Number(need("--shard"))]));
  } else if (cmd === "check") {
    const p: Plan = JSON.parse(readFileSync(need("--plan"), "utf8"));
    const s = p.shards[Number(need("--shard"))];
    const ran = junitTests(readFileSync(need("--junit"), "utf8"));
    const notRun = ran.filter((r) => !r.ok).map((r) => r.id);
    if (notRun.length) die(`not passed (failed or skipped): ${notRun.slice(0, 5).join(", ")}`);
    const ranIds = new Set(ran.map((r) => r.id));
    const missing = s.tests.filter((t) => !ranIds.has(t));
    const extra = [...ranIds].filter((t) => !s.tests.includes(t));
    if (ran.length !== ranIds.size) die(`a test ran twice in this shard`);
    if (missing.length || extra.length) die(`shard ran ${ran.length} tests, assigned ${s.tests.length}: missing ${missing.slice(0, 5).join(", ")}; unassigned ${extra.slice(0, 5).join(", ")}`);
    console.log(`shard ran exactly its ${s.tests.length} assigned tests`);
  } else if (cmd === "merge") {
    const tf = need("--timings");
    const old: Record<string, number> = existsSync(tf) ? JSON.parse(readFileSync(tf, "utf8")) : {};
    const files = args.slice(1).filter((a, i, all) => !a.startsWith("--") && !all[i]?.startsWith("--") && !["--timings", "--out"].includes(all[i]) && a.endsWith(".xml"));
    const fresh: Record<string, number> = {};
    for (const f of files) for (const r of junitTests(readFileSync(f, "utf8"))) if (r.ok) fresh[r.id] = r.seconds;
    // Smoothed: half the new measurement, half the history; tests no longer run are dropped.
    const out: Record<string, number> = {};
    for (const [t, s] of Object.entries(fresh)) out[t] = Math.round((old[t] === undefined ? s : (old[t] + s) / 2) * 1000) / 1000;
    writeFileSync(need("--out"), JSON.stringify(out, Object.keys(out).toSorted(), 1));
    console.log(`timings: ${Object.keys(out).length} tests from ${files.length} JUnit files`);
  } else die("usage: plan | filter | check | merge");
}
