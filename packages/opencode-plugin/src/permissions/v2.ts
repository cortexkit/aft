import type { AgentDomain } from "@opencode/plugin/effect/agent";
import type { PermissionDomain } from "@opencode/plugin/effect/permission";
import type { SessionDomain } from "@opencode/plugin/effect/session";
import { Cause, Effect } from "effect";

import type { V2ExecutionContext, V2PermissionRequest } from "../tools/definitions/v2.js";
import {
  type HostPermissionRule,
  type HostPermissionRuleSets,
  hostRule,
  hostRuleSetsRestrictBash,
  readHostPermissionRules,
} from "./bash-policy.js";
import { isTerminalTextRequest, terminalTextHasOwnRule } from "./terminal-text-request.js";
import {
  isUnreadableCommandRequest,
  keepsUnreadablePrompt,
  whileUnreadableCommandIsAsked,
} from "./unreadable.js";

type AssertInput = Parameters<PermissionDomain["assert"]>[0];
/** Rejecting a prompt without feedback ends the model's current step, not just the tool call. */
export class PermissionStepAbort extends Error {
  constructor(readonly original: unknown) {
    super("OpenCode ended the current step");
  }
}

/** The host evaluates rules and hooks before prompting only when approval is required. */
export interface V2PermissionHostContext {
  readonly permission: Pick<PermissionDomain, "assert">;
  readonly app?: { readonly version?: string };
  readonly agent?: Pick<AgentDomain, "get">;
  readonly session?: Pick<SessionDomain, "get">;
}

function nativeOpaqueShellGuard(version: string | undefined): boolean {
  // OpenCode v2.4.4, packages/core/src/managed-policy.ts:73-89, is the first
  // stable release that checks hidden shell commands against managed policy.
  if (typeof version !== "string") return false;
  const parsed = /^2\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:\+[\w.-]+)?$/.exec(version);
  return !!parsed && (Number(parsed[1]) > 4 || (Number(parsed[1]) === 4 && Number(parsed[2]) >= 4));
}

export async function v2HostPermissionRules(
  host: V2PermissionHostContext,
  context: Pick<V2ExecutionContext, "sessionID" | "agent">,
  signal: AbortSignal | undefined,
): Promise<HostPermissionRule[] | undefined> {
  const rules = await v2HostPermissionRuleSets(host, context, signal);
  return rules && [...rules.agent, ...rules.session];
}

async function v2HostPermissionRuleSets(
  host: V2PermissionHostContext,
  context: Pick<V2ExecutionContext, "sessionID" | "agent">,
  signal: AbortSignal | undefined,
): Promise<HostPermissionRuleSets | undefined> {
  if (!context.sessionID || !host.session?.get || !host.agent?.get) return undefined;
  const sessionID = context.sessionID as AssertInput["sessionID"];
  const sessions = host.session;
  const agents = host.agent;
  try {
    return await Effect.runPromise(
      Effect.gen(function* () {
        const session = yield* sessions.get({ sessionID });
        if (session?.id !== sessionID || !session.location?.directory) return undefined;
        const agentID = (context.agent as AssertInput["agent"]) ?? session.agent;
        if (!agentID) return undefined;
        const configured = yield* agents.get({
          agentID,
          location: {
            directory: session.location.directory,
            ...(session.location.workspaceID ? { workspace: session.location.workspaceID } : {}),
          },
        });
        const location = configured?.location;
        const workspaceID =
          location && "workspaceID" in location ? location.workspaceID : undefined;
        if (
          configured?.data?.id !== agentID ||
          location?.directory !== session.location.directory ||
          workspaceID !== session.location.workspaceID
        ) {
          return undefined;
        }
        const fromAgent = readHostPermissionRules(configured.data.permissions, 2);
        const fromSession = readHostPermissionRules(
          session.permissions === undefined ? [] : session.permissions,
          2,
        );
        return fromAgent && fromSession ? { agent: fromAgent, session: fromSession } : undefined;
      }).pipe(Effect.timeout("1 second")),
      { signal },
    );
  } catch {
    return undefined;
  }
}

function requiredContextID(
  context: V2ExecutionContext,
  key: "sessionID" | "messageID" | "id",
): string {
  const value = context[key];
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`V2 permission request requires context.${key}`);
  }
  return value;
}

/** Delegate every decision to OpenCode so permission hooks also see allow and deny. */
export async function requestPermission(
  host: V2PermissionHostContext,
  request: V2PermissionRequest,
  context: V2ExecutionContext,
  signal?: AbortSignal,
): Promise<void> {
  const sessionID = requiredContextID(context, "sessionID") as AssertInput["sessionID"];
  const messageID = requiredContextID(context, "messageID");
  const callID = requiredContextID(context, "id");
  const agent = context.agent as AssertInput["agent"];
  const unreadable = isUnreadableCommandRequest(request);
  const terminalText = isTerminalTextRequest(request);
  const canUseNativeGuard = nativeOpaqueShellGuard(host.app?.version);
  const rules =
    terminalText || (unreadable && !keepsUnreadablePrompt(request) && canUseNativeGuard)
      ? await v2HostPermissionRuleSets(host, context, signal)
      : undefined;
  const allowOnly = rules !== undefined && !hostRuleSetsRestrictBash(rules, 2);
  // Without rules that restrict shell commands, text for a terminal needs no
  // question. An organization's managed policy can also restrict them, and
  // these rules don't show it. A host that checks that policy itself for
  // unreadable commands gets the request, and asks only if the policy needs it.
  if (terminalText && allowOnly && !canUseNativeGuard) return;
  const useNativeGuard = allowOnly && canUseNativeGuard;
  let alwaysAsk = unreadable && !useNativeGuard;
  let save = [...request.always];
  if (terminalText) {
    const [resource = ""] = request.patterns;
    const rule =
      rules && hostRule([...rules.agent, ...rules.session], request.permission, resource);
    // Ask although a general rule, such as one for `*`, allows the text. The
    // host doesn't tell a saved answer from such a rule, so offer to save one
    // only when the configured rules ask.
    alwaysAsk =
      !allowOnly && (!rules || (rule?.effect === "allow" && !terminalTextHasOwnRule(rule)));
    if (alwaysAsk || allowOnly) save = [];
  }
  // The host checks for a string, not its contents. Use a marker without
  // introducing any new permission-dialog wording.
  const metadata = useNativeGuard
    ? {
        ...request.metadata,
        reason: typeof request.metadata.reason === "string" ? request.metadata.reason : "",
      }
    : request.metadata;
  const assert = () =>
    Effect.runPromiseExit(
      host.permission.assert({
        sessionID,
        ...(agent ? { agent } : {}),
        action: request.permission,
        resources:
          request.permission === "read"
            ? request.patterns.map((path) => path.replaceAll("\\", "/"))
            : [...request.patterns],
        save,
        ...(Object.keys(metadata).length ? { metadata: { ...metadata } } : {}),
        source: { type: "tool", messageID, id: callID },
      }),
      { signal },
    );
  const result = alwaysAsk
    ? await whileUnreadableCommandIsAsked(
        messageID,
        callID,
        assert,
        terminalText ? request.patterns[0] : undefined,
      )
    : await assert();
  if (result._tag === "Failure") {
    const error = Cause.squash(result.cause);
    if (
      typeof error === "object" &&
      error !== null &&
      "_tag" in error &&
      error._tag === "Tool.Error"
    ) {
      throw error;
    }
    throw new PermissionStepAbort(error);
  }
}
