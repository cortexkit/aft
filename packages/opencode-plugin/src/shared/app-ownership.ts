import { getOpenCodeConfigRoot, readOwnApp } from "@cortexkit/aft-bridge";

export function readOpenCode2Ownership() {
  const settingsDir = process.env.OPENCODE_CONFIG_DIR || getOpenCodeConfigRoot();
  return readOwnApp("opencode2", settingsDir, Date.now());
}
