import { access, readFile, readdir } from "node:fs/promises";
import { dirname, join } from "node:path";

import {
  assertV1HostEditFamilyGate,
  loadHostCliContract,
  loadHostProviderConfigContract,
  loadHostSchemaRejectionContract,
  loadV1HostEditFamilyGateContract,
  loadV1HostProviderConfigContract,
} from "./contracts.js";
import { fail } from "./errors.js";
import { DOCUMENT_ERRORS_SURFACE_ID, expectedDocumentErrorsEnd } from "./document-errors-t6.js";
import { expectedIgnoredEntriesDisclosure, IGNORED_ENTRIES_SURFACE_ID } from "./ignored-entries-t6.js";
import { readPermissionAskInventory, validatePermissionInventory } from "./inventory.js";
import { readPinnedV1HostVersion } from "./pin.js";
import { projectedField, TRUNCATION_TRAILER_PATTERN } from "./projection.js";
import type {
  HarnessValidationContext,
  ScenarioDefinition,
  ToolCallPlan,
  Trajectory,
} from "./types.js";
import { TRAJECTORIES } from "./types.js";
import { asRecord, readJson } from "./util.js";

export type MatrixClassification = "applicable" | `expected_fail:${string}` | `n/a:${string}`;

/**
 * Something a row says is not part of its verdict, and why.
 *
 * This is not an expected-failure label. A label claims the row fails, so a
 * row that passes with one is reported as a failure; an exclusion claims
 * nothing about what happens, it only takes one named thing out of the
 * judgement. Everything else the row checks still decides pass or fail.
 */
export interface VerdictExclusion {
  /** What is left out. Only the subjects below can be named. */
  subject: string;
  /** The upstream report the exclusion rests on, when it rests on a defect. */
  issue?: string;
  /**
   * The captured observation of the host's own code the exclusion rests on,
   * when the behaviour is deliberate rather than a defect. There is no report
   * to follow for something the host means to do, so the citation is the
   * source that does it, held against the pinned binary on every run.
   */
  host_source?: string;
  /** Why leaving it out does not change what the row measures. */
  reason: string;
}

/**
 * What kind of evidence a subject's exclusion has to carry.
 *
 * A defect is followed through the report that tracks it, and the exclusion
 * ends when the report does. Deliberate host behaviour has no such report, so
 * naming one would be a fiction; what a reader needs there is the host code
 * that decides it, which is why `host_source` points at a captured observation
 * the run re-checks against the pinned executable.
 */
export type VerdictExclusionBasis = "upstream_issue" | "host_source";

export interface VerdictExclusionSubject {
  /** The trajectories whose run knows how to leave this subject out. */
  trajectories: readonly Trajectory[];
  basis: VerdictExclusionBasis;
}

/**
 * Every subject a row may exclude, the trajectories where the harness knows
 * how to leave it out, and the evidence it has to rest on.
 *
 * A row cannot invent an exclusion: naming anything absent from this table, or
 * naming one of these on a trajectory that does not apply it, fails
 * validation. That keeps an exclusion from widening into a blanket excuse for
 * whatever a row happens to fail on.
 */
export const VERDICT_EXCLUSION_SUBJECTS: Readonly<Record<string, VerdictExclusionSubject>> = {
  v1_host_process_exit: { trajectories: ["T7"], basis: "upstream_issue" },
  v1_host_edit_family_gate: { trajectories: ["T7"], basis: "host_source" },
};

/** What the row cites for an exclusion, for the report line. */
export function verdictExclusionBasis(exclusion: VerdictExclusion): string {
  return exclusion.issue ?? exclusion.host_source ?? "";
}

export interface MatrixRow {
  tool: string;
  trajectories: Record<Trajectory, MatrixClassification>;
  /** Absent on the rows that judge everything, which is nearly all of them. */
  verdict_exclusions?: Partial<Record<Trajectory, VerdictExclusion>>;
}

export interface ApplicabilityMatrix {
  schema_version: 1;
  platform: string;
  rows: MatrixRow[];
}

export interface ListSurface {
  id: string;
  command: string;
  mode: string;
  list_id: string;
  owner: string;
  unit: string;
  narrow: string[];
  reasons: string[];
  requires?: string | null;
}

export interface ParityAllowlistEntry {
  scenario: string;
  tool: string;
  field: string;
  reason: string;
}

export interface ValidatedInputs {
  context: HarnessValidationContext;
  matrix?: ApplicabilityMatrix;
  inventory: string[];
  mutatingTools: Set<string>;
  surfaces: ListSurface[];
  requiredCheckStatus: "MET" | "NOT MET (advisory only)";
  parityAllowlist: ParityAllowlistEntry[];
}

const TEST_REMOVE_MUTATING = "AFT_OPENCODE2_TEST_REMOVE_MUTATING_TOOL";
const TEST_EVIDENCE = "AFT_OPENCODE2_TEST_NON_MUTATING_EVIDENCE";

// Tools that need at least one of several arguments. Their schemas cannot say
// so (hoisted schemas are one flat object without anyOf unions), so `required`
// is empty while the tool still refuses a call naming none of them; their T2
// row keeps a missing_target subcase. Names are the matrix's canonical names.
const TOOLS_REQUIRING_ONE_OF: ReadonlySet<string> = new Set(["search"]);

export const V2_SCHEMA_PROJECTION_EXCLUSIONS = {
  // bash_watch's waiting loop lives in the OpenCode and Pi plugins, not in the
  // module, so the subc tool-schema artifact never carries it. The other bash
  // companions (bash_status, bash_kill, bash_write) are in the module catalog.
  projection_only: ["bash_watch"],
  schema_only: ["powershell"],
} as const;

function canonicalToolName(name: string): string {
  const aliases: Record<string, string> = {
    aft_delete: "delete",
    aft_move: "move",
    aft_safety: "safety",
    aft_callgraph: "callgraph",
    aft_conflicts: "conflicts",
    aft_inspect: "inspect",
    aft_outline: "outline",
    aft_search: "search",
    aft_zoom: "zoom",
  };
  return aliases[name] ?? name;
}

