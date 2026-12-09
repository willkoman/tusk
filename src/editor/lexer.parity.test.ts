import { describe, expect, it } from "vitest";
import { tokenize, type SqlEngine } from "./lexer";
import cases from "./lexer.parity.json";

// `lexer.parity.json` is written by the Rust test `sqllex::parity` from
// `src-tauri/src/sqllex.rs`, the tokenizer the splitter and the read-only guard use
// and the lexer oracle checks against the engines themselves. The editor's mirror
// must read every input token for token the same way.
type Case = { engine: SqlEngine; sql: string; tokens: [string, number, number, boolean, number, boolean][] };

describe("lexer.ts tokenizer matches sqllex.rs", () => {
  it("covers every engine", () => {
    const engines = new Set((cases as Case[]).map((c) => c.engine));
    expect([...engines].sort()).toEqual(["duckdb", "mssql", "mysql", "postgres", "sqlite"]);
  });

  it("reads every fixture input as sqllex does", () => {
    const mismatches: string[] = [];
    for (const c of cases as Case[]) {
      const got = tokenize(c.sql, c.engine).map((t) => [t.kind, t.from, t.to, t.closed, t.quote, t.ambiguous]);
      if (JSON.stringify(got) !== JSON.stringify(c.tokens)) {
        mismatches.push(`${c.engine} ${JSON.stringify(c.sql)}\n  rust: ${JSON.stringify(c.tokens)}\n  ts:   ${JSON.stringify(got)}`);
      }
    }
    expect(mismatches.slice(0, 5).join("\n")).toBe("");
  });
});
