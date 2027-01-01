export type DescriptionParts = readonly DescriptionPart[];

export type DescriptionPart =
  | string
  | { tool: string; article?: boolean }
  | { needs: readonly string[]; parts: DescriptionParts; else?: DescriptionParts }
  | { needs_capability: "awaited-work/v1"; parts: DescriptionParts; else: DescriptionParts }
  | { join: string; before?: string; items: readonly DescriptionParts[] };

/** Maps a stock tool key to its offered spelling, or undefined if not offered. */
export type DescriptionNames = (tool: string) => string | undefined;

export const GREP_DOCUMENTS_DESCRIPTION =
  " Documents (PDF, Office, EPUB, email) are searched outside Git repositories, and inside one when `path` or `include` names them.";

export const DOCUMENT_EDIT_DESCRIPTION =
  "Word (.docx) and Excel (.xlsx) files are edited by the text that `read` shows: a paragraph, or a cell in its table row. The rest of the file stays as it is.";

export function toolName(tool: string, article = false): DescriptionPart {
  return article ? { tool, article } : { tool };
}

export function needsTools(
  needs: string | readonly string[],
  parts: DescriptionParts,
  otherwise?: DescriptionParts,
): DescriptionPart {
  return { needs: typeof needs === "string" ? [needs] : needs, parts, else: otherwise };
}

export function joinParts(
  join: string,
  items: readonly DescriptionParts[],
  before?: string,
): DescriptionPart {
  return { join, before, items };
}

export function renderDescription(parts: DescriptionParts, nameOf: DescriptionNames): string {
  return parts
    .map((part) => {
      if (typeof part === "string") return part;
      if ("tool" in part) {
        const name = nameOf(part.tool);
        if (!name) return "";
        return part.article ? `${/^[aeiou]/i.test(name) ? "an" : "a"} ${name}` : name;
      }
      if ("needs" in part) {
        return renderDescription(
          part.needs.every((tool) => nameOf(tool)) ? part.parts : (part.else ?? []),
          nameOf,
        );
      }
      if ("needs_capability" in part) return renderDescription(part.else, nameOf);
      const items = part.items.map((item) => renderDescription(item, nameOf)).filter(Boolean);
      return items.length ? `${part.before ?? ""}${items.join(part.join)}` : "";
    })
    .join("");
}

/** Notes shared by both hosts; the module catalog has no native read fallback. */
function outlineReadingParts(catalog: boolean): DescriptionParts {
  const withReader = (parts: DescriptionParts) =>
    needsTools(
      "zoom",
      [...parts, toolName("zoom")],
      catalog ? undefined : [needsTools("read", [...parts, toolName("read")])],
    );
  const outlineSteer = [
    toolName("outline"),
    " on a whole directory only for high-level structure mapping.",
  ];
  const prefer = catalog
    ? needsTools(
        ["search", "zoom"],
        [
          "For understanding a specific feature, prefer ",
          toolName("search"),
          " + ",
          toolName("zoom"),
          " on named symbols; use ",
          ...outlineSteer,
        ],
        ["Use ", ...outlineSteer],
      )
    : needsTools(
        "zoom",
        [
          "For understanding a specific feature, prefer ",
          needsTools("search", [toolName("search"), " + "]),
          toolName("zoom"),
          " on named symbols; use ",
          ...outlineSteer,
        ],
        [
          needsTools(
            "read",
            [
              "For understanding a specific feature, prefer ",
              needsTools("search", [toolName("search"), " + "]),
              toolName("read"),
              " on named symbols; use ",
              ...outlineSteer,
            ],
            ["Use ", ...outlineSteer],
          ),
        ],
      );
  const reverse = [toolName("callgraph"), " only for reverse callers or multi-level traces."];
  return [
    withReader([" Use this to explore structure before reading specific sections with "]),
    needsTools("zoom", ["."], catalog ? undefined : [needsTools("read", ["."])]),
    " With `files: true`, the outline is breadth-first with directory rollups; drill in by outlining a subdirectory. Rows show language, symbol count, and line count.\n\n",
    prefer,
    needsTools(
      "zoom",
      [
        " ",
        toolName("zoom"),
        " with `callgraph:true` gives one-level forward calls-out",
        needsTools("callgraph", ["; use ", ...reverse], ["."]),
      ],
      catalog ? [needsTools("callgraph", [" Use ", ...reverse])] : undefined,
    ),
  ];
}

