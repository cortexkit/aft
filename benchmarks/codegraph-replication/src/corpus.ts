import { existsSync, readFileSync, statSync } from "node:fs";
import { basename, resolve } from "node:path";
import type { CorpusFile, EvalTestCase } from "./types";
import { HARNESS_DIR } from "./util";

const NAMED_CORPORA: Record<string, string> = {
  codegraph: "corpora/codegraph.json",
  "codegraph-original": "corpora/codegraph-original.json",
  aft: "corpora/aft.json",
};

export interface LoadedCorpus {
  name: string;
  path: string;
  description?: string;
  source?: string;
  attribution?: string;
  cases: EvalTestCase[];
}

export function resolveCorpusPath(corpus: string): string {
  const named = NAMED_CORPORA[corpus];
  if (named) return resolve(HARNESS_DIR, named);
  return resolve(corpus);
}

export function loadCorpus(corpus: string, codebase: string): LoadedCorpus {
  const corpusPath = resolveCorpusPath(corpus);
  if (!existsSync(corpusPath)) {
    const names = Object.keys(NAMED_CORPORA).join(", ");
    throw new Error(`Corpus not found: ${corpus}. Use one of ${names} or pass a JSON path.`);
  }

  const parsed = JSON.parse(readFileSync(corpusPath, "utf-8")) as CorpusFile | EvalTestCase[];
  if (Array.isArray(parsed)) {
    return {
      name: corpus,
      path: corpusPath,
      cases: normalizeCases(parsed, corpusPath),
    };
  }

  const cases = normalizeCases(parsed.cases ?? parsed.testCases ?? [], corpusPath);
  const name = parsed.name ?? corpusNameFromPath(corpus, corpusPath);
  if (parsed.frozenCodebaseRevision) {
    for (const testCase of cases) {
      if (testCase.skip) continue;
      const files = [
        ...(testCase.expectedFiles ?? []),
        ...(testCase.groundTruth ?? []).map(({ file }) => file),
        testCase.options?.file,
      ];
      const missing = files.some(
        (file) => typeof file === "string" && !statSync(resolve(codebase, file), { throwIfNoEntry: false })?.isFile(),
      );
      if (missing) {
        throw new Error(`Corpus ${name} needs an older source tree: check out ${parsed.frozenCodebaseRevision} and pass it with --codebase.`);
      }
    }
  }
  return {
    name,
    path: corpusPath,
    description: parsed.description,
    source: parsed.source,
    attribution: parsed.attribution,
    cases,
  };
}

function corpusNameFromPath(corpus: string, corpusPath: string): string {
  return corpus in NAMED_CORPORA ? corpus : basename(corpusPath).replace(/\.json$/, "");
}

function normalizeCases(cases: EvalTestCase[], corpusPath: string): EvalTestCase[] {
  if (!Array.isArray(cases) || cases.length === 0) {
    throw new Error(`Corpus has no cases: ${corpusPath}`);
  }

  const seen = new Set<string>();
  return cases.map((testCase, index) => {
    for (const key of ["id", "query", "api", "expectedSymbols"] as const) {
      if (!(key in testCase)) {
        throw new Error(`Case ${index + 1} in ${corpusPath} is missing ${key}`);
      }
    }
    if (seen.has(testCase.id)) {
      throw new Error(`Duplicate case id in ${corpusPath}: ${testCase.id}`);
    }
    seen.add(testCase.id);
    if (!Array.isArray(testCase.expectedSymbols)) {
      throw new Error(`Case ${testCase.id} expectedSymbols must be an array`);
    }
    return {
      ...testCase,
      expectedFiles: testCase.expectedFiles ?? testCase.groundTruth?.map((truth) => truth.file),
    };
  });
}
