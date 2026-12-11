import { afterEach, beforeEach, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, readlinkSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// tools/quiet-host.sh: a timing probe reports a timing only when it had the host to itself.
const script = join(import.meta.dir, "..", "quiet-host.sh");
let dir = "";
let lock = "";
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "quiet-host-"));
  lock = join(dir, "timing.lock");
});
afterEach(() => rmSync(dir, { recursive: true, force: true }));

// A stand-in for tools/vcs-probes/layers.sh: logs when it ran, then prints a timing line.
const probe = (name: string, seconds = 1) =>
  `echo "${name} start" >> ${dir}/runs; sleep ${seconds}; echo "${name} end" >> ${dir}/runs; echo "create p50_ms=1.00"`;

function run(cmd: string, env: Record<string, string> = {}) {
  const child = Bun.spawn(["bash", script, "bash", "-c", cmd], {
    env: { ...process.env, JAVELIN_QUIET_LOCK: lock, JAVELIN_QUIET_MAX_LOAD: "100000", ...env },
    stdout: "pipe",
    stderr: "pipe",
  });
  return (async () => ({
    code: await child.exited,
    out: await new Response(child.stdout).text(),
    err: await new Response(child.stderr).text(),
  }))();
}

test("two probes started together: the second refuses and reports no timing", async () => {
  const [a, b] = await Promise.all([run(probe("a")), run(probe("b"))]);
  const [ok, refused] = a.code === 0 ? [a, b] : [b, a];
  expect(ok.code).toBe(0);
  expect(ok.out).toBe("create p50_ms=1.00\n");
  expect(refused.code).toBe(75);
  expect(refused.out).toBe("");
  expect(refused.err).toContain("host busy: another timing run");
  expect(existsSync(lock)).toBe(false);
});

test("with a wait, the second probe runs after the first, never beside it", async () => {
  const wait = { JAVELIN_QUIET_WAIT: "20" };
  const [a, b] = await Promise.all([run(probe("a"), wait), run(probe("b"), wait)]);
  expect([a.code, b.code]).toEqual([0, 0]);
  expect(a.out + b.out).toBe("create p50_ms=1.00\ncreate p50_ms=1.00\n");
  const runs = readFileSync(join(dir, "runs"), "utf8").trim().split("\n").map((l) => l.split(" "));
  expect(runs.map(([, event]) => event)).toEqual(["start", "end", "start", "end"]);
  expect(runs[0]![0]).toBe(runs[1]![0]);
});

test("a load average above the limit refuses before the probe runs", async () => {
  const r = await run(probe("a"), { JAVELIN_QUIET_MAX_LOAD: "-1" });
  expect(r.code).toBe(75);
  expect(r.out).toBe("");
  expect(r.err).toMatch(/host busy: load average [0-9.]+ is above -1/);
  expect(existsSync(join(dir, "runs"))).toBe(false);
  expect(existsSync(lock)).toBe(false);
});

test("a lock left by a process that is gone is cleared", async () => {
  const dead = Bun.spawnSync(["bash", "-c", "echo $$"]).stdout.toString().trim();
  symlinkSync(dead, lock);
  const r = await run(probe("a", 0));
  expect(r.code).toBe(0);
  expect(r.out).toBe("create p50_ms=1.00\n");
});

test("a probe that loses the lock mid-run reports no timing", async () => {
  const r = await run(`rm ${lock}; ln -s 1 ${lock}; echo "create p50_ms=1.00"`);
  expect(r.code).toBe(75);
  expect(r.out).toBe("");
  expect(r.err).toContain("lost");
  expect(readlinkSync(lock)).toBe("1");
});

test("the probe's exit status passes through", async () => {
  const r = await run("echo partial; exit 3");
  expect(r.code).toBe(3);
  expect(r.out).toBe("partial\n");
});
