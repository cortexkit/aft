/**
 * Structured results for Pi code mode. A Pi tool that declares `outputSchema`
 * and returns `structuredContent` hands a code-mode script that value instead
 * of its text. Older hosts ignore both fields, and the model-facing `content`
 * never changes.
 *
 * `bash` and `read` preserve the default result shapes of Pi's own tools.
 * `grep` and `aft_search` declare the fields AFT's reply already carries as
 * types only; Pi shows these schemas to the model as types.
 */

import { type TObject, type TSchema, Type } from "typebox";

/** Pi's bash result for a finished command (`core/tools/bash.ts`). */
const BashFinishedOutput = Type.Object({
  output: Type.String({ description: "Combined stdout and stderr, possibly truncated" }),
  truncated: Type.Boolean(),
  full_output_path: Type.Optional(Type.String({ description: "Full output, when truncated" })),
  full_output_error: Type.Optional(
    Type.String({
      description: "Why the full output could not be saved, when truncated and saving failed",
    }),
  ),
  exit_code: Type.Number(),
  remote_result_warning: Type.Optional(Type.String()),
  wall_time_seconds: Type.Number(),
});

/** A command started as an AFT background task. */
const BashStartedOutput = Type.Object({
  task_id: Type.String(),
  status: Type.Literal("running"),
});

export const BASH_OUTPUT_SCHEMA = Type.Union([BashFinishedOutput, BashStartedOutput]);

/** Pi's text and image results, plus an opt-in Hashline result. */
export const READ_OUTPUT_SCHEMA = Type.Union([
  Type.String(),
  Type.Object({
    type: Type.Literal("image"),
    data: Type.String(),
    mimeType: Type.String(),
    note: Type.String(),
  }),
  Type.Object({ text: Type.String(), hashline_tag: Type.String() }),
]);

const GrepMatch = Type.Object({
  file: Type.String(),
  line: Type.Number(),
  column: Type.Number(),
  line_text: Type.String(),
  line_window: Type.Optional(Type.String()),
  match_text: Type.String(),
  place: Type.Optional(Type.String()),
  line_truncated: Type.Optional(Type.Boolean()),
  match_truncated: Type.Optional(Type.Boolean()),
});

export const GREP_OUTPUT_SCHEMA = Type.Object({
  matches: Type.Array(GrepMatch),
  offset: Type.Optional(Type.Number()),
  next_offset: Type.Optional(Type.Union([Type.Number(), Type.Null()])),
  total_matches: Type.Optional(Type.Number()),
  files_with_matches: Type.Optional(Type.Number()),
  complete: Type.Optional(Type.Boolean()),
  truncated: Type.Optional(Type.Boolean()),
  lines_truncated: Type.Optional(Type.Number()),
  output_byte_capped: Type.Optional(Type.Boolean()),
  no_files_matched_scope: Type.Optional(Type.Boolean()),
  counted_matches: Type.Optional(Type.Number()),
  counted_files: Type.Optional(
    Type.Array(Type.Object({ file: Type.String(), lines: Type.Number(), kind: Type.String() })),
  ),
});

const NullableNumber = Type.Union([Type.Number(), Type.Null()]);

/** One matching line of a ranked file in a regex or literal search. */
const SearchLine = Type.Object({
  line: Type.Number(),
  column: Type.Number(),
  line_text: Type.String(),
  match_text: Type.String(),
  line_truncated: Type.Optional(Type.Boolean()),
  match_truncated: Type.Optional(Type.Boolean()),
});

const SearchResult = Type.Object({
  file: Type.String(),
  kind: Type.Optional(Type.String()),
  name: Type.Optional(Type.String()),
  start_line: Type.Optional(NullableNumber),
  end_line: Type.Optional(NullableNumber),
  line: Type.Optional(Type.Number()),
  column: Type.Optional(Type.Number()),
  line_text: Type.Optional(Type.String()),
  match_text: Type.Optional(Type.String()),
  lines: Type.Optional(Type.Array(SearchLine)),
  more_in_file: Type.Optional(Type.Number()),
  snippet: Type.Optional(Type.String()),
  score: Type.Optional(NullableNumber),
  source: Type.Optional(Type.String()),
  lane: Type.Optional(Type.String()),
  place: Type.Optional(Type.String()),
  exact: Type.Optional(Type.Boolean()),
});