function parseClassification(value: unknown, label: string): MatrixClassification {
  const classification =
    typeof value === "string"
      ? value
      : typeof asRecord(value)?.classification === "string"
        ? (asRecord(value)?.classification as string)
        : undefined;
  if (
    !classification ||
    (classification !== "applicable" &&
      !classification.startsWith("n/a:") &&
      !classification.startsWith("expected_fail:"))
  ) {
    fail("matrix_invalid", `${label}: invalid classification ${String(classification)}`);
  }
  if (
    (classification.startsWith("n/a:") || classification.startsWith("expected_fail:")) &&
    !classification.split(":")[1]
  ) {
    fail("matrix_invalid", `${label}: classification needs a reason or issue`);
  }
  return classification as MatrixClassification;
}

function parseVerdictExclusions(
  raw: unknown,
  tool: string,
  trajectories: Record<Trajectory, MatrixClassification>,
): Partial<Record<Trajectory, VerdictExclusion>> {
  if (raw === undefined) return {};
  const record = asRecord(raw);
  if (!record) fail("matrix_invalid", `${tool}: verdict_exclusions must be an object`);
  const exclusions: Partial<Record<Trajectory, VerdictExclusion>> = {};
  for (const [key, value] of Object.entries(record)) {
    const trajectory = TRAJECTORIES.find((candidate) => candidate === key);
    if (!trajectory) {
      fail("matrix_invalid", `${tool}: verdict_exclusions names no trajectory called ${key}`);
    }
    const label = `${tool}/${trajectory}`;
    const entry = asRecord(value);
    if (
      typeof entry?.subject !== "string" ||
      typeof entry.reason !== "string" ||
      entry.reason.trim().length === 0
    ) {
      fail("matrix_invalid", `${label}: a verdict exclusion needs a subject and a reason`);
    }
    const subject = VERDICT_EXCLUSION_SUBJECTS[entry.subject];
    if (!subject) {
      fail("matrix_invalid", `${label}: the harness excludes nothing called ${entry.subject}`);
    }
    if (!subject.trajectories.includes(trajectory)) {
      fail(
        "matrix_invalid",
        `${label}: ${entry.subject} is only excluded on ${subject.trajectories.join(",")}`,
      );
    }
    if (subject.basis === "upstream_issue") {
      if (entry.host_source !== undefined) {
        fail(
          "matrix_invalid",
          `${label}: ${entry.subject} rests on an upstream issue, not host source`,
        );
      }
      // The issue is what a reader follows to check the exclusion is still the
      // right call, so it has to name one report rather than a project page.
      if (typeof entry.issue !== "string" || !/^https:\/\/\S+\/\d+$/.test(entry.issue)) {
        fail("matrix_invalid", `${label}: a verdict exclusion needs the upstream issue it rests on`);
      }
    } else {
      if (entry.issue !== undefined) {
        fail(
          "matrix_invalid",
          `${label}: ${entry.subject} rests on host source, not an upstream issue`,
        );
      }
      // Deliberate host behaviour has no report to follow, so the row cites the
      // captured host source instead and the run holds that capture against the
      // pinned executable.
      if (typeof entry.host_source !== "string" || entry.host_source.trim().length === 0) {
        fail(
          "matrix_invalid",
          `${label}: a verdict exclusion needs the captured host source it rests on`,
        );
      }
    }
    if (trajectories[trajectory] !== "applicable") {
      fail("matrix_invalid", `${label}: only an applicable row excludes part of its verdict`);
    }
    exclusions[trajectory] = {
      subject: entry.subject,
      ...(typeof entry.issue === "string" ? { issue: entry.issue } : {}),
      ...(typeof entry.host_source === "string" ? { host_source: entry.host_source } : {}),
      reason: entry.reason,
    };
  }
  return exclusions;
}

function parseMatrix(value: unknown): ApplicabilityMatrix {
  const record = asRecord(value);
  if (record?.schema_version !== 1 || typeof record.platform !== "string") {
    fail("matrix_invalid", "applicability matrix schema or platform is invalid");
  }
  const rawRows = record.rows;
  const rows: MatrixRow[] = [];
  if (Array.isArray(rawRows)) {
    for (const raw of rawRows) {
      const row = asRecord(raw);
      const trajectories = asRecord(row?.trajectories);
      if (typeof row?.tool !== "string" || !trajectories)
        fail("matrix_invalid", "matrix row is invalid");
      const classifications = Object.fromEntries(
        TRAJECTORIES.map((trajectory) => [
          trajectory,
          parseClassification(trajectories[trajectory], `${row.tool}/${trajectory}`),
        ]),
      ) as Record<Trajectory, MatrixClassification>;
      rows.push({
        tool: row.tool,
        trajectories: classifications,
        verdict_exclusions: parseVerdictExclusions(
          row.verdict_exclusions,
          row.tool,
          classifications,
        ),
      });
    }
  } else {
    const rowMap = asRecord(rawRows);
    if (!rowMap) fail("matrix_invalid", "matrix rows must be an array or object");
    for (const [tool, raw] of Object.entries(rowMap)) {
      const trajectories = asRecord(asRecord(raw)?.trajectories ?? raw);
      if (!trajectories) fail("matrix_invalid", `${tool}: matrix row is invalid`);
      const classifications = Object.fromEntries(
        TRAJECTORIES.map((trajectory) => [
          trajectory,
          parseClassification(trajectories[trajectory], `${tool}/${trajectory}`),
        ]),
      ) as Record<Trajectory, MatrixClassification>;
      rows.push({
        tool,
        trajectories: classifications,
        verdict_exclusions: parseVerdictExclusions(
          asRecord(raw)?.verdict_exclusions,
          tool,
          classifications,
        ),
      });
    }
  }
  return { schema_version: 1, platform: record.platform, rows };
}

/**
 * The exclusion a row declares for one of its trajectories, if any.
 */
export function verdictExclusionFor(
  matrix: ApplicabilityMatrix,
  tool: string,
  trajectory: Trajectory,
): VerdictExclusion | undefined {
  return matrix.rows.find((row) => row.tool === tool)?.verdict_exclusions?.[trajectory];
}

/** The scenarios whose own row takes one named subject out of the verdict. */
export function scenariosExcluding(
  matrix: ApplicabilityMatrix,
  scenarios: readonly ScenarioDefinition[],
  subject: string,
): ScenarioDefinition[] {
  return scenarios.filter(
    (scenario) =>
      verdictExclusionFor(matrix, scenario.tool, scenario.trajectory)?.subject === subject,
  );
}

