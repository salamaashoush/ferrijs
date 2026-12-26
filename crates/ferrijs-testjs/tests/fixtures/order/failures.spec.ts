import { test as base, expect } from "playwright/test";
import { appendFileSync } from "node:fs";
const say = (s: string) => appendFileSync(process.env.ORDER_LOG!, s + "\n");
const test = base.extend<{ breaks: number; leaves: number }, { house: number }>({
  breaks: async ({}, use) => { throw new Error("setup broke"); },
  leaves: async ({}, use, info) => { await use(1); say("leaves sees " + info.status); throw new Error("teardown broke"); },
  house: [async ({}, use) => { say("house up"); await use(1); say("house down"); }, { scope: "worker" }],
});
const tell = (info: any) => say([info.title, info.status, info.expectedStatus, info.errors.length, info.errors.map((e: any) => (e.message ?? "value " + e.value).split("\n")[0]).join("|")].join(" / "));
test.describe("broken", () => {
  test.describe.configure({ retries: 0 });
  test.afterEach(({}, info) => tell(info));
  test("fixture breaks", ({ breaks }) => say("NEVER"));
  test("teardown breaks", ({ leaves }) => say("body"));
  test("aborts", async () => { test.abort("stop"); say("NEVER"); });
  test("throws in a timer", async () => { setTimeout(() => { throw new Error("nobody caught") }, 5); await new Promise((r) => setTimeout(r, 300)); });
  test("rejects unheard", async () => { Promise.reject(new Error("nobody heard")); await new Promise((r) => setTimeout(r, 300)); });
  test("nested aggregate", () => { throw new AggregateError([new AggregateError([new Error("deep")], "inner"), new TypeError("flat")], "outer") });
  test("soft then hard", () => { expect.soft(1).toBe(2); throw new RangeError("hard") });
  test("fails as told", () => { test.fail(); throw new Error("told") });
});
test.describe("afterEach breaks", () => {
  test.describe.configure({ retries: 0 });
  test.afterEach(() => { say("last"); });
  test.afterEach(() => { say("middle"); throw new Error("middle broke") });
  test.afterEach(({}, info) => { say("first"); tell(info) });
  test("fine", () => say("fine"));
});
test.describe("hook skips", () => {
  test.beforeEach(() => { say("before 1"); test.skip(true, "no") });
  test.beforeEach(() => say("NEVER before 2"));
  test.afterEach(({}, info) => { say("after skip"); tell(info) });
  test("skipped by hook", () => say("NEVER"));
});
test.describe("beforeAll sees", () => {
  test.beforeAll(({ house }, info) => { say("beforeAll of " + info.title + " " + house) });
  test.afterAll(({}, info) => { say("afterAll of " + info.title) });
  test("first", () => say("first")); test("second", () => say("second"));
});