export const SEARCH_OUTPUT_SCHEMA = Type.Object({
  results: Type.Array(SearchResult),
  query: Type.Optional(Type.String()),
  status: Type.Optional(Type.String()),
  semantic_status: Type.Optional(Type.String()),
  complete: Type.Optional(Type.Boolean()),
  result_count: Type.Optional(Type.Number()),
  more_available: Type.Optional(Type.Boolean()),
  engine_capped: Type.Optional(Type.Boolean()),
  warnings: Type.Optional(Type.Array(Type.String())),
});

/**
 * Keep the parts of `value` the schema names: an object keeps only its
 * declared properties (recursively), an array keeps its items' declared
 * properties, and anything else is kept as it is.
 */
export function pickBySchema(value: unknown, schema: TSchema): unknown {
  const node = schema as { type?: unknown; properties?: Record<string, TSchema>; items?: TSchema };
  if (node.properties && value !== null && typeof value === "object" && !Array.isArray(value)) {
    const record = value as Record<string, unknown>;
    const picked: Record<string, unknown> = {};
    for (const [key, property] of Object.entries(node.properties)) {
      if (record[key] !== undefined) picked[key] = pickBySchema(record[key], property);
    }
    return picked;
  }
  if (node.type === "array" && node.items && Array.isArray(value)) {
    const items = node.items;
    return value.map((item) => pickBySchema(item, items));
  }
  return value;
}

function pickWithList(response: Record<string, unknown>, schema: TObject, list: string) {
  const picked = pickBySchema(response, schema) as Record<string, unknown>;
  if (!Array.isArray(picked[list])) picked[list] = [];
  return picked;
}

/** `grep`'s reply fields for a script: the match rows covered by the cursor and their metadata. */
export function grepStructuredContent(response: Record<string, unknown>): Record<string, unknown> {
  const { matches, output_byte_capped, rendered_matches } = response;
  if (
    output_byte_capped === true &&
    Array.isArray(matches) &&
    typeof rendered_matches === "number" &&
    Number.isInteger(rendered_matches) &&
    rendered_matches >= 0 &&
    rendered_matches <= matches.length
  ) {
    // The backend sends candidate rows, but advances the cursor by the rendered prefix.
    const page = { ...response, matches: matches.slice(0, rendered_matches) };
    return pickWithList(page, GREP_OUTPUT_SCHEMA, "matches");
  }
  return pickWithList(response, GREP_OUTPUT_SCHEMA, "matches");
}

/** `aft_search`'s reply fields for a script: the ranked rows and completeness. */
export function searchStructuredContent(
  response: Record<string, unknown>,
): Record<string, unknown> {
  return pickWithList(response, SEARCH_OUTPUT_SCHEMA, "results");
}

/** The script value of a bash call that became a background task. */
export function bashStartedContent(taskId: string): Record<string, unknown> {
  return { task_id: taskId, status: "running" };
}

/**
 * The script value of a finished bash call. The output comes from the
 * reply's `structured_output` (combined stdout and stderr up to 1 MiB); a
 * reply without one, such as a host-fallback run, uses its own output.
 */
export function bashFinishedContent(response: Record<string, unknown>): Record<string, unknown> {
  const structured = response.structured_output as Record<string, unknown> | undefined;
  const output =
    typeof structured?.output === "string"
      ? structured.output
      : typeof response.output === "string"
        ? response.output
        : "";
  const truncated =
    typeof structured?.truncated === "boolean" ? structured.truncated : response.truncated === true;
  const fullOutputPath = structured
    ? structured.full_output_path
    : truncated
      ? response.output_path
      : undefined;
  const durationMs = typeof response.duration_ms === "number" ? response.duration_ms : 0;
  return {
    output,
    truncated,
    ...(typeof fullOutputPath === "string" ? { full_output_path: fullOutputPath } : {}),
    ...(typeof structured?.full_output_error === "string"
      ? { full_output_error: structured.full_output_error }
      : {}),
    // A command AFT stopped without an exit status still finished; -1 marks
    // the missing status so the value keeps the schema's number type.
    exit_code: typeof response.exit_code === "number" ? response.exit_code : -1,
    ...(typeof response.remote_result_warning === "string"
      ? { remote_result_warning: response.remote_result_warning }
      : {}),
    // Pi reports wall time in seconds rounded to a tenth.
    wall_time_seconds: Math.round(durationMs / 100) / 10,
  };
}

/** A result with a structured value for scripts; the model's content is untouched. */
export function withStructuredContent<T extends object>(
  result: T,
  structuredContent: unknown,
): T & { structuredContent: unknown } {
  return Object.assign(result, { structuredContent });
}