async function firstExisting(paths: string[]): Promise<string | undefined> {
  for (const path of paths) {
    if (
      await access(path)
        .then(() => true)
        .catch(() => false)
    )
      return path;
  }
  return undefined;
}

export async function loadApplicabilityMatrix(
  matrixRoot: string,
  required = true,
): Promise<ApplicabilityMatrix | undefined> {
  const path = await firstExisting([
    join(matrixRoot, "applicability.json"),
    join(matrixRoot, "matrix.json"),
  ]);
  if (!path) {
    if (required) fail("matrix_absent", `applicability matrix missing under ${matrixRoot}`);
    return undefined;
  }
  return parseMatrix(await readJson(path));
}

/**
 * Hold every tool slice's own copy of its row to the central matrix.
 *
 * Each `scenarios/<slice>/matrix.json` repeats the row its slice owns, and the
 * run reads only the central file. Without this the two can disagree, and the
 * copy a slice owner reads would say something the run never acts on — which
 * matters most for a row that excludes part of its verdict, because the reason
 * for the exclusion is written where the slice owner looks.
 */
async function validateSliceMatrices(
  scenarioRoot: string,
  matrix: ApplicabilityMatrix,
): Promise<void> {
  const entries = await readdir(scenarioRoot, { withFileTypes: true }).catch(() => []);
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const path = join(scenarioRoot, entry.name, "matrix.json");
    const value = await readJson(path).catch(() => undefined);
    if (value === undefined) continue;
    for (const slice of parseMatrix(value).rows) {
      const central = matrix.rows.find((row) => row.tool === slice.tool);
      if (!central) {
        fail("matrix_invalid", `${path}: names ${slice.tool}, which the central matrix does not`);
      }
      if (JSON.stringify(slice.trajectories) !== JSON.stringify(central.trajectories)) {
        fail("matrix_invalid", `${path}: ${slice.tool} row disagrees with the central matrix`, {
          slice: slice.trajectories,
          central: central.trajectories,
        });
      }
      if (
        JSON.stringify(slice.verdict_exclusions ?? {}) !==
        JSON.stringify(central.verdict_exclusions ?? {})
      ) {
        fail(
          "matrix_invalid",
          `${path}: ${slice.tool} verdict exclusions disagree with the central matrix`,
          { slice: slice.verdict_exclusions, central: central.verdict_exclusions },
        );
      }
    }
  }
}

export async function loadToolSchemas(
  repoRoot: string,
): Promise<Record<string, Record<string, unknown>>> {
  const path = join(repoRoot, "crates", "aft-subc", "src", "subc_tool_schemas.json");
  const record = asRecord(await readJson(path));
  if (!record) fail("matrix_invalid", "tool schema artifact is invalid", { path }, true);
  return record as Record<string, Record<string, unknown>>;
}

export function deriveV2HarnessProjection(
  scenarios: readonly ScenarioDefinition[],
  platform: NodeJS.Platform,
): string[] {
  const projection = new Set(scenarios.map((scenario) => canonicalToolName(scenario.tool)));
  if (platform !== "win32") projection.delete("powershell");
  return [...projection].sort();
}

/// The V2 projection derived from the committed schema artifact alone: every
/// direct schema key plus the projection-only decomposed bash tools, minus the
/// platform-absent keys. An observation-only run (one tool's scenarios during
/// debugging) validates against this so a scenario subset is never read as
/// inventory drift; a full run derives the projection from the scenarios so
/// that a tool with no scenarios is drift.
export function deriveSchemaProjection(
  schemas: Record<string, Record<string, unknown>>,
  platform: NodeJS.Platform,
): string[] {
  const projection = new Set(Object.keys(schemas).map(canonicalToolName));
  for (const tool of V2_SCHEMA_PROJECTION_EXCLUSIONS.projection_only) projection.add(tool);
  for (const tool of V2_SCHEMA_PROJECTION_EXCLUSIONS.schema_only) projection.delete(tool);
  if (platform === "win32") projection.add("powershell");
  return [...projection].sort();
}

function difference(left: ReadonlySet<string>, right: ReadonlySet<string>): string[] {
  return [...left].filter((tool) => !right.has(tool)).sort();
}

function assertExactExclusions(label: string, actual: string[], expected: readonly string[]): void {
  if (JSON.stringify(actual) !== JSON.stringify([...expected].sort())) {
    fail("matrix_invalid", `${label} do not match the explicit exclusion table`, {
      actual,
      expected,
    });
  }
}

function inventoryFromProjection(
  schemas: Record<string, Record<string, unknown>>,
  projectedTools: readonly string[],
): string[] {
  const schemaInventory = new Set(Object.keys(schemas).map(canonicalToolName));
  const projection = new Set(projectedTools.map(canonicalToolName));
  assertExactExclusions(
    "projection-only tools",
    difference(projection, schemaInventory),
    V2_SCHEMA_PROJECTION_EXCLUSIONS.projection_only,
  );
  assertExactExclusions(
    "schema-only tools",
    difference(schemaInventory, projection),
    V2_SCHEMA_PROJECTION_EXCLUSIONS.schema_only,
  );
  return [...new Set([...projection, ...V2_SCHEMA_PROJECTION_EXCLUSIONS.schema_only])].sort();
}

export function validateInventory(
  matrix: ApplicabilityMatrix,
  schemas: Record<string, Record<string, unknown>>,
  platform: NodeJS.Platform,
  projectedTools: readonly string[],
): string[] {
  const inventory = inventoryFromProjection(schemas, projectedTools);
  const rows = new Map<string, MatrixRow>();
  for (const row of matrix.rows) {
    if (rows.has(row.tool)) fail("matrix_invalid", `duplicate matrix row: ${row.tool}`);
    rows.set(row.tool, row);
  }
  for (const tool of inventory) {
    if (!rows.has(tool)) fail("matrix_invalid", `tool missing matrix row: ${tool}`);
  }
  for (const tool of rows.keys()) {
    if (!inventory.includes(tool)) fail("matrix_invalid", `matrix row names removed tool: ${tool}`);
  }
  if (platform === "linux") {
    const powershell = rows.get("powershell");
    for (const trajectory of TRAJECTORIES) {
      if (powershell?.trajectories[trajectory] !== "n/a:platform") {
        fail("matrix_invalid", `powershell/${trajectory} must be n/a:platform on Linux`);
      }
    }
  }
  return inventory;
}

