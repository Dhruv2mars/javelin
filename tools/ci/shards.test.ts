import { expect, test } from "bun:test";
import { filterset, junitTests, listed, plan } from "./shards";

const list = { "rust-suites": {
  "a::x": { testcases: { t1: { ignored: false }, t2: { ignored: false }, slow: { ignored: true } } },
  "b": { testcases: [{ name: "m::u", ignored: false }, { name: "m::v", ignored: false }] },
} };

test("listed skips ignored tests and handles both list shapes", () => {
  expect(listed(list)).toEqual(["a::x t1", "a::x t2", "b m::u", "b m::v"]);
});

test("plan partitions every test exactly once and balances by time", () => {
  const tests = listed(list);
  const p = plan(tests, { "a::x t1": 10, "a::x t2": 1, "b m::u": 5, "b m::v": 5 }, 2);
  expect(p.shards.flatMap((s) => s.tests).toSorted()).toEqual(tests);
  expect(Math.max(...p.shards.map((s) => s.seconds))).toBeLessThanOrEqual(11);
});

test("filterset names whole binaries and split tests exactly", () => {
  const p = plan(listed(list), { "a::x t1": 100, "a::x t2": 1, "b m::u": 1, "b m::v": 1 }, 2);
  const all = p.shards.map(filterset).join(" | ");
  expect(all).toContain("test(=t1)");
  expect(all).toContain("binary_id(=b)");
});

test("junit parsing reads classname, name, time and failures", () => {
  const xml = '<testsuite><testcase name="t1" classname="a::x" time="1.5"/><testcase name="t2" classname="a::x" time="2"><failure/></testcase></testsuite>';
  expect(junitTests(xml)).toEqual([{ id: "a::x t1", seconds: 1.5, ok: true }, { id: "a::x t2", seconds: 2, ok: false }]);
});
