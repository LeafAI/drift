import { expect, test } from "bun:test";

import { coalescedSubscribe, createStore } from "./store";

test("a burst of changes reaches the listener once, with the latest state", async () => {
  const store = createStore(0);
  const seen: number[] = [];
  coalescedSubscribe(store.subscribe, 5)(() => seen.push(store.get()));
  for (let i = 1; i <= 1000; i++) store.set(i);
  expect(store.get()).toBe(1000);
  expect(seen).toEqual([]);
  await Bun.sleep(50);
  expect(seen).toEqual([1000]);
  store.set(1001);
  await Bun.sleep(50);
  expect(seen).toEqual([1000, 1001]);
});

test("unsubscribing drops a pending notification", async () => {
  const store = createStore(0);
  let calls = 0;
  const unsubscribe = coalescedSubscribe(store.subscribe, 5)(() => calls++);
  store.set(1);
  unsubscribe();
  await Bun.sleep(50);
  expect(calls).toBe(0);
});
