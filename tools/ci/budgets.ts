#!/usr/bin/env bun
// Every CI job has a budget (docs/ci.md): a timeout-minutes, a first step that starts the
// clock, and a last step that fails the job past its budget, which fits inside the timeout.
import { readFileSync } from "node:fs";

const files = [".github/workflows/ci.yml", ".github/workflows/gate2.yml", ".github/workflows/native-packaging.yml"];
const problems: string[] = [];
for (const f of files) {
  const wf: any = Bun.YAML.parse(readFileSync(f, "utf8"));
  for (const [id, job] of Object.entries<any>(wf.jobs ?? {})) {
    if (job.uses) continue; // a called workflow: its jobs are checked in their own file
    const where = `${f}: ${id}`;
    if (typeof job["timeout-minutes"] !== "number") { problems.push(`${where}: no timeout-minutes`); continue; }
    const steps: any[] = job.steps ?? [];
    if (!String(steps[0]?.run ?? "").includes("JOB_START=")) problems.push(`${where}: first step must start the budget clock`);
    const last = String(steps.at(-1)?.run ?? "");
    const m = last.match(/budget\.sh\s+(\S+)/);
    if (!m) { problems.push(`${where}: last step must run tools/ci/budget.sh`); continue; }
    const budgets = m[1].startsWith("${{") ? (job.strategy?.matrix?.include ?? []).map((x: any) => x.budget) : [Number(m[1])];
    for (const b of budgets) {
      if (typeof b !== "number" || !(b > 0)) problems.push(`${where}: budget ${b} is not a number of seconds`);
      else if (b > job["timeout-minutes"] * 60) problems.push(`${where}: budget ${b}s exceeds timeout-minutes ${job["timeout-minutes"]}`);
    }
  }
}
if (problems.length) { console.error(problems.join("\n")); process.exit(1); }
console.log("every job has a timeout and a budget within it");