function validateScenarioRows(
  matrix: ApplicabilityMatrix,
  scenarios: readonly ScenarioDefinition[],
  schemas: Record<string, Record<string, unknown>>,
  observationOnly = false,
): void {
  // An observation-only run carries one tool's scenarios; only the rows of
  // tools present in that set are checked for coverage. A full run checks
  // every row, so an applicable row with no scenario is drift.
  const coveredTools = new Set(scenarios.map((scenario) => scenario.tool));
  const byParent = new Map<string, ScenarioDefinition[]>();
  for (const scenario of scenarios) {
    const key = `${scenario.tool}/${scenario.trajectory}`;
    byParent.set(key, [...(byParent.get(key) ?? []), scenario]);
  }
  for (const row of matrix.rows) {
    if (observationOnly && !coveredTools.has(row.tool)) continue;
    for (const trajectory of TRAJECTORIES) {
      const key = `${row.tool}/${trajectory}`;
      const classification = row.trajectories[trajectory];
      const fixtures = byParent.get(key) ?? [];
      if (
        (classification === "applicable" || classification.startsWith("expected_fail:")) &&
        fixtures.length === 0
      ) {
        fail("matrix_invalid", `applicable row has no scenario: ${key}`);
      }
      if (classification === "n/a:platform" && fixtures.length > 0) {
        fail("matrix_invalid", `platform-absent row has scripted scenarios: ${key}`);
      }
    }
  }
  for (const scenario of scenarios) {
    const row = matrix.rows.find((candidate) => candidate.tool === scenario.tool);
    if (!row) fail("matrix_invalid", `scenario names tool outside matrix: ${scenario.id}`);
    if (row.trajectories[scenario.trajectory].startsWith("n/a:")) {
      fail("matrix_invalid", `scenario exists for non-applicable row: ${scenario.id}`);
    }
  }

  for (const row of matrix.rows) {
    if (!schemas[row.tool]) continue;
    if (observationOnly && !coveredTools.has(row.tool)) continue;
    // A non-applicable T2 cell (platform-absent tool, or a tool the model
    // cannot call on this host) has no subcases by rule: scripted scenarios
    // on n/a rows are refused above, so requiring them here would contradict
    // that refusal.
    if (row.trajectories.T2.startsWith("n/a:")) continue;
    const t2 = byParent.get(`${row.tool}/T2`) ?? [];
    if (!t2.some((scenario) => scenario.subcase === "invalid_arguments")) {
      fail("matrix_invalid", `${row.tool}/T2 missing invalid_arguments`);
    }
    const required = schemas[row.tool].required;
    const needsTarget =
      (Array.isArray(required) && required.length > 0) || TOOLS_REQUIRING_ONE_OF.has(row.tool);
    const hasMissingTarget = t2.some((scenario) => scenario.subcase === "missing_target");
    if (needsTarget !== hasMissingTarget) {
      fail(
        "matrix_invalid",
        needsTarget
          ? `${row.tool}/T2 missing missing_target`
          : `${row.tool}/T2 argument-free tool must use n/a:no-target-argument`,
      );
    }
  }
}

function backgroundCapableTools(schemas: Record<string, Record<string, unknown>>): Set<string> {
  return new Set(
    Object.entries(schemas)
      .filter(([, schema]) => Object.hasOwn(asRecord(schema.properties) ?? {}, "background"))
      .map(([tool]) => canonicalToolName(tool)),
  );
}

async function validateT5Inventory(
  matrixRoot: string,
  matrix: ApplicabilityMatrix,
  schemas: Record<string, Record<string, unknown>>,
): Promise<void> {
  const path = join(matrixRoot, "t5-capability.json");
  const record = asRecord(await readJson(path).catch(() => undefined));
  const rawTools = record?.tools ?? record?.capable_tools;
  if (!Array.isArray(rawTools) || rawTools.some((tool) => typeof tool !== "string")) {
    fail("matrix_invalid", "t5-capability.json is missing or invalid");
  }
  const declared = new Set(rawTools as string[]);
  const derived = backgroundCapableTools(schemas);
  for (const tool of derived)
    if (!declared.has(tool)) fail("matrix_invalid", `${tool}/T5 missing capability`);
  for (const tool of declared)
    if (!derived.has(tool)) fail("matrix_invalid", `${tool}/T5 lacks background parameter`);
  for (const row of matrix.rows) {
    if (row.tool === "powershell" && matrix.platform === "linux") continue;
    const classification = row.trajectories.T5;
    if (derived.has(row.tool) && classification === "n/a:no-background-capability") {
      fail("matrix_invalid", `${row.tool}/T5 incorrectly classified n/a:no-background-capability`);
    }
    if (!derived.has(row.tool) && classification !== "n/a:no-background-capability") {
      fail("matrix_invalid", `${row.tool}/T5 must derive n/a:no-background-capability`);
    }
  }
}

function ownerForCommand(command: string): string {
  if (["callers", "impact", "call_tree", "trace_to", "trace_data", "callgraph"].includes(command)) {
    return "callgraph";
  }
  return canonicalToolName(command === "semantic_search" ? "search" : command);
}

const LIST_SURFACE_CRATE = "aft-index";

async function surfaceRequirement(repoRoot: string, body: string): Promise<string | null> {
  const requirement = body.match(/requires:\s*(None|Some\(([^)]+)\))/);
  if (!requirement) fail("matrix_invalid", "LIST_SURFACES requirement is missing");
  if (requirement[1] === "None") return null;
  const expression = requirement[2].trim();
  if (/^"[^"\\]*"$/.test(expression)) return JSON.parse(expression) as string;
  if (!/^crate(?:::[A-Za-z_][A-Za-z0-9_]*)+$/.test(expression)) {
    fail("matrix_invalid", `unsupported list surface requirement: ${expression}`);
  }
  const parts = expression.split("::").slice(1);
  const name = parts.pop();
  const module = join(repoRoot, "crates", "aft-base", "src", ...parts);
  const path = await firstExisting([`${module}.rs`, join(module, "mod.rs")]);
  if (!path) fail("matrix_invalid", `list surface requirement module is missing: ${expression}`);
  const source = await readFile(path, "utf8");
  const value = source.match(new RegExp(`\\bconst\\s+${name}:\\s*&str\\s*=\\s*("[^"\\\\]*")\\s*;`))?.[1];
  if (!value) fail("matrix_invalid", `list surface requirement is not a string constant: ${expression}`);
  return JSON.parse(value) as string;
}

