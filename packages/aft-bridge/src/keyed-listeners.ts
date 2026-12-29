/** Callbacks that wait for news about one key, such as a task or a session. */
export class KeyedListeners {
  private readonly byKey = new Map<string, Set<() => void>>();

  /** Register `listener` for `key`. Call the returned function to remove it. */
  add(key: string, listener: () => void): () => void {
    const listeners = this.byKey.get(key) ?? new Set<() => void>();
    listeners.add(listener);
    this.byKey.set(key, listeners);
    return () => {
      // A second call must not drop a newer set of the same key.
      if (listeners.delete(listener) && listeners.size === 0) this.byKey.delete(key);
    };
  }

  notify(key: string): void {
    for (const listener of [...(this.byKey.get(key) ?? [])]) listener();
  }
}
