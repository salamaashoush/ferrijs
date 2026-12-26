import { test, expect } from "playwright/test";
import { appendFileSync } from "node:fs";
const say = (s: string) => appendFileSync(process.env.ORDER_LOG!, s + "\n");
test.beforeAll(() => say("file beforeAll")); test.afterAll(() => say("file afterAll"));
test.beforeEach(() => say("file beforeEach")); test.afterEach(() => say("file afterEach"));
test("one", () => say("one"));
test.describe("outer", () => {
  test.beforeAll(() => say("outer beforeAll")); test.afterAll(() => say("outer afterAll"));
  test("two", () => say("two"));
  test.describe("inner", () => {
    test.beforeAll(() => say("inner beforeAll")); test.afterAll(() => say("inner afterAll"));
    test.beforeEach(() => say("inner beforeEach"));
    test("three", () => say("three"));
  });
  test("four", () => say("four"));
});
test("five", () => say("five"));
