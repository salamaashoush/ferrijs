import { test as base, expect } from "playwright/test";
import { appendFileSync } from "node:fs";
const say = (s: string) => appendFileSync(process.env.ORDER_LOG!, s + "\n");
const test = base.extend<{ late: number; auto: void }, { shared: number }>({
  late: async ({}, use) => { say("late up"); await use(1); say("late down"); },
  auto: [async ({}, use) => { say("auto up"); await use(); say("auto down"); }, { auto: true }],
  shared: [async ({}, use) => { say("shared up"); await use(2); say("shared down"); }, { scope: "worker" }],
});
test.describe("order", () => {
  test.beforeEach(() => say("beforeEach")); test.afterEach(() => say("afterEach"));
  test("fixture after hook", ({ late, shared }) => say("body " + late + shared));
});
test.describe("failing beforeEach", () => {
  test.beforeEach(() => { say("bad beforeEach"); throw new Error("no") });
  test.beforeEach(() => say("second beforeEach"));
  test.afterEach(({}, info) => say("afterEach " + info.status + " " + info.errors.length + " " + info.error?.message?.split("\n")[0]));
  test("never", () => say("NEVER"));
});
test.describe("failing beforeAll", () => {
  test.beforeAll(() => { say("bad beforeAll"); throw new Error("all") });
  test.afterAll(() => say("afterAll of failing beforeAll"));
  test("x1", () => say("NEVER x1")); test("x2", () => say("NEVER x2"));
});
test("timeout", async ({}, info) => { test.setTimeout(150); say("sleeping"); await new Promise(() => {}); });
test.describe("info", () => {
  test.afterEach(async ({}, info) => say(["info", info.status, info.errors.length, info.error?.message?.split("\n")[0], info.attachments.length, typeof info.testId, info.duration >= 0, typeof info.fn, info.titlePath.length].join(" ")));
  test("attaches", async ({}, info) => { await info.attach("a", { body: "x" }) });
  test("aggregate", () => { throw new AggregateError([new Error("l1"), new Error("l2")], "both") });
  test("soft", () => { expect.soft(1).toBe(2); expect.soft(3).toBe(4) });
});