async function surfaceNarrow(registryPath: string, body: string): Promise<string[] | undefined> {
  let narrowBody = body.match(/narrow:\s*&\[([^\]]*)\]/)?.[1];
  if (narrowBody === undefined) {
    // Some registry entries share their narrowing arguments with the renderer
    // through a constant in a list_surfaces submodule.
    const reference = body.match(/narrow:\s*([A-Za-z_]\w*)::([A-Za-z_]\w*)\s*,/);
    if (!reference) return undefined;
    const [, owner, name] = reference;
    const module = join(dirname(registryPath), "list_surfaces", owner);
    const path = await firstExisting([`${module}.rs`, join(module, "mod.rs")]);
    if (!path) return undefined;
    const source = await readFile(path, "utf8");
    const declaration = new RegExp(
      `^\\s*(?:pub\\s+)?const\\s+${name}\\s*:\\s*&\\[\\s*&str\\s*\\]\\s*=\\s*&\\[([^\\]]*)\\]\\s*;`,
      "m",
    );
    narrowBody = source.match(declaration)?.[1];
  }
  if (narrowBody === undefined || !/^\s*(?:"[^"\\]*"\s*(?:,\s*"[^"\\]*"\s*)*,?\s*)?$/.test(narrowBody)) {
    return undefined;
  }
  return [...narrowBody.matchAll(/"([^"]*)"/g)].map((match) => match[1]);
}

export async function deriveListSurfaces(repoRoot: string): Promise<ListSurface[]> {
  const path = join(repoRoot, "crates", LIST_SURFACE_CRATE, "src", "list_surfaces.rs");
  const source = await readFile(path, "utf8");
  const registry = source.match(/pub static LIST_SURFACES[^=]*=\s*&\[(?<body>[\s\S]*?)\n\];/)
    ?.groups?.body;
  if (!registry) fail("matrix_invalid", "LIST_SURFACES registry cannot be parsed", { path }, true);
  const entries = [
    ...registry.matchAll(/SurfaceEntry\s*\{(?<body>[\s\S]*?)(?=\n\s*SurfaceEntry\s*\{|$)/g),
  ];
  return Promise.all(entries.map(async (entry) => {
    const body = entry.groups?.body ?? "";
    const command = body.match(/command:\s*"([^"]+)"/)?.[1];
    const mode = body.match(/mode:\s*"([^"]*)"/)?.[1];
    const listId = body.match(/list_id:\s*"([^"]+)"/)?.[1];
    if (command === undefined || mode === undefined || listId === undefined) {
      fail(
        "matrix_invalid",
        "LIST_SURFACES entry is incomplete",
        { entry: body.slice(0, 200) },
        true,
      );
    }
    const unit = body.match(/unit:\s*Unit::([A-Za-z]+)/)?.[1]?.toLowerCase();
    const narrow = await surfaceNarrow(path, body);
    const reasons = [...body.matchAll(/reason:\s*Reason::(Cap|Depth|Budget|Walk|Kind)/g)].map((match) =>
      match[1].toLowerCase(),
    );
    if (unit === undefined || narrow === undefined) {
      fail("matrix_invalid", "LIST_SURFACES render contract is incomplete", { entry: body.slice(0, 200) });
    }
    return {
      id: `${command}.${mode}.${listId}`,
      command,
      mode,
      list_id: listId,
      owner: ownerForCommand(command),
      unit,
      narrow,
      reasons,
      requires: await surfaceRequirement(repoRoot, body),
    };
  }));
}

export async function validateParityAllowlist(
  matrixRoot: string,
  scenarios: readonly ScenarioDefinition[],
): Promise<ParityAllowlistEntry[]> {
  const value = await readJson(join(matrixRoot, "parity-allowlist.json")).catch(() => undefined);
  if (value === undefined) fail("matrix_invalid", "parity-allowlist.json is missing");
  const record = asRecord(value);
  const entries: unknown[] = Array.isArray(record?.entries)
    ? record.entries
    : Array.isArray(value)
      ? value
      : Object.entries(record ?? {})
          .filter(([key]) => key !== "schema_version")
          .map(([key, raw]) => {
            const entry = asRecord(raw);
            const separator = key.indexOf(".");
            return {
              ...entry,
              tool: entry?.tool ?? (separator === -1 ? undefined : key.slice(0, separator)),
              field: entry?.field ?? (separator === -1 ? undefined : key.slice(separator + 1)),
            };
          });
  const validated: ParityAllowlistEntry[] = [];
  for (const raw of entries) {
    const entry = asRecord(raw);
    if (
      typeof entry?.scenario !== "string" ||
      typeof entry.tool !== "string" ||
      typeof entry.field !== "string" ||
      typeof entry.reason !== "string" ||
      entry.reason.length === 0
    ) {
      fail("matrix_invalid", "parity allowlist entry is invalid");
    }
    const scenario = scenarios.find((candidate) => candidate.id === entry.scenario);
    if (!scenario) {
      fail("matrix_invalid", `parity allowlist names unknown scenario: ${entry.scenario}`);
    }
    if (scenario.tool !== entry.tool) {
      fail("matrix_invalid", `parity allowlist tool mismatch: ${entry.scenario}.${entry.field}`);
    }
    if (scenario.comparison?.mode !== "shape") {
      fail("matrix_invalid", `exact comparison cannot carry parity allowlist: ${entry.scenario}`);
    }
    if (
      !scenario.comparison.rules.some(
        (rule) =>
          rule.kind !== "ignore" && projectedField(rule) === entry.field,
      )
    ) {
      fail(
        "matrix_invalid",
        `parity allowlist field is not projected: ${entry.tool}.${entry.field}`,
      );
    }
    validated.push({
      scenario: entry.scenario,
      tool: entry.tool,
      field: entry.field,
      reason: entry.reason,
    });
  }
  for (const scenario of scenarios.filter((candidate) => candidate.trajectory === "T7")) {
    if (!scenario.comparison) fail("matrix_invalid", `T7 requires comparison: ${scenario.id}`);
    const allowedForScenario = validated.filter((entry) => entry.scenario === scenario.id);
    if (scenario.comparison.mode === "exact" && allowedForScenario.length > 0) {
      fail("matrix_invalid", `exact comparison cannot carry parity allowlist: ${scenario.id}`);
    }
    // An allowed field is dropped from both sides before the two hosts are
    // compared, so a row that allows every field it projects compares nothing.
    // A parity row that measures nothing is worse than an absent one: it
    // reports a pass.
    const projected = new Set(
      scenario.comparison.mode === "shape"
        ? scenario.comparison.rules
            .flatMap((rule) => (rule.kind === "ignore" ? [] : [projectedField(rule)]))
        : [],
    );
    for (const entry of allowedForScenario) projected.delete(entry.field);
    if (scenario.comparison.mode === "shape" && projected.size === 0) {
      fail(
        "matrix_invalid",
        `parity allowlist leaves ${scenario.id} comparing nothing between the hosts`,
      );
    }
  }
  return validated;
}

