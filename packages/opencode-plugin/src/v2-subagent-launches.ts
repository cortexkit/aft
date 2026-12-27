const MAX_MESSAGES = 4096;
const MAX_LAUNCHES = 1000;
const MAX_SILENCED_TASKS = 4096;

function remember<K, V>(map: Map<K, V>, key: K, value: V, limit: number): void {
  map.delete(key);
  map.set(key, value);
  if (map.size > limit) {
    const oldest = map.keys().next();
    if (!oldest.done) map.delete(oldest.value);
  }
}

/** Only launches and message positions observed in this Location's lifetime are known. */
export class V2SubagentLaunches {
  private readonly messages = new Map<string, { sessionID: string; seq: number }>();
  private readonly launches = new Map<
    string,
    { parentID: string; messageID: string; staged: boolean }
  >();
  private readonly silencedTasks = new Map<string, string>();

  private key(sessionID: string, messageID: string): string {
    return `${sessionID}\0${messageID}`;
  }

  message(sessionID: string, messageID: string, seq: number): void {
    remember(this.messages, this.key(sessionID, messageID), { sessionID, seq }, MAX_MESSAGES);
  }

  launched(childID: string, parentID: string, messageID: string): void {
    remember(this.launches, childID, { parentID, messageID, staged: false }, MAX_LAUNCHES);
  }

  staged(childID: string): boolean {
    return this.launches.get(childID)?.staged === true;
  }

  silence(childID: string, taskID: string): void {
    remember(this.silencedTasks, this.key(childID, taskID), childID, MAX_SILENCED_TASKS);
  }

  silenced(childID: string, taskID: string): boolean {
    return this.silencedTasks.has(this.key(childID, taskID));
  }

  forget(childID: string): void {
    this.launches.delete(childID);
  }

  deleted(sessionID: string): void {
    this.forget(sessionID);
    for (const [childID, launch] of this.launches) {
      if (launch.parentID === sessionID) this.forget(childID);
    }
    for (const [key, message] of this.messages) {
      if (message.sessionID === sessionID) this.messages.delete(key);
    }
    for (const [key, childID] of this.silencedTasks) {
      if (childID === sessionID) this.silencedTasks.delete(key);
    }
  }

  revert(parentID: string, boundaryID: string | undefined, committed: boolean) {
    const boundary = boundaryID && this.messages.get(this.key(parentID, boundaryID));
    const released: string[] = [];
    const finalized: string[] = [];
    // The host cuts at the stored message sequence, including the boundary.
    // IDs need not be in transcript order (a prompt can be queued before delivery).
    for (const [childID, launch] of this.launches) {
      if (launch.parentID !== parentID) continue;
      const position = this.messages.get(this.key(parentID, launch.messageID));
      // The stage may still be known even when its old message position has
      // fallen out of the bounded history by the time the host commits it.
      const affected =
        !!boundaryID && (boundary && position ? position.seq >= boundary.seq : launch.staged);
      if (committed && affected) {
        finalized.push(childID);
        this.forget(childID);
        continue;
      }
      if (launch.staged && !affected) released.push(childID);
      launch.staged = affected;
    }
    if (committed && boundary) {
      for (const [key, message] of this.messages) {
        if (message.sessionID === parentID && message.seq >= boundary.seq)
          this.messages.delete(key);
      }
    }
    return { released, finalized };
  }
}
