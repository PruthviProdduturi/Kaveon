"use client";

import { useState } from "react";
import { Code } from "../../../../components/docs/prose";
import examples from "./examples.json";

const entries = Object.entries(examples);
const names = Array.from(new Set(entries.map(([signature]) => signature.split("(")[0])));

function displaySignature(signature: string) {
  if (signature === "sequence(bigint, bigint, bigint) -> unknown")
    return "TABLE(sequence(bigint, bigint, bigint)) → sequential_number bigint";
  if (signature.startsWith("listagg("))
    return "listagg(value [, separator] [ON OVERFLOW …]) WITHIN GROUP (ORDER BY …) → varchar";
  return signature.replace(" -> ", " → ");
}

function FunctionEntry({ name }: { name: string }) {
  const [open, setOpen] = useState(false);
  const variants = entries.filter(([signature]) => signature.startsWith(name + "("));
  return <details style={{ contain: "inline-size", overflowX: "auto" }} onToggle={event => setOpen(event.currentTarget.open)}>
    <summary style={{ cursor: "pointer", padding: "10px 0" }}>
      <strong>{name}</strong> {variants.length > 1 && <small> · {variants.length} signatures</small>}
    </summary>
    {open && (name === "rand" || name === "random") &&
      <p>Each call draws a new value. The lower bound is inclusive and the upper bound is exclusive. With no arguments the range is 0 to 1. With one argument the range starts at 0.</p>}
    {open && variants.map(([signature, sql]) => <div key={signature}>
      <code style={{ whiteSpace: "normal", overflowWrap: "anywhere" }}>{displaySignature(signature)}</code>
      {(signature.startsWith("uuid()") || signature.startsWith("objectid()")) &&
        <p>Each call generates a new {name === "uuid" ? "version 4 UUID" : "12-byte ObjectId"}. Save the result if you need to reuse it.</p>}
      <Code lang="sql">{sql}</Code>
    </div>)}
  </details>;
}

export default function FunctionIndex() {
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(30);
  const term = query.trim().toLowerCase();
  const matches = names.filter(name => name.toLowerCase().includes(term));
  return <section>
    <label htmlFor="function-search">Find a function by name</label>
    <input id="function-search" type="search" value={query} placeholder="Try date, array or sum"
      style={{ display: "block", background: "transparent", color: "inherit", font: "inherit", width: "100%", padding: 12, border: "1px solid #808080", borderRadius: 8 }}
      onChange={event => { setQuery(event.target.value); setLimit(30); }} />
    <div role="status">
      {term && <p>{matches.length === 0 ? "No matching functions" : matches.length === 1 ? "1 matching function" : matches.length + " matching functions"}</p>}
    </div>
    {matches.slice(0, limit).map(name => <FunctionEntry key={name} name={name} />)}
    {matches.length > limit && <button type="button" style={{ color: "inherit", padding: 10, background: "transparent", cursor: "pointer" }} onClick={() => setLimit(limit + 30)}>Show more functions</button>}
  </section>;
}
