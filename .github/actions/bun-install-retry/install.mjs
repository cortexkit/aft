const maxAttempts = 3;
// A healthy install takes 2-5 s; a hung one never recovers, so retry early.
const defaultTimeoutMs = 60_000;
const timeoutMs = Number(process.env.AFT_TEST_BUN_INSTALL_TIMEOUT_MS ?? defaultTimeoutMs);
if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > defaultTimeoutMs) {
  throw new Error(`AFT_TEST_BUN_INSTALL_TIMEOUT_MS must be an integer from 1 to ${defaultTimeoutMs}`);
}

async function installAttempt() {
  const child = Bun.spawn(["bun", "install", "--frozen-lockfile"], {
    stdin: "ignore",
    stdout: "inherit",
    stderr: "inherit",
  });
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    // Force termination so a hung install cannot delay or overlap the retry.
    child.kill("SIGKILL");
  }, timeoutMs);
  try {
    const exitCode = await child.exited;
    if (timedOut) return `timed out after ${timeoutMs} ms`;
    if (child.signalCode) return `terminated by ${child.signalCode}`;
    return exitCode === 0 ? null : `exit code ${exitCode}`;
  } finally {
    clearTimeout(timer);
  }
}

for (let attempt = 1; attempt <= maxAttempts; attempt++) {
  const label = `bun install --frozen-lockfile (attempt ${attempt}/${maxAttempts})`;
  console.log(label);
  let failure;
  try {
    failure = await installAttempt();
  } catch (error) {
    failure = String(error);
  }
  if (failure === null) break;
  if (attempt < maxAttempts) {
    console.error(`${label} failed: ${failure}; retrying.`);
  } else {
    console.error(`${label} failed: ${failure}; no attempts remaining.`);
    process.exitCode = 1;
  }
}