async function validateRequiredCheckRecord(
  matrixRoot: string,
): Promise<"MET" | "NOT MET (advisory only)"> {
  const value = await readJson(join(matrixRoot, "required-check.json")).catch(() => undefined);
  if (value === undefined) return "NOT MET (advisory only)";
  const record = asRecord(value);
  if (!record) fail("matrix_invalid", "required-check.json must be an object");
  if (
    typeof record.context !== "string" ||
    record.context.length === 0 ||
    typeof record.observed_run_id !== "number" ||
    !Number.isInteger(record.observed_run_id) ||
    typeof record.observed_sha !== "string"
  ) {
    fail("matrix_invalid", "required-check.json lacks an emitted context, numeric run id, or SHA");
  }
  const complete =
    typeof record.required_since_run === "number" &&
    Number.isInteger(record.required_since_run) &&
    typeof record.protection_evidence_sha === "string" &&
    typeof record.probe_absent_sha === "string" &&
    typeof record.probe_failed_sha === "string" &&
    typeof record.observed_refusal === "string" &&
    /(GH006|required check|pending)/i.test(record.observed_refusal) &&
    !/(pull request|auto-merge)/i.test(record.observed_refusal);
  return complete ? "MET" : "NOT MET (advisory only)";
}

export function validateT6(
  matrix: ApplicabilityMatrix,
  scenarios: readonly ScenarioDefinition[],
  surfaces: readonly ListSurface[],
  routeCapabilities: readonly string[] = [],
): void {
  // Standalone hosts negotiate no capabilities; route-only surfaces do not exist there.
  // Nor do lists of scanned pages: reading those takes a text recogniser, and the
  // container has none. The list-envelope tests in Rust cover them.
  const available = surfaces.filter(
    (surface) =>
      (surface.requires == null || routeCapabilities.includes(surface.requires)) &&
      !surface.id.endsWith(".payload.document_scan_pages"),
  );
  const byOwner = new Map<string, ListSurface[]>();
  for (const surface of available)
    byOwner.set(surface.owner, [...(byOwner.get(surface.owner) ?? []), surface]);
  for (const row of matrix.rows) {
    if (row.tool === "powershell" && matrix.platform === "linux") continue;
    const owned = byOwner.get(row.tool) ?? [];
    const classification = row.trajectories.T6;
    if (owned.length === 0 && classification !== "n/a:no-list-surface") {
      fail("matrix_invalid", `${row.tool}/T6 must derive n/a:no-list-surface`);
    }
    if (owned.length > 0 && classification === "n/a:no-list-surface") {
      fail("matrix_invalid", `${row.tool}/T6 owns registered list surfaces`);
    }
  }
  const t6Metadata = scenarios
    .filter((scenario) => scenario.trajectory === "T6")
    .map((scenario) => ({ scenario, t6: asRecord(scenario.metadata?.t6) }));
  for (const surface of available) {
    const fixtures = t6Metadata.filter(({ t6 }) => t6?.surface_id === surface.id);
    for (const fixture of fixtures) {
      if (
        fixture.scenario.tool !== surface.owner ||
        (fixture.t6?.owner !== undefined && fixture.t6.owner !== surface.owner)
      ) {
        fail(
          "matrix_invalid",
          `${surface.id} owner is ${surface.owner}, not ${fixture.scenario.tool}`,
          {
            surface: surface.id,
            derived_owner: surface.owner,
            declared_owner: fixture.scenario.tool,
          },
        );
      }
      const fixtureCallId = fixture.t6?.call_id ?? fixture.scenario.compare_call_id;
      if (typeof fixtureCallId !== "string") {
        fail("matrix_invalid", `${fixture.scenario.id} must identify its T6 subject call`);
      }
      const fixtureCall = callsForScenario(fixture.scenario).find(
        (call) => call.id === fixtureCallId,
      );
      if (!fixtureCall || canonicalToolName(fixtureCall.name) !== surface.owner) {
        fail(
          "matrix_invalid",
          `${surface.id} fixture call owner is ${fixtureCall?.name ?? "missing"}, not ${surface.owner}`,
        );
      }
      const reason = fixture.t6?.triggered_reason;
      if (
        reason !== undefined &&
        (typeof reason !== "string" || !surface.reasons.includes(reason))
      ) {
        fail("matrix_invalid", `${surface.id} does not support reason ${String(reason)}`);
      }
      const fixtureKind = fixture.t6?.fixture;
      const expectedTrailer = fixture.t6?.expected_trailer;
      if (surface.id === DOCUMENT_ERRORS_SURFACE_ID) {
        const expected = expectedDocumentErrorsEnd(fixtureKind);
        if (
          expected === undefined ||
          fixture.t6?.expected_disclosure !== expected ||
          expectedTrailer !== undefined ||
          reason !== (fixtureKind === "incomplete" ? "cap" : undefined)
        ) {
          fail("matrix_invalid", `${fixture.scenario.id} must pin the end of the document_errors preview without a generic trailer`);
        }
        continue;
      }
      if (surface.id === IGNORED_ENTRIES_SURFACE_ID) {
        const expected = expectedIgnoredEntriesDisclosure(fixtureKind);
        if (
          expected === undefined ||
          fixture.t6?.expected_disclosure !== expected ||
          expectedTrailer !== undefined ||
          reason !== (fixtureKind === "incomplete" ? "cap" : undefined)
        ) {
          fail("matrix_invalid", `${fixture.scenario.id} must pin its approved ignored_entries sentence without a generic trailer`);
        }
        continue;
      }
      if (fixtureKind === "complete" && expectedTrailer !== undefined) {
        fail("matrix_invalid", `${fixture.scenario.id} complete fixture must not expect a trailer`);
      }
      if (fixtureKind === "incomplete" && surface.owner !== "bash") {
        if (typeof expectedTrailer !== "string") {
          fail("matrix_invalid", `${fixture.scenario.id} must declare its exact expected trailer`);
        }
        const match = new RegExp(TRUNCATION_TRAILER_PATTERN).exec(expectedTrailer);
        if (!match || match[0] !== expectedTrailer) {
          fail("matrix_invalid", `${fixture.scenario.id} expected trailer is not canonical`);
        }
        const unit = match.groups?.unit;
        const unitMatches =
          unit === surface.unit ||
          (surface.id === "search..payload.results" && unit === "ranked results");
        if (
          match.groups?.reason !== reason ||
          !unitMatches ||
          (match.groups?.narrow ?? "") !== surface.narrow.join(", ")
        ) {
          fail("matrix_invalid", `${fixture.scenario.id} expected trailer disagrees with the registry`);
        }
      }
    }
    const kinds = new Set(fixtures.map(({ t6 }) => t6?.fixture));
    if (!kinds.has("complete") || !kinds.has("incomplete")) {
      fail("matrix_invalid", `${surface.id} requires complete and incomplete fixtures`);
    }
  }
  for (const { t6 } of t6Metadata) {
    if (
      typeof t6?.surface_id === "string" &&
      !available.some((surface) => surface.id === t6.surface_id)
    ) {
      fail("matrix_invalid", `unknown T6 surface: ${t6.surface_id}`);
    }
  }
}

