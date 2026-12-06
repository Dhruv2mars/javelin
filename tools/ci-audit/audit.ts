#!/usr/bin/env bun
// CI timing audit: p50/p95 of each workflow's wall time (created -> updated) and of each job's
// queue, setup and run time, from the GitHub Actions API.
// Usage: bun tools/ci-audit/audit.ts [--limit N] [--branch B] [--since ISO] [--workflow NAME]... [--json]
const args = process.argv.slice(2);
const opt = (k: string, d?: string) => { const i = args.indexOf(k); return i >= 0 ? args[i + 1] : d; };
const all = (k: string) => args.flatMap((a, i) => (a === k ? [args[i + 1]] : []));
const repo = opt("--repo", "Dhruv2mars/javelin")!;
const limit = Number(opt("--limit", "150"));
const branch = opt("--branch");
const since = opt("--since");
const until = opt("--until");
const workflows = all("--workflow");
const json = args.includes("--json");
const onlySuccess = args.includes("--success");

async function gh(path: string): Promise<any> {
  const p = Bun.spawn(["gh", "api", "-H", "Accept: application/vnd.github+json", path], { stdout: "pipe", stderr: "inherit" });
  const out = await new Response(p.stdout).text();
  if ((await p.exited) !== 0) throw new Error("gh api " + path);
  return JSON.parse(out);
}
const secs = (a?: string, b?: string) => (a && b ? (Date.parse(b) - Date.parse(a)) / 1000 : NaN);
const pct = (xs: number[], p: number) => {
  const s = xs.filter((x) => Number.isFinite(x)).toSorted((a, b) => a - b);
  if (!s.length) return NaN;
  return s[Math.min(s.length - 1, Math.ceil((p / 100) * s.length) - 1)];
};
const fmt = (x: number) => (Number.isFinite(x) ? (x >= 120 ? (x / 60).toFixed(1) + "m" : x.toFixed(0) + "s") : "-");

const runs: any[] = [];
for (let page = 1; runs.length < limit && page <= 20; page++) {
  const q = new URLSearchParams({ per_page: "100", page: String(page) });
  if (branch) q.set("branch", branch);
  if (since || until) q.set("created", `${since ?? "*"}..${until ?? "*"}`);
  const r = await gh(`repos/${repo}/actions/runs?${q}`);
  if (!r.workflow_runs.length) break;
  for (const w of r.workflow_runs) {
    if (w.name === "Report to Entire") continue;
    if (workflows.length && !workflows.includes(w.name)) continue;
    if (w.status !== "completed") continue;
    if (onlySuccess && w.conclusion !== "success") continue;
    runs.push(w);
  }
}
runs.splice(limit);

type Row = { wf: string; job: string; queue: number; setup: number; run: number; total: number; conclusion: string };
const rows: Row[] = [];
const wall: Record<string, number[]> = {};
const minutes: Record<string, number> = {};
await Promise.all(runs.map(async (w) => {
  const jobs = await gh(`repos/${repo}/actions/runs/${w.id}/attempts/${w.run_attempt}/jobs?per_page=100`);
  if (w.conclusion !== "cancelled") (wall[w.name] ??= []).push(secs(w.run_started_at ?? w.created_at, w.updated_at));
  for (const j of jobs.jobs) {
    if (!j.started_at || !j.completed_at || j.conclusion === "skipped" || j.conclusion === "cancelled") continue;
    const steps = j.steps ?? [];
    const firstReal = steps.find((s: any) => s.name !== "Set up job" && s.started_at);
    const setup = firstReal ? secs(j.started_at, firstReal.started_at) : NaN;
    const total = secs(j.started_at, j.completed_at);
    const name = j.name.replace(/ \(\d+\)$/, "");
    rows.push({ wf: w.name, job: name, queue: secs(j.created_at, j.started_at), setup, run: total - (setup || 0), total, conclusion: j.conclusion });
    const os = (j.labels ?? []).join(",");
    const mult = /macos/.test(os) ? 10 : /windows/.test(os) ? 2 : 1;
    minutes[w.name] = (minutes[w.name] ?? 0) + Math.ceil(total / 60) * mult;
  }
}));

const byJob = new Map<string, Row[]>();
for (const r of rows) byJob.set(r.wf + " :: " + r.job, [...(byJob.get(r.wf + " :: " + r.job) ?? []), r]);
const summary = {
  runs: runs.length,
  window: [runs.at(-1)?.created_at, runs[0]?.created_at],
  workflows: Object.fromEntries(Object.entries(wall).map(([k, v]) => [k, { n: v.length, p50: pct(v, 50), p95: pct(v, 95), billedMinutesPerRun: Math.round((minutes[k] ?? 0) / Math.max(1, v.length)) }])),
  jobs: [...byJob].map(([k, v]) => ({ job: k, n: v.length, queueP50: pct(v.map((r) => r.queue), 50), queueP95: pct(v.map((r) => r.queue), 95), setupP50: pct(v.map((r) => r.setup), 50), setupP95: pct(v.map((r) => r.setup), 95), p50: pct(v.map((r) => r.total), 50), p95: pct(v.map((r) => r.total), 95) })).toSorted((a, b) => b.p50 - a.p50),
};
if (json) console.log(JSON.stringify(summary, null, 2));
else {
  console.log(`${summary.runs} runs ${summary.window[0]} .. ${summary.window[1]}`);
  console.log("workflow | n | p50 | p95 | billed min/run (macOS x10, Windows x2)");
  for (const [k, v] of Object.entries(summary.workflows)) console.log(`${k} | ${v.n} | ${fmt(v.p50)} | ${fmt(v.p95)} | ${v.billedMinutesPerRun}`);
  console.log("\njob | n | queue p50/p95 | setup p50/p95 | total p50/p95");
  for (const j of summary.jobs) console.log(`${j.job} | ${j.n} | ${fmt(j.queueP50)}/${fmt(j.queueP95)} | ${fmt(j.setupP50)}/${fmt(j.setupP95)} | ${fmt(j.p50)}/${fmt(j.p95)}`);
}