export function outlineDescriptionParts(
  catalog: boolean,
  githubNote = "",
  revisionNote = "",
): DescriptionParts {
  return [
    "Structural outline of source code, documentation files, or remote URLs. For code, returns symbols (functions, classes, types) with line ranges. For Markdown and HTML, returns heading hierarchy.",
    " For documents (PDF, Word, Excel, PowerPoint, EPUB, email), returns pages, headings, sheets, slides, chapters or messages with their line ranges.",
    ...outlineReadingParts(catalog),
    "\n\nPass a single `target`:\n" +
      "  • file path → outline that file (with signatures)\n" +
      "  • directory path → outline source files under it\n" +
      "  • URL (http:// or https://) → fetch and outline a remote HTML/Markdown document\n" +
      "  • array of paths → outline files and directories in one call; with files:true, every path must be a directory",
    githubNote ? `\n\n${githubNote}` : "",
    "\n\nWhen a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.",
    ...(revisionNote ? [`\n\n${revisionNote}`] : []),
  ];
}

export function callgraphSteerParts(catalog: boolean, after: string): DescriptionParts {
  return [
    needsTools("zoom", [
      "Use ",
      toolName("zoom"),
      " with `callgraph:true` for one-level forward calls-out while reading source.",
      " ",
    ]),
    needsTools(
      "zoom",
      [
        "Use ",
        toolName("callgraph"),
        " only for reverse callers or multi-level traces so you do not double-fetch the same relationships.",
        after,
      ],
      catalog
        ? [
            "Use ",
            toolName("callgraph"),
            " only for reverse callers or multi-level traces so you do not double-fetch the same relationships.",
            after,
          ]
        : [
            "Use ",
            toolName("callgraph"),
            " call_tree (depth 1) for one-level forward calls-out; use it for reverse callers or multi-level traces.",
            after,
          ],
    ),
  ];
}

export const INSPECT_DESCRIPTION_PARTS: DescriptionParts = [
  "Codebase health inspection that waits for current analysis. FRESH means the reported analysis is current. PARTIAL means some diagnostics are unknown; the header names the analyzer, reason, and retry guidance. INTERRUPTED means the request stopped without a fresh snapshot; retry ",
  toolName("inspect"),
  ". PHASE-FAILED means inspection could not finish; address the reported reason and retry, or narrow the scope. `sections` selects drill-down detail. Scoped requests collect diagnostics when sections is omitted or includes 'diagnostics' or 'all'; sections that leave diagnostics out skip diagnostics work. Unscoped requests keep warm diagnostics. Categories marked off are not checked and do not make the header PARTIAL.\n\n" +
    "Use `scope=` to narrow all findings, counts, and examples to those paths. Cross-boundary duplicates are labeled as groups touching the scope. Scope also limits Rust analyzer startup to the Cargo workspaces owning those paths when diagnostics are requested. Files without an authoritative diagnostic report remain named gaps (complete: false), not a clean result.\n\n" +
    "With `scope`, the project-wide checks (`dead_code`, `unused_exports`, `duplicates`, `cycles`, `complexity`) report only a verified earlier project result and never start a new scan; omit `scope` to run them. " +
    "`cycles` and `unused_exports` check JavaScript and TypeScript only; `dead_code` also checks Rust, Go, C, C++, C# and Zig.\n\n" +
    "Use when: starting work on unfamiliar code, after multi-edit batches to check diagnostics, before a refactor, before review, or to verify cleanup completeness.\n\n" +
    "Treat `dead_code` as a hint, not proof: reachability is call-based, so symbols reached only via method dispatch or referenced only in type position may be false positives — verify before deleting.\n\n" +
    "When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.",
];

export const AST_SAFETY_PART = needsTools("safety", [
  " Consider creating ",
  toolName("safety", true),
  " checkpoint before bulk replacements.",
]);

export function writeBackupParts(): DescriptionParts {
  return [
    "Existing files are backed up before overwriting",
    needsTools("safety", [" (undo via ", toolName("safety"), ")"]),
    ", unless local history is off.",
  ];
}

export function deleteBackupParts(quoteSafety: boolean): DescriptionParts {
  const quote = quoteSafety ? "`" : "";
  return [
    "Each file is backed up before deletion",
    needsTools("safety", [
      ` (use ${quote}`,
      toolName("safety"),
      ` undo${quote} to recover any of them)`,
    ]),
    ". If local history is off, a deletion is final. ",
    "A recursive delete backs up the whole tree: directories (empty ones too, with their permissions), file contents, hard links (relinked by undo) and symlinks (the link itself, never its target; restored exactly, even when dangling). Sockets are deleted but undo does not restore them, and a file hard-linked to paths outside the tree comes back as an independent copy; both are reported as warnings. Refused before anything is deleted: mount points of another filesystem, named pipes, device nodes, and symlinks undo cannot recreate exactly (non-UTF-8 target, or on Windows). Paths under the system temp directory are never backed up, so only mount points are refused there. The deleted file's contents stay in the undo store until its retention expires. A recursive delete whose backup would record more than 2,000 entries (files, directories and links) or copy 100 MiB in one call is refused before anything is deleted; delete such a tree in smaller pieces",
    needsTools("bash", [", or use ", toolName("bash"), " `rm -rf` when no undo is needed"]),
    ". ",
  ];
}