export function applyMutatingTestOverride(
  tools: Set<string>,
  env: NodeJS.ProcessEnv,
  testMode: boolean,
): { tools: Set<string>; fabricatedEvidence?: { tool: string; reason: string } } {
  const remove = env[TEST_REMOVE_MUTATING];
  const evidence = env[TEST_EVIDENCE];
  if (!remove && !evidence) return { tools: new Set(tools) };
  if (!testMode || env.AFT_OPENCODE2_HARNESS_SELF_TEST !== "1") {
    fail(
      "matrix_invalid",
      "test-local mutating override is refused outside the harness self-test",
      {},
      true,
    );
  }
  if (!remove || !tools.has(remove) || !evidence) {
    fail(
      "matrix_invalid",
      "test-local mutating override requires one known tool and fabricated evidence",
      {},
      true,
    );
  }
  const overridden = new Set(tools);
  overridden.delete(remove);
  return { tools: overridden, fabricatedEvidence: { tool: remove, reason: evidence } };
}

function callsForScenario(scenario: ScenarioDefinition): ToolCallPlan[] {
  return scenario.turns.flatMap((turn) =>
    turn.response.kind === "tool_calls" ? turn.response.calls : [],
  );
}

/**
 * Every approved row that CHANGES the tree has to prove the product can put it
 * back.
 *
 * The subject is a call that declares disk effects, not merely a call to a tool
 * that is capable of them. A row whose calls all declare
 * `non_mutating_evidence` leaves the tree byte-identical — the classification
 * is exclusive and enforced by `validateMutatingDeclarations` — so there is no
 * intermediate state for three-state evidence to describe, and demanding a
 * checkpoint/restore pair there would only add a restore of nothing. Rows that
 * do change the tree are unaffected: their mutating calls declare the paths,
 * which is exactly what this still requires evidence for.
 */
function validateRestoreCoverage(
  scenarios: readonly ScenarioDefinition[],
  mutatingTools: ReadonlySet<string>,
): void {
  for (const scenario of scenarios) {
    const requiresRestore =
      scenario.id === "safety/T1/checkpoint_restore" ||
      (scenario.trajectory === "T3" && scenario.id.endsWith("_ask_allow"));
    if (!requiresRestore) continue;
    const mutatingCalls = callsForScenario(scenario).filter(
      (call) => mutatingTools.has(canonicalToolName(call.name)) && call.disk_effects !== undefined,
    );
    if (mutatingCalls.length === 0) continue;
    if (!scenario.restore_evidence) {
      fail("matrix_invalid", `${scenario.id} lacks three-state product restore evidence`);
    }
    const expectedPaths = new Set(
      scenario.restore_evidence.paths.map((expectation) => expectation.path),
    );
    for (const call of mutatingCalls) {
      for (const effect of call.disk_effects ?? []) {
        const path = typeof effect === "string" ? effect : effect.path;
        if (!expectedPaths.has(path)) {
          fail("matrix_invalid", `${scenario.id} restore evidence omits changed path ${path}`);
        }
      }
    }
  }
}

export function validateMutatingDeclarations(
  scenarios: readonly ScenarioDefinition[],
  mutatingTools: Set<string>,
  fabricatedEvidence?: { tool: string; reason: string },
): void {
  for (const scenario of scenarios) {
    for (const call of callsForScenario(scenario)) {
      const tool = canonicalToolName(call.name);
      const mutating = mutatingTools.has(tool);
      const hasEffects = call.disk_effects !== undefined;
      const hasEvidence =
        call.non_mutating_evidence !== undefined || fabricatedEvidence?.tool === tool;
      if (mutating && Number(hasEffects) + Number(hasEvidence) !== 1) {
        fail("matrix_invalid", `mutating_classification_invalid:${tool}`, {
          scenario: scenario.id,
          call: call.id,
        });
      }
    }
  }
}

