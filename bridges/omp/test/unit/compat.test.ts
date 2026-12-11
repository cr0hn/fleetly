import { expect, test } from "bun:test";
import { atLeast, checkCompat, checkContext, parseVersion } from "../../extension/compat.ts";

const pi = { on() {}, registerTool() {}, sendMessage() {}, getSessionName() {}, zod: { object() {} } };
const ctx = { isIdle() {}, setInterval() {}, clearTimer() {}, sessionManager: { getSessionId() {} }, ui: { notify() {} } };

test("version parsing and comparison", () => {
  expect(parseVersion("omp/19.4.10")).toEqual([19, 4, 10]);
  expect(parseVersion("garbage")).toBeUndefined();
  expect(atLeast([19, 4, 0], [19, 4, 0])).toBe(true);
  expect(atLeast([19, 3, 99], [19, 4, 0])).toBe(false);
  expect(atLeast([20, 0, 0], [19, 4, 0])).toBe(true);
});

test("compatible omp: no reason", () => {
  expect(checkCompat(pi, "omp/19.4.10")).toBeUndefined();
  expect(checkContext(ctx)).toBeUndefined();
});

test("old omp, unreadable version and missing API each give a reason", () => {
  expect(checkCompat(pi, "omp/19.3.0")).toMatch(/older than/);
  expect(checkCompat(pi, "")).toMatch(/cannot read/);
  expect(checkCompat({ ...pi, sendMessage: undefined }, "omp/19.4.10")).toMatch(/pi\.sendMessage/);
  expect(checkCompat({ ...pi, zod: undefined }, "omp/19.4.10")).toMatch(/pi\.zod/);
  expect(checkContext({ ...ctx, isIdle: undefined })).toMatch(/isIdle/);
  expect(checkContext({ ...ctx, sessionManager: {} })).toMatch(/getSessionId/);
});
