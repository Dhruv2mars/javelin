#!/usr/bin/env bun
// Every CI job has a budget (docs/ci.md): a timeout-minutes, a first step that starts the
// clock, and a last step that fails the job past its budget, which fits inside the timeout.
// Budgets given as expressions (a matrix entry's budget, or a key of the budgets input) are
// resolved through every workflow that calls the job's workflow, back to the literal values in
// ci.yml, and each one is checked.
import { readFileSync } from "node:fs";

const dir = ".github/workflows/";
const files = ["ci.yml", "os.yml", "gate2.yml", "native-packaging.yml"];
const wfs: Record<string, any> = Object.fromEntries(files.map((f) => [f, Bun.YAML.parse(readFileSync(dir + f, "utf8"))]));

/** Every literal value input `name` of workflow `file` receives, through all its callers. */
function inputValues(file: string, name: string): unknown[] {
  const out: unknown[] = [];
  for (const [caller, wf] of Object.entries(wfs))
    for (const job of Object.values<any>(wf.jobs ?? {})) {
      if (job.uses !== `./${dir}${file}`) continue;
      const v = job.with?.[name];
      const m = typeof v === "string" && v.match(/^\$\{\{\s*inputs\.([\w-]+)\s*\}\}$/);
      if (m) out.push(...inputValues(caller, m[1]));
      else if (v !== undefined) out.push(v);
    }
  return out;
}
const json = (v: unknown) => (typeof v === "string" ? JSON.parse(v) : v);

const problems: string[] = [];
for (const [f, wf] of Object.entries(wfs)) {
  for (const [id, job] of Object.entries<any>(wf.jobs ?? {})) {
    if (job.uses) continue; // a called workflow: its jobs are checked in their own file
    const where = `${f}: ${id}`;
    if (typeof job["timeout-minutes"] !== "number") { problems.push(`${where}: timeout-minutes must be a literal number`); continue; }
    const steps: any[] = job.steps ?? [];
    if (!String(steps[0]?.run ?? "").includes("JOB_START=")) problems.push(`${where}: first step must start the budget clock`);
    const m = String(steps.at(-1)?.run ?? "").match(/budget\.sh\s+(.+)$/);
    if (!m) { problems.push(`${where}: last step must run tools/ci/budget.sh`); continue; }
    const expr = m[1].trim();
    let budgets: unknown[];
    let k: RegExpMatchArray | null;
    if (/^\d+$/.test(expr)) budgets = [Number(expr)];
    else if ((k = expr.match(/^\$\{\{\s*fromJSON\(inputs\.([\w-]+)\)\.(\w+)\s*\}\}$/))) budgets = inputValues(f, k[1]).map((v) => json(v)[k![2]]);
    else if (/^\$\{\{\s*matrix\.budget\s*\}\}$/.test(expr)) {
      const include = job.strategy?.matrix?.include;
      const im = typeof include === "string" && include.match(/inputs\.([\w-]+)/);
      budgets = im ? inputValues(f, im[1]).flatMap((v) => json(v).map((x: any) => x.budget)) : (include ?? []).map((x: any) => x.budget);
    } else { problems.push(`${where}: budget ${expr} is neither a number nor a resolvable expression`); continue; }
    if (!budgets.length) problems.push(`${where}: no budget values found for ${expr}`);
    for (const b of budgets) {
      if (!Number.isInteger(b) || !((b as number) > 0)) problems.push(`${where}: budget ${b} is not a whole number of seconds`);
      else if (b > job["timeout-minutes"] * 60) problems.push(`${where}: budget ${b}s exceeds timeout-minutes ${job["timeout-minutes"]}`);
    }
  }
}
if (problems.length) { console.error(problems.join("\n")); process.exit(1); }
console.log("every job has a timeout and a budget within it");
