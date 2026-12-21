/** A minimal observable store, shaped for React's `useSyncExternalStore`. */
export interface Store<T> {
  get(): T;
  set(next: T): void;
  update(fn: (current: T) => T): void;
  subscribe(listener: () => void): () => void;
}

export function createStore<T>(initial: T): Store<T> {
  let state = initial;
  const listeners = new Set<() => void>();
  const store: Store<T> = {
    get: () => state,
    set(next) {
      if (Object.is(next, state)) return; // an unchanged state wakes nobody
      state = next;
      for (const l of [...listeners]) l();
    },
    update(fn) {
      store.set(fn(state));
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
  return store;
}

/**
 * A `subscribe` that tells its listener at most once per `delayMs`.
 *
 * Replaying a long history changes the store thousands of times. Rendering the
 * whole transcript for each change falls so far behind that panes loaded later
 * sit on "Loading conversation" for minutes. Only the notification waits:
 * `get()` is always current.
 */
export function coalescedSubscribe(
  subscribe: Store<unknown>["subscribe"],
  delayMs = 32,
): Store<unknown>["subscribe"] {
  return (listener) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const unsubscribe = subscribe(() => {
      timer ??= setTimeout(() => {
        timer = undefined;
        listener();
      }, delayMs);
    });
    return () => {
      clearTimeout(timer);
      unsubscribe();
    };
  };
}
