import { test } from "playwright/test";
import { appendFileSync } from "node:fs";
const say = (s: string) => appendFileSync(process.env.ORDER_LOG!, s + "\n");
test.describe.serial("chain", () => {
  test.beforeAll(() => say("chain beforeAll")); test.afterAll(() => say("chain afterAll"));
  test("s1", ({}, info) => say("s1 retry " + info.retry));
  test("s2", ({}, info) => { say("s2 retry " + info.retry); if (!info.retry) throw new Error("once") });
  test("s3", ({}, info) => say("s3 retry " + info.retry));
});
test("after chain", () => say("after chain"));
