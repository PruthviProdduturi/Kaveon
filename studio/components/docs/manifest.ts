export type DocsItem = {
  title: string;
  href: `/docs${string}`;
  description: string;
  keywords?: readonly string[];
  /**
   * Required, so that adding a page is adding a claim about its maturity
   * rather than inheriting one. This used to be optional with `"Stable"` as
   * the fallback, which meant 25 of 39 pages asserted stability because
   * nobody had said otherwise. The values here follow the maturity each
   * pillar is documented at: Engine available in the qualified local scope,
   * CLI beta, Studio and DLM shipping.
   */
  status: "Stable" | "Beta" | "Alpha" | "Available" | "Reference";
  /**
   * The date someone last checked this page against the product. Absent means
   * exactly that and renders nothing: there used to be a single hardcoded
   * fallback date, so every undeclared page displayed "Verified September 2,
   * 2026" for a verification that had not happened.
   */
  lastVerified?: string;
};

export type DocsGroup = {
  label: string;
  /** Section landing page opened by clicking its name; the adjacent control expands its pages. */
  href: `/docs${string}`;
  items: readonly DocsItem[];
  /** Optional named page groups for sections with a deeper documentation hierarchy. */
  sections?: readonly { label: string; items: readonly DocsItem[] }[];
};

export const DOCS_NAV: readonly DocsGroup[] = [
  {
    label: "Getting Started",
    href: "/docs",
    items: [
      { title: "Introduction", href: "/docs", description: "What Kaveon is and where to begin.", keywords: ["overview"], status: "Stable" },
      { title: "Quickstart", href: "/docs/quickstart", description: "Start Docker Compose and run your first SQL query.", keywords: ["install", "start"], status: "Stable" },
      { title: "Core concepts", href: "/docs/concepts", description: "Sources, datasets, charts, dashboards, and questions.", status: "Stable" },
    ],
  },
  {
    label: "Deploy & Operate",
    href: "/docs/installation",
    items: [
      { title: "Deploy Kaveon", href: "/docs/installation", description: "Run locally, provision Azure infrastructure, and bring Studio online. AWS deployment is coming soon.", keywords: ["install", "docker", "helm", "kubernetes", "vm", "azure", "aws"], status: "Reference" },
      { title: "Deployment topology", href: "/docs/deployment", description: "Understand runtime placement, networking, storage, and cutover boundaries.", keywords: ["topology", "azure", "aks"], status: "Stable" },
      { title: "Auth & RBAC", href: "/docs/auth", description: "Configure identity, roles, and visibility.", keywords: ["security"], status: "Stable" },
      { title: "Operations", href: "/docs/operations", description: "Operate, verify, and troubleshoot Kaveon.", keywords: ["health", "ready", "backup"], status: "Stable" },
      { title: "Troubleshooting", href: "/docs/troubleshooting", description: "Diagnose authentication, database, and Engine issues.", keywords: ["cors", "proxy", "logs"], status: "Stable" },
      { title: "Upgrades", href: "/docs/upgrades", description: "Plan upgrades under the current pre-1.0 policy.", keywords: ["version", "migration", "rollback"], status: "Stable" },
      { title: "Releases", href: "/docs/releases", description: "Release channels and changelog requirements.", keywords: ["changelog", "engine-dev"], status: "Stable" },
    ],
  },
  {
    label: "Platform",
    href: "/docs/architecture",
    items: [
      { title: "Architecture", href: "/docs/architecture", description: "Current platform structure and data flow.", status: "Stable" },
      { title: "API Reference", href: "/docs/api-reference", description: "Find platform and Engine API surfaces.", keywords: ["rest", "endpoint"], status: "Stable" },
      { title: "Connector Matrix", href: "/docs/connectors", description: "Compare source registration, execution, and DLM support.", keywords: ["mysql", "postgresql", "fabric", "trino"], status: "Stable" },
    ],
  },
  {
    label: "Studio",
    href: "/docs/studio",
    items: [
      { title: "Kaveon Studio", href: "/docs/studio", description: "The governed workspace for chat, SQL, catalogs, charts, and dashboards.", keywords: ["studio", "chat", "sql", "catalog"], status: "Stable" },
      { title: "SQL Lab", href: "/docs/sql-lab", description: "Explore data with the query editor.", status: "Stable" },
      { title: "Chart Builder", href: "/docs/charts", description: "Create reusable interactive visualizations.", status: "Stable" },
      { title: "Dashboards", href: "/docs/dashboards", description: "Compose and publish analytical canvases.", status: "Stable" },
      { title: "Semantic Datasets", href: "/docs/datasets", description: "Define reusable metrics and dimensions.", status: "Stable" },
      { title: "Data Sources", href: "/docs/data-sources", description: "Connect and manage databases.", keywords: ["connector"], status: "Stable" },
    ],
  },
  {
    label: "Intelligence",
    href: "/docs/iq",
    items: [
      { title: "Kaveon Intelligence", href: "/docs/iq", description: "The governed intelligence layer that connects DLM, Engine, and Studio.", keywords: ["intelligence", "context", "agent"], status: "Reference" },
      { title: "Data Language Model", href: "/docs/dlm", description: "Understand Kaveon's compiled semantic layer.", keywords: ["dlm"], status: "Stable" },
      { title: "DLM · NL→SQL", href: "/docs/nl-to-sql", description: "Turn questions into deterministic queries.", keywords: ["natural language", "dlm"], status: "Stable" },
      { title: "Freshness Algorithm", href: "/docs/freshness", description: "Route between context and live data.", status: "Stable" },
    ],
  },
  {
    label: "Engine",
    href: "/docs/engine",
    items: [
      { title: "Kaveon Engine", href: "/docs/engine", description: "The Engine product, execution model, capabilities, and subsystem guides.", keywords: ["engine", "overview", "rust", "distributed", "columnar"], status: "Available", lastVerified: "November 30, 2026" },
    ],
    sections: [
      {
        label: "System design",
        items: [
          { title: "Architecture", href: "/docs/engine/architecture", description: "Query lifecycle, control and data paths, metadata ownership, worker execution, and runtime limits.", keywords: ["coordinator", "worker", "query lifecycle", "exchange", "catalog"], status: "Available", lastVerified: "November 30, 2026" },
          { title: "Capabilities", href: "/docs/engine/capabilities", description: "Review implemented behavior, planned Engine work, and the evidence still required for broader claims.", keywords: ["capabilities", "roadmap", "coming soon", "qualification"], status: "Available", lastVerified: "November 30, 2026" },
        ],
      },
      {
        label: "SQL and planning",
        items: [
          { title: "SQL and execution", href: "/docs/engine/sql", description: "Read supported SQL shapes, execution behavior, and explicit limits.", keywords: ["sql", "function", "window"], status: "Available", lastVerified: "November 30, 2026" },
          { title: "SQL function reference", href: "/docs/engine/functions", description: "Search functions by name and explore types and SQL examples.", keywords: ["functions", "signatures", "listagg", "sequence", "timezone", "color"], status: "Available", lastVerified: "December 31, 2026" },
          { title: "SQL compatibility", href: "/docs/engine/sql-compatibility", description: "Review bounded statement, function, type, result, and error compatibility.", keywords: ["SQL", "functions", "T-SQL", "aggregate", "result types"], status: "Available", lastVerified: "November 30, 2026" },
        ],
      },
      {
        label: "Execution and data",
        items: [
          { title: "Query optimization", href: "/docs/engine/optimizer", description: "Understand pushdown, statistics, join choices, plan inspection, and optimizer limits.", keywords: ["optimizer", "statistics", "join order", "explain"], status: "Available", lastVerified: "November 28, 2026" },
          { title: "Aggregate cubes", href: "/docs/engine/cubes", description: "Declare bounded dimensions and measures for versioned, scan-free answers to eligible aggregate queries.", keywords: ["cube", "aggregate", "precompute", "ANALYZE", "shape"], status: "Available", lastVerified: "November 30, 2026" },
          { title: "Distributed runtime", href: "/docs/engine/distributed", description: "Stages, fragments, tasks, exchange, retry, and cancellation.", keywords: ["stage", "fragment", "exchange"], status: "Available", lastVerified: "November 28, 2026" },
          { title: "Result caching", href: "/docs/engine/caching", description: "Understand cache keys, freshness, limits, and cache controls.", keywords: ["cache", "result cache", "ttl"], status: "Available", lastVerified: "November 29, 2026" },
          { title: "Storage and catalogs", href: "/docs/engine/storage", description: "Supported lake formats, snapshots, Parquet maintenance, and Engine metadata.", keywords: ["parquet", "delta", "catalog"], status: "Available", lastVerified: "November 30, 2026" },
          { title: "Memory and resource controls", href: "/docs/engine/memory", description: "Understand query budgets, admission, spill, and the process-memory boundary.", keywords: ["memory", "spill", "admission", "resource"], status: "Available", lastVerified: "November 30, 2026" },
        ],
      },
      {
        label: "Reference guides",
        items: [
          { title: "Configuration", href: "/docs/engine/configuration", description: "Configure storage, memory, spill, exchange, cache, and security settings.", keywords: ["settings", "configuration", "memory", "spill", "cache"], status: "Available", lastVerified: "November 28, 2026" },
          { title: "Qualification", href: "/docs/engine/qualification", description: "Read what each release has actually been tested to establish.", keywords: ["release", "scope", "reliability"], status: "Available", lastVerified: "November 28, 2026" },
        ],
      },
    ],
  },
  {
    label: "CLI",
    href: "/docs/cli",
    items: [
      { title: "Overview", href: "/docs/cli", description: "Install, authenticate, query, inspect and automate from a terminal.", keywords: ["cli", "shell", "terminal", "sql"], status: "Beta", lastVerified: "October 9, 2026" },
      { title: "Install & connect", href: "/docs/cli/install", description: "Install the client and connect locally, remotely, or to AKS.", keywords: ["install", "aks", "auth"], status: "Beta" },
      { title: "Interactive commands", href: "/docs/cli/commands", description: "Use the shell, inspect sessions, browse metadata, and cancel work.", keywords: ["commands", "shell", "cancel"], status: "Beta" },
      { title: "SQL & catalog administration", href: "/docs/cli/sql", description: "Run SQL and manage catalogs, schemas, tables, statistics, and layouts.", keywords: ["sql", "catalog", "schema", "analyze"], status: "Beta" },
      { title: "Automation & output", href: "/docs/cli/automation", description: "Run batches, choose deterministic formats, and integrate the CLI into CI.", keywords: ["scripts", "csv", "jsonl", "automation"], status: "Beta" },
    ],
  },
  {
    label: "Research",
    href: "/docs/research",
    items: [
      { title: "Papers & Patents", href: "/docs/research", description: "Read the technical papers and patent disclosure.", keywords: ["whitepaper", "adaptive routing", "curation"], status: "Reference" },
      { title: "Kaveon vs Trino", href: "/docs/research/trino", description: "Compare current Engine boundaries, measured scope, and qualification gates.", keywords: ["trino", "distributed sql", "benchmark"], status: "Reference", lastVerified: "November 28, 2026" },
      { title: "Engine vs Fabric SQL", href: "/docs/research/fabric-sql-endpoint", description: "Compare Kaveon Engine with the Fabric Lakehouse SQL analytics endpoint.", keywords: ["fabric", "sql analytics endpoint", "onelake"], status: "Reference", lastVerified: "September 4, 2026" },
      { title: "Kaveon vs HTAP platforms", href: "/docs/research/htap-platforms", description: "Compare Snowflake Unistore, Databricks LTAP, TiDB X, and Fabric on engines, storage authority, licensing, and maturity.", keywords: ["htap", "unistore", "lakebase", "ltap", "tidb", "transactional"], status: "Reference", lastVerified: "September 10, 2026" },
      { title: "Engine qualification status", href: "/docs/research/scorecard", description: "Summarize current local evidence, its limits, and remaining release gates.", keywords: ["qualification", "trino", "benchmark", "evidence"], status: "Reference", lastVerified: "November 28, 2026" },
    ],
  },
] as const;

const groupItems = (group: DocsGroup) => [
  ...group.items,
  ...(group.sections ?? []).flatMap((section) => section.items),
];

export const DOCS_ITEMS = DOCS_NAV.flatMap(groupItems);

export function docsMeta(href: string) {
  const group = DOCS_NAV.find((candidate) => groupItems(candidate).some((item) => item.href === href));
  const item = group && groupItems(group).find((candidate) => candidate.href === href);
  if (!group || !item) return undefined;
  return {
    group: group.label,
    ...item,
  } as const;
}
