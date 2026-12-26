const MAX_MESSAGES = 4096;
const MAX_LAUNCHES = 1000;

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
  private readonly launches = new Map<string, { parentID: string; messageID: string }>();

  private key(sessionID: string, messageID: string): string {
    return `${sessionID}\0${messageID}`;
  }

  message(sessionID: string, messageID: string, seq: number): void {
    remember(this.messages, this.key(sessionID, messageID), { sessionID, seq }, MAX_MESSAGES);
  }

  launched(childID: string, parentID: string, messageID: string): void {
    remember(this.launches, childID, { parentID, messageID }, MAX_LAUNCHES);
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
  }

  reverted(parentID: string, boundaryID: string, committed: boolean): string[] {
    const boundary = this.messages.get(this.key(parentID, boundaryID));
    if (!boundary) return [];
    const children: string[] = [];
    // The host cuts at the stored message sequence, including the boundary.
    // IDs need not be in transcript order (a prompt can be queued before delivery).
    for (const [childID, launch] of this.launches) {
      if (launch.parentID !== parentID) continue;
      const position = this.messages.get(this.key(parentID, launch.messageID));
      if (position && position.seq >= boundary.seq) {
        children.push(childID);
        this.forget(childID);
      }
    }
    if (committed) {
      for (const [key, message] of this.messages) {
        if (message.sessionID === parentID && message.seq >= boundary.seq)
          this.messages.delete(key);
      }
    }
    return children;
  }
}
