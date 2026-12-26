/// <reference path="../bun-test.d.ts" />
import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { AST_LANGUAGES } from "../ast-languages.js";

const crates = new URL("../../../../crates/", import.meta.url);

test("the plugin AST languages match the canonical Rust inventory", () => {
  const rust = readFileSync(
    new URL("aft-tools/src/commands/ast_scope/language.rs", crates),
    "utf8",
  );
  const rows = rust.match(/const AST_LANGUAGES: [^\n]+ = &\[\r?\n([\s\S]*?)\r?\n\];/)?.[1];
  expect(rows).toBeDefined();
  const names = rows?.split(/\r?\n/).map((row) => row.match(/^\s*\("([a-z]+)", .+\),$/)?.[1]);
  expect(names).toEqual([...AST_LANGUAGES]);
});

test("both embedded runner AST schemas advertise the same languages", () => {
  const schemas = JSON.parse(
    readFileSync(new URL("aft-subc/src/subc_tool_schemas.json", crates), "utf8"),
  );
  for (const name of ["ast_search", "ast_replace"]) {
    expect(schemas[name].properties.lang.enum).toEqual([...AST_LANGUAGES]);
  }
});