export async function deriveMutatingTools(repoRoot: string): Promise<Set<string>> {
  const toolsRoot = join(repoRoot, "packages", "opencode-plugin", "src", "tools");
  const files: string[] = [];
  async function walk(directory: string): Promise<void> {
    const entries = await readdir(directory, { withFileTypes: true });
    for (const entry of entries) {
      const path = join(directory, entry.name);
      if (entry.isDirectory()) await walk(path);
      else if (entry.isFile() && entry.name.endsWith(".ts")) files.push(path);
    }
  }
  await walk(toolsRoot);
  const derived = new Set<string>();
  for (const path of files.sort()) {
    const source = await readFile(path, "utf8");
    for (const match of source.matchAll(/callToolCall\(\s*ctx,\s*context,\s*["']([a-z_]+)["']/g)) {
      const functionStart = Math.max(
        source.lastIndexOf("execute:", match.index),
        source.lastIndexOf("execute(", match.index),
      );
      const executionPrefix = source.slice(Math.max(0, functionStart), match.index);
      if (/askEditPermission\s*\(|permission:\s*["']edit["']/.test(executionPrefix)) {
        // The hoisted tool still dispatches apply_patch internally; the V2
        // host offers patch. Translate only here, not in the inventory check.
        derived.add(match[1] === "apply_patch" ? "patch" : canonicalToolName(match[1]));
      }
    }
  }
  const permissionInventory = await readPermissionAskInventory(repoRoot);
  if (permissionInventory.some((operation) => operation.startsWith("bash:"))) derived.add("bash");
  return derived;
}

async function loadMutatingTools(matrixRoot: string): Promise<Set<string>> {
  const record = asRecord(
    await readJson(join(matrixRoot, "mutating-tools.json")).catch(() => undefined),
  );
  const raw = record?.tools ?? record?.mutating_tools;
  if (!Array.isArray(raw) || raw.some((tool) => typeof tool !== "string")) {
    fail("matrix_invalid", "mutating-tools.json is missing or invalid");
  }
  return new Set((raw as string[]).map(canonicalToolName));
}

export async function validateHarnessInputs(options: {
  repoRoot: string;
  scenarios: readonly ScenarioDefinition[];
  pinnedHostVersion: string;
  platform?: NodeJS.Platform;
  env?: NodeJS.ProcessEnv;
  testMode?: boolean;
  observationOnly?: boolean;
  fullRun?: boolean;
  /** The pinned V1 host, for the captures that are read out of it. */
  v1HostExecutable?: string;
}): Promise<ValidatedInputs> {
  const platform = options.platform ?? process.platform;
  const matrixRoot = join(options.repoRoot, "tests", "docker", "opencode2", "matrix");
  const contractRoot = join(options.repoRoot, "tests", "docker", "opencode2", "contract");
  const matrix = await loadApplicabilityMatrix(matrixRoot, options.fullRun === true);
  if (
    matrix &&
    matrix.platform !== platform &&
    !(platform === "darwin" && matrix.platform === "linux")
  ) {
    fail("matrix_invalid", `matrix platform ${matrix.platform} does not match ${platform}`);
  }
  const schemas = await loadToolSchemas(options.repoRoot);
  const projection = options.observationOnly
    ? deriveSchemaProjection(schemas, platform)
    : deriveV2HarnessProjection(options.scenarios, platform);
  const inventory = matrix
    ? validateInventory(matrix, schemas, matrix.platform as NodeJS.Platform, projection)
    : projection;
  const surfaces = await deriveListSurfaces(options.repoRoot);
  let parityAllowlist: ParityAllowlistEntry[] = [];
  let requiredCheckStatus: ValidatedInputs["requiredCheckStatus"] = "NOT MET (advisory only)";
  let configuredMutatingTools: Set<string> | undefined;
  if (matrix) {
    const observationOnly = options.observationOnly === true;
    validateScenarioRows(matrix, options.scenarios, schemas, observationOnly);
    await validateT5Inventory(matrixRoot, matrix, schemas);
    // The set-wide drift guards (every permission operation has its T3
    // triple, every list surface has both T6 fixtures, the parity allowlist
    // is complete) assume the whole scenario set; an observation-only run
    // carries a subset and is not drift.
    if (!observationOnly) {
      await validatePermissionInventory(options.repoRoot, matrixRoot, options.scenarios);
      validateT6(matrix, options.scenarios, surfaces);
      parityAllowlist = await validateParityAllowlist(matrixRoot, options.scenarios);
      await validateSliceMatrices(
        join(options.repoRoot, "tests", "docker", "opencode2", "scenarios"),
        matrix,
      );
    }
    requiredCheckStatus = await validateRequiredCheckRecord(matrixRoot);
    configuredMutatingTools = await loadMutatingTools(matrixRoot);
  }
  const derivedMutatingTools = await deriveMutatingTools(options.repoRoot);
  configuredMutatingTools ??= new Set(derivedMutatingTools);
  for (const tool of derivedMutatingTools) {
    if (!configuredMutatingTools.has(tool)) {
      fail("matrix_invalid", `mutating-tools.json omits product mutation permission: ${tool}`);
    }
  }
  for (const tool of configuredMutatingTools) {
    if (!derivedMutatingTools.has(tool)) {
      fail("matrix_invalid", `mutating-tools.json adds non-mutating tool: ${tool}`);
    }
  }
  const override = applyMutatingTestOverride(
    configuredMutatingTools,
    options.env ?? process.env,
    options.testMode === true,
  );
  validateMutatingDeclarations(options.scenarios, override.tools, override.fabricatedEvidence);
  validateRestoreCoverage(options.scenarios, derivedMutatingTools);

  if (!options.observationOnly) {
    await loadHostCliContract(contractRoot, options.pinnedHostVersion);
    await loadHostProviderConfigContract(contractRoot, options.pinnedHostVersion);
    // T7 runs its rows on the V1 host as well, and that host needs its own
    // captured provider observation; without it the leg would be configured by
    // guess.
    if (options.scenarios.some((scenario) => scenario.trajectory === "T7")) {
      await loadV1HostProviderConfigContract(
        contractRoot,
        await readPinnedV1HostVersion(options.repoRoot),
      );
    }
    // A row that leaves its V1 leg out because the host withholds the tool from
    // this model has to show that gate in the host it is about, and the capture
    // is only evidence for as long as the installed binary still contains it.
    if (matrix && scenariosExcluding(matrix, options.scenarios, "v1_host_edit_family_gate").length > 0) {
      await assertV1HostEditFamilyGate(
        await loadV1HostEditFamilyGateContract(
          contractRoot,
          await readPinnedV1HostVersion(options.repoRoot),
        ),
        options.v1HostExecutable,
      );
    }
    if (options.scenarios.some((scenario) => scenario.error_origin === "host")) {
      await loadHostSchemaRejectionContract(contractRoot, options.pinnedHostVersion);
    }
  }
  const context: HarnessValidationContext = {
    repo_root: options.repoRoot,
    platform: (matrix?.platform ?? platform) as NodeJS.Platform,
    scenarios: options.scenarios,
    matrix,
    pinned_host_version: options.pinnedHostVersion,
  };
  return {
    context,
    matrix,
    inventory,
    mutatingTools: override.tools,
    surfaces,
    requiredCheckStatus,
    parityAllowlist,
  };
}
